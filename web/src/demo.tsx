import { useQuery } from '@tanstack/react-query'
import { api } from '@kubuno/sdk'

/**
 * Demo mode, as reported by the code server (`GET /code/info`). The server is
 * the source of truth: the core hands it `KUBUNO_DEMO_MODE` when the whole
 * instance is a public demo. In the demo no repository is cloned from a remote
 * host and the extension marketplace is closed.
 */
export function useCodeDemo(): boolean {
  const { data } = useQuery({
    queryKey: ['code-module-info'],
    queryFn: () => api.get<{ demo?: boolean }>('/code/info').then(r => r.data),
    staleTime: Infinity,
  })
  return data?.demo === true
}
