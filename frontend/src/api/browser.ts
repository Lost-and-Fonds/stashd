import { computed, shallowRef, ref, watch } from 'vue'
import { useRoute } from 'vue-router'
import type { components } from './contract'

export type Schema = components['schemas']
export type Item = Schema['Item']
export class ApiError extends Error {
  constructor(public status: number, message: string) { super(message) }
}

async function request<T>(path: string, body?: Schema['Login'] | Record<string, never>, signal?: AbortSignal): Promise<T> {
  const headers = new Headers({ Accept: 'application/json' })
  if (body) {
    // A navigation to static index.html may not yet have passed through the web group.
    if (!document.cookie.includes('XSRF-TOKEN=')) await fetch('/login', { cache: 'no-store' })
    const cookie = document.cookie.split('; ').find(c => c.startsWith('XSRF-TOKEN='))
    if (!cookie) throw new Error('Enable cookies and reload to sign in.')
    headers.set('X-XSRF-TOKEN', decodeURIComponent(cookie.slice('XSRF-TOKEN='.length)))
    headers.set('Content-Type', 'application/json')
  }
  const response = await fetch(`/api/v1/${path}`, {
    headers, signal, credentials: 'same-origin', method: body ? 'POST' : 'GET', body: JSON.stringify(body)
  })
  if (!response.ok) {
    if (response.status === 401 && !path.startsWith('auth/')) window.dispatchEvent(new Event('stashd:auth-required'))
    const problem = await response.json().catch(() => null) as Schema['Error'] | null
    throw new ApiError(response.status, problem?.error?.message ?? 'Could not reach Stashd.')
  }
  return response.status === 204 ? undefined as T : response.json()
}
export const login = (form: Schema['Login']) => request<Schema['Owner']>('auth/login', form)
export const logout = () => request<void>('auth/logout', {})
export const owner = () => request<Schema['Owner']>('auth/me')

// Discard stale requests on navigation, including when Vue reuses the component.
export function usePage<K extends 'Stashes' | 'Inventory' | 'Detail'>(kind: K) {
  const route = useRoute()
  const data = shallowRef<Schema[K]>()
  const error = ref('')
  const page = computed(() => Number(route.query.page ?? 1))
  const refresh = ref(0)
  watch([() => route.fullPath, refresh], (_, __, cleanup) => {
    const controller = new AbortController()
    cleanup(() => controller.abort())
    data.value = undefined
    error.value = ''
    const params = new URLSearchParams({page: String(route.query.page ?? 1)})
    if (kind === 'Detail' && route.query.version != null) params.set('version', String(route.query.version))
    const id = encodeURIComponent(String(route.params.id ?? ''))
    const path = kind === 'Detail' ? `items/${id}` : kind === 'Stashes' ? 'stashes' : id ? `stashes/${id}` : 'vault'
    request<Schema[K]>(`${path}?${params}`, undefined, controller.signal)
      .then(result => { if (!controller.signal.aborted) data.value = result })
      .catch(e => { if (!controller.signal.aborted) error.value = e instanceof ApiError ? e.message : 'Could not reach Stashd.' })
  }, { immediate: true })
  return { data, error, page, retry: () => refresh.value++ }
}

export const identity = (item: Item) => item.id.startsWith('urn:') ? item.id : `urn:uuid:${item.id}`
export function title(item: Item) {
  const facet = item.observation?.facets.find(f => ['urn:stashd:youtube:uploads-yt-dlp:1', 'urn:stashd:youtube:atom:1', 'urn:stashd:youtube:uploads-api:1'].includes(f.schema))
  return facet?.title || item.observation?.id || identity(item)
}
export function preservation(item: Item, snapshot: Schema['Snapshot']) {
  if (item.version) return `Preserved · ${item.version}`
  return snapshot.state === 'snapshot' ? 'Discovered · no preservation recorded' : 'Preservation unknown'
}
