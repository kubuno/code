//! Demo mode (`KUBUNO_DEMO_MODE=1`, set by the core on a public demo instance).
//!
//! In the demo the module never contacts a third party on behalf of a tester:
//!
//! * no `git clone` of a remote repository (projects are created empty or
//!   from the sample; local `git init` / commit / diff keep working);
//! * no extension marketplace: neither the registry search nor the download
//!   of a third-party `.vsix` (installed extensions can still be listed,
//!   toggled and removed).
//!
//! Every user also gets one small sample project the first time the project
//! list is read ([`ensure_sample_project`]).

use axum::{
    body::Body,
    extract::{Request, State},
    http::Method,
    middleware::Next,
    response::{IntoResponse, Response},
};
use kubuno_db::{new_id, params};
use uuid::Uuid;

use crate::{errors::AppError, state::AppState};

/// Message shown by every refusal.
pub const DEMO_DISABLED_MESSAGE: &str = "Disabled in the demo";

/// `true` when the demo forbids `method path`. `path` is as the module routes
/// it; a leading `/api/v1/code` is tolerated.
pub fn is_blocked(method: &Method, path: &str) -> bool {
    let p = path.strip_prefix("/api/v1/code").unwrap_or(path);
    p == "/extensions/market" || (p == "/extensions" && *method == Method::POST)
}

/// Layer refusing the requests of [`is_blocked`] with a 403.
pub async fn demo_guard(State(state): State<AppState>, req: Request<Body>, next: Next) -> Response {
    if state.settings.demo_mode && is_blocked(req.method(), req.uri().path()) {
        tracing::info!(method = %req.method(), path = %req.uri().path(), "Demo mode: request refused");
        return AppError::DemoDisabled.into_response();
    }
    next.run(req).await
}

/// Files of the sample project: (relative path, content).
const SAMPLE_FILES: &[(&str, &str)] = &[
    (
        "README.md",
        "# Sample project\n\nA tiny project created for the demo. Edit the files, create new ones, \
         or run `git init` from the Git panel: everything stays on this server.\n",
    ),
    (
        "hello.py",
        "def greet(name: str) -> str:\n    return f\"Hello, {name}!\"\n\n\nif __name__ == \"__main__\":\n    print(greet(\"demo\"))\n",
    ),
    (
        "index.html",
        "<!doctype html>\n<html lang=\"en\">\n  <head>\n    <meta charset=\"utf-8\" />\n    <title>Demo page</title>\n  </head>\n  <body>\n    <h1>Hello from the demo</h1>\n    <p>Contact: demo@example.com</p>\n  </body>\n</html>\n",
    ),
];

/// Creates the sample project for `user_id` when the user has no project at
/// all. Failures are logged and never fatal.
pub async fn ensure_sample_project(state: &AppState, user_id: Uuid) {
    let count_sql = format!(
        "SELECT {} FROM code.projects WHERE user_id = $1",
        state.db.backend().count_bigint("*"),
    );
    match state.db.fetch_scalar::<i64>(&count_sql, params![user_id]).await {
        Ok(0) => {}
        Ok(_) => return,
        Err(e) => {
            tracing::error!(error = %e, "Demo sample project: count failed");
            return;
        }
    }

    let dir = std::path::PathBuf::from(&state.settings.code.projects_root)
        .join(user_id.to_string())
        .join("sample-project");
    if let Err(e) = tokio::fs::create_dir_all(&dir).await {
        tracing::warn!(error = %e, "Demo sample project: directory could not be created");
        return;
    }
    for (name, content) in SAMPLE_FILES {
        if let Err(e) = tokio::fs::write(dir.join(name), content).await {
            tracing::warn!(error = %e, "Demo sample project: file could not be written");
            return;
        }
    }
    if let Err(e) = state
        .db
        .execute(
            "INSERT INTO code.projects (id, user_id, name, description, path, language) \
             VALUES ($1, $2, $3, $4, $5, $6)",
            params![
                new_id(),
                user_id,
                "sample-project",
                Some("Fictional sample project for the demo"),
                dir.to_string_lossy().as_ref(),
                Some("python"),
            ],
        )
        .await
    {
        tracing::error!(error = %e, "Demo sample project: insert failed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marketplace_is_refused() {
        assert!(is_blocked(&Method::GET, "/extensions/market"));
        assert!(is_blocked(&Method::POST, "/extensions"));
        assert!(is_blocked(&Method::POST, "/api/v1/code/extensions"));
    }

    #[test]
    fn local_features_stay_available() {
        assert!(!is_blocked(&Method::GET, "/extensions"));
        assert!(!is_blocked(&Method::DELETE, "/extensions/0b9d3f5e-0000-4000-8000-000000000001"));
        assert!(!is_blocked(&Method::POST, "/extensions/0b9d3f5e-0000-4000-8000-000000000001/toggle"));
        assert!(!is_blocked(&Method::POST, "/projects"));
        assert!(!is_blocked(&Method::POST, "/projects/0b9d3f5e-0000-4000-8000-000000000001/git/init"));
    }

    #[test]
    fn sample_files_are_fictional() {
        for (_, content) in SAMPLE_FILES {
            assert!(!content.contains("http://") && !content.contains("https://"));
        }
    }
}
