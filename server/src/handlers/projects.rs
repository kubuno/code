use axum::{
    extract::{Extension, Path, State},
    http::StatusCode,
    Json,
};
use chrono::Utc;
use kubuno_db::{new_id, params};
use uuid::Uuid;

use crate::{
    errors::AppError,
    middleware::AuthUser,
    models::{CreateProjectDto, Project, ProjectStorage, UpdateProjectDto},
    services::file_tree,
    state::AppState,
};

pub async fn list(
    State(state): State<AppState>,
    Extension(user): Extension<AuthUser>,
) -> Result<Json<Vec<Project>>, AppError> {
    // `NULLS LAST` is PostgreSQL-only (a syntax error on MySQL); ordering by
    // `(col IS NULL)` first is the portable idiom and keeps the same result:
    // rows with a `last_opened_at` come first, most-recent first, then the rest
    // by `updated_at`.
    // Demo: a fictional sample project on first access.
    if state.settings.demo_mode {
        crate::services::demo::ensure_sample_project(&state, user.user_id).await;
    }
    let projects = state
        .db
        .fetch_all_as::<Project>(
            "SELECT * FROM code.projects WHERE user_id = $1 \
             ORDER BY (last_opened_at IS NULL), last_opened_at DESC, updated_at DESC",
            params![user.user_id],
        )
        .await?;

    Ok(Json(projects))
}

pub async fn create(
    State(state): State<AppState>,
    Extension(user): Extension<AuthUser>,
    Json(dto): Json<CreateProjectDto>,
) -> Result<(StatusCode, Json<Project>), AppError> {
    if dto.name.is_empty() || dto.name.contains('/') || dto.name.contains("..") {
        return Err(AppError::Validation("Nom de projet invalide".into()));
    }

    // Demo: never clone from a remote host.
    if state.settings.demo_mode && dto.git_clone.is_some() {
        return Err(AppError::DemoDisabled);
    }

    let instance = state.instance();

    // Per-user ceiling set by the administrator. Checked BEFORE anything is
    // created on disk or in the drive module, so a refusal leaves nothing behind.
    // `0` means "no limit", the shipped behaviour, and skips the count entirely.
    if instance.max_projects_per_user > 0 {
        // `COUNT(*)` decodes as a different SQL type per engine; `count_bigint`
        // wraps the cast that lets it come back as an `i64` everywhere.
        let count_sql = format!(
            "SELECT {} FROM code.projects WHERE user_id = $1",
            state.db.backend().count_bigint("*"),
        );
        let count: i64 = state
            .db
            .fetch_scalar::<i64>(&count_sql, params![user.user_id])
            .await
            .map_err(|e| {
                tracing::error!(error = %e, user_id = %user.user_id, "Comptage des projets");
                AppError::from(e)
            })?;

        if count as u64 >= instance.max_projects_per_user {
            return Err(AppError::Validation(format!(
                "Nombre maximal de projets atteint ({})",
                instance.max_projects_per_user
            )));
        }
    }

    // The remote is validated before the project directory is provisioned: a
    // refused clone must not leave an empty folder (or a drive entry) behind.
    if let Some(ref remote) = dto.git_clone {
        validate_git_remote(
            remote,
            instance.allow_git_clone,
            &instance.git_clone_allowed_hosts,
        )?;
        // The names it resolves to must all be public too (a public-looking
        // name pointing at an internal address is refused). libgit2 resolves
        // the host again by itself, so this narrows the window but cannot pin it.
        ensure_remote_resolves_public(remote).await?;
    }

    // Résolution du chemin et du files_folder_id selon le type de stockage choisi
    let (project_path, files_folder_id) = match dto.storage {
        ProjectStorage::Files => {
            let ipc_url = resolve_files_ipc_url(&state).await?;

            let resp = state
                .http
                .post(format!("{ipc_url}/ipc/folders"))
                .header("x-internal-secret", &state.settings.core.internal_secret)
                .json(&serde_json::json!({
                    "user_id":   user.user_id,
                    "name":      &dto.name,
                    "parent_id": dto.files_parent_folder_id,
                }))
                .send()
                .await
                .map_err(|e| AppError::Internal(anyhow::anyhow!("IPC files: {e}")))?;

            if !resp.status().is_success() {
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                return Err(AppError::Internal(anyhow::anyhow!(
                    "IPC files/create_folder {status}: {body}"
                )));
            }

            let body: serde_json::Value = resp
                .json()
                .await
                .map_err(|e| AppError::Internal(anyhow::anyhow!("IPC parse: {e}")))?;

            let disk_path = body["disk_path"]
                .as_str()
                .ok_or_else(|| AppError::Internal(anyhow::anyhow!("IPC: disk_path manquant")))?
                .to_owned();

            let folder_id: Uuid = body["folder"]["id"]
                .as_str()
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| AppError::Internal(anyhow::anyhow!("IPC: folder.id manquant")))?;

            (std::path::PathBuf::from(disk_path), Some(folder_id))
        }

        ProjectStorage::Local => {
            let path = std::path::PathBuf::from(&state.settings.code.projects_root)
                .join(user.user_id.to_string())
                .join(&dto.name);
            if path.exists() {
                return Err(AppError::Conflict("Un projet avec ce nom existe déjà".into()));
            }
            (path, None)
        }
    };

    // Clone ou crée le répertoire (l'URL distante a déjà été validée plus haut).
    if let Some(ref remote) = dto.git_clone {
        tokio::task::spawn_blocking({
            let path   = project_path.clone();
            let remote = remote.clone();
            move || git2::Repository::clone(&remote, &path)
        })
        .await
        .map_err(|e| AppError::Internal(anyhow::anyhow!(e)))?
        .map_err(AppError::from)?;
    } else {
        tokio::fs::create_dir_all(&project_path).await?;
    }

    let language = dto.language
        .clone()
        .or_else(|| file_tree::detect_language(&project_path));

    // The key is generated by the process, not the database: MySQL and SQLite
    // have no `uuid_generate_v4()`, and MySQL has no `RETURNING` to read a
    // DB-made key back. With the id known up front, the row is read back by that
    // id - deterministic on every engine - to return the DB-filled timestamps.
    let id = new_id();
    state
        .db
        .execute(
            "INSERT INTO code.projects
                 (id, user_id, name, description, path, language, git_remote, files_folder_id)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
            params![
                id,
                user.user_id,
                &dto.name,
                dto.description.as_deref(),
                project_path.to_string_lossy().as_ref(),
                language.as_deref(),
                dto.git_clone.as_deref(),
                files_folder_id,
            ],
        )
        .await?;

    let project = state
        .db
        .fetch_one_as::<Project>("SELECT * FROM code.projects WHERE id = $1", params![id])
        .await?;

    Ok((StatusCode::CREATED, Json(project)))
}

pub async fn get(
    State(state): State<AppState>,
    Extension(user): Extension<AuthUser>,
    Path(id): Path<Uuid>,
) -> Result<Json<Project>, AppError> {
    let project = fetch_owned(&state, user.user_id, id).await?;

    // Mise à jour last_opened_at (horodatage fourni par le processus : `NOW()`
    // s'écrit différemment sur chaque moteur).
    state
        .db
        .execute(
            "UPDATE code.projects SET last_opened_at = $1 WHERE id = $2",
            params![Utc::now(), id],
        )
        .await?;

    Ok(Json(project))
}

pub async fn update(
    State(state): State<AppState>,
    Extension(user): Extension<AuthUser>,
    Path(id): Path<Uuid>,
    Json(dto): Json<UpdateProjectDto>,
) -> Result<Json<Project>, AppError> {
    let project = fetch_owned(&state, user.user_id, id).await?;

    let new_name = dto.name.as_deref().unwrap_or(&project.name);
    if new_name.contains('/') || new_name.contains("..") {
        return Err(AppError::Validation("Nom de projet invalide".into()));
    }

    // Renommer le répertoire si besoin
    let new_path = if let Some(ref name) = dto.name {
        let p = std::path::PathBuf::from(&state.settings.code.projects_root)
            .join(user.user_id.to_string())
            .join(name);
        tokio::fs::rename(&project.path, &p).await?;
        p.to_string_lossy().into_owned()
    } else {
        project.path.clone()
    };

    // Guarded only by the primary key (ownership was checked above), so the row
    // is read back by that same id after the write.
    state
        .db
        .execute(
            "UPDATE code.projects
             SET name = $1, description = $2, path = $3,
                 language = COALESCE($4, language), updated_at = $5
             WHERE id = $6",
            params![
                new_name,
                dto.description.as_deref().or(project.description.as_deref()),
                &new_path,
                dto.language.as_deref(),
                Utc::now(),
                id,
            ],
        )
        .await?;

    let updated = state
        .db
        .fetch_one_as::<Project>("SELECT * FROM code.projects WHERE id = $1", params![id])
        .await?;

    Ok(Json(updated))
}

pub async fn delete(
    State(state): State<AppState>,
    Extension(user): Extension<AuthUser>,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, AppError> {
    let project = fetch_owned(&state, user.user_id, id).await?;

    // Supprimer le répertoire physique
    tokio::fs::remove_dir_all(&project.path).await.ok();

    state
        .db
        .execute("DELETE FROM code.projects WHERE id = $1", params![id])
        .await?;

    Ok(StatusCode::NO_CONTENT)
}

// ── helpers ──────────────────────────────────────────────────────────────────

/// Valide une URL de clone Git fournie par l'utilisateur.
///
/// Bloque :
/// - le clonage distant entièrement, si l'administrateur l'a désactivé ;
/// - les schémas autres que `https` (interdit `file://`, `ssh://`, `git://`,
///   `ext::…`, chemins locaux) - empêche la lecture de fichiers locaux et
///   l'exécution de transports arbitraires ;
/// - les hôtes loopback / privés / link-local / localhost - empêche le SSRF vers
///   les services internes et les endpoints de métadonnées cloud (169.254.169.254) ;
/// - tout hôte absent de l'allowlist d'instance, quand elle est renseignée.
///
/// ORDER MATTERS. The allowlist is the LAST test, applied on top of every
/// built-in refusal above it - it can only narrow what is reachable, never widen
/// it. Listing a private address or a non-https URL therefore still fails: an
/// administrator cannot accidentally re-open an SSRF path by filling this field.
fn validate_git_remote(
    remote: &str,
    allow_git_clone: bool,
    allowed_hosts: &[String],
) -> Result<(), AppError> {
    if !allow_git_clone {
        return Err(AppError::Validation(
            "Le clonage de dépôts distants est désactivé sur cette instance".into(),
        ));
    }

    let url = reqwest::Url::parse(remote)
        .map_err(|_| AppError::Validation("URL de dépôt Git invalide".into()))?;

    if url.scheme() != "https" {
        return Err(AppError::Validation(
            "Seules les URL https:// sont autorisées pour le clonage Git".into(),
        ));
    }

    let host = url
        .host_str()
        .ok_or_else(|| AppError::Validation("Hôte du dépôt Git manquant".into()))?;

    let host_lower = host.to_ascii_lowercase();
    if host_lower == "localhost"
        || host_lower.ends_with(".localhost")
        || host_lower.ends_with(".local")
        || host_lower.ends_with(".internal")
    {
        return Err(AppError::Validation("Hôte de dépôt Git non autorisé".into()));
    }

    // Literal IP: refuse every non-public range (shared policy, see `net_guard`).
    // Bracketed IPv6 literals come back from `host_str` with their brackets.
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = bare.parse::<std::net::IpAddr>() {
        if crate::services::net_guard::is_blocked_ip(ip) {
            return Err(AppError::Validation(
                "Clonage vers une adresse interne/privée interdit".into(),
            ));
        }
    }

    // Instance allowlist, applied last so it only ever narrows the above.
    if !crate::config::instance::host_is_allowed(host, allowed_hosts) {
        return Err(AppError::Validation(format!(
            "L'hôte « {host} » ne figure pas dans la liste des dépôts autorisés par cette instance"
        )));
    }

    Ok(())
}


/// Refuses a remote whose host name resolves to an internal address (DNS
/// rebinding, wildcard records such as `127.0.0.1.nip.io`).
async fn ensure_remote_resolves_public(remote: &str) -> Result<(), AppError> {
    let url = reqwest::Url::parse(remote)
        .map_err(|_| AppError::Validation("URL de dépôt Git invalide".into()))?;
    let host = url
        .host_str()
        .ok_or_else(|| AppError::Validation("Hôte du dépôt Git manquant".into()))?;
    let port = url.port_or_known_default().unwrap_or(443);
    crate::services::net_guard::resolve_public(host, port)
        .await
        .map(|_| ())
        .map_err(|e| {
            tracing::warn!(error = %e, "Git clone target refused");
            AppError::Validation("Hôte de dépôt Git non autorisé".into())
        })
}

/// Résout le base_url IPC du module drive.
/// Priorité : config explicite → découverte depuis le registre du core.
async fn resolve_files_ipc_url(state: &AppState) -> Result<String, AppError> {
    if let Some(url) = state.settings.code.files_ipc_url.as_deref() {
        return Ok(url.trim_end_matches('/').to_owned());
    }

    // Découverte dynamique : GET {core_url}/api/v1/modules
    let core_url = state.settings.core.url.trim_end_matches('/');
    let resp = state
        .http
        .get(format!("{core_url}/api/v1/modules"))
        .send()
        .await
        .map_err(|e| AppError::Internal(anyhow::anyhow!("Registre modules inaccessible: {e}")))?;

    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| AppError::Internal(anyhow::anyhow!("Registre modules: parse erreur: {e}")))?;

    body["modules"]
        .as_array()
        .and_then(|arr| arr.iter().find(|m| m["module_id"].as_str() == Some("drive")))
        .and_then(|m| m["base_url"].as_str())
        .map(|url| url.trim_end_matches('/').to_owned())
        .ok_or_else(|| AppError::Validation(
            "Le module drive n'est pas actif sur cette instance".into(),
        ))
}

async fn fetch_owned(state: &AppState, user_id: Uuid, id: Uuid) -> Result<Project, AppError> {
    let p = state
        .db
        .fetch_optional_as::<Project>(
            "SELECT * FROM code.projects WHERE id = $1",
            params![id],
        )
        .await?
        .ok_or_else(|| AppError::NotFound("Projet introuvable".into()))?;

    if p.user_id != user_id {
        return Err(AppError::Forbidden);
    }
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The allowlist must never be able to re-open a path the built-in refusals
    /// close: every hardened case stays refused even when the host is listed.
    #[test]
    fn allowlist_never_widens_the_builtin_refusals() {
        let listed = vec!["localhost".to_string(), "169.254.169.254".to_string(), "example.com".to_string()];

        // Non-https scheme, host explicitly listed.
        assert!(validate_git_remote("ssh://example.com/repo.git", true, &listed).is_err());
        assert!(validate_git_remote("file:///etc/passwd", true, &listed).is_err());
        // Private / metadata addresses, explicitly listed.
        assert!(validate_git_remote("https://localhost/repo.git", true, &listed).is_err());
        assert!(validate_git_remote("https://169.254.169.254/repo.git", true, &listed).is_err());
        assert!(validate_git_remote("https://192.168.1.10/repo.git", true, &listed).is_err());
    }

    #[test]
    fn allowlist_narrows_public_hosts() {
        let list = vec!["github.com".to_string()];
        assert!(validate_git_remote("https://github.com/o/r.git", true, &list).is_ok());
        assert!(validate_git_remote("https://api.github.com/o/r.git", true, &list).is_ok());
        assert!(validate_git_remote("https://gitlab.com/o/r.git", true, &list).is_err());
        // The label-boundary bypass stays closed.
        assert!(validate_git_remote("https://evilgithub.com/o/r.git", true, &list).is_err());
    }

    #[test]
    fn an_empty_allowlist_keeps_the_shipped_behaviour() {
        assert!(validate_git_remote("https://github.com/o/r.git", true, &[]).is_ok());
        assert!(validate_git_remote("https://127.0.0.1/r.git", true, &[]).is_err());
    }

    #[test]
    fn cloning_can_be_turned_off_entirely() {
        assert!(validate_git_remote("https://github.com/o/r.git", false, &[]).is_err());
    }
}
