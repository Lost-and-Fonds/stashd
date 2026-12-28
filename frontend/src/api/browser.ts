import { computed, shallowRef, ref, watch } from 'vue'
import { useRoute, useRouter } from 'vue-router'
import { revision, resources } from '../live/operations'
import type { components } from './contract'

export type Schema = components['schemas']
export type Item = Schema['Item']
export class ApiError extends Error {
  constructor(public status: number, message: string) { super(message) }
}

async function request<T>(path: string, body?: Schema['Login'] | Schema['Command'] | Record<string, never>, signal?: AbortSignal): Promise<T> {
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

export function useWork() {
  const router = useRouter()
  const pending = ref(false)
  const problem = ref('')
  async function submit(body: Schema['Command']) {
    if (pending.value) return
    pending.value = true
    problem.value = ''
    try {
      const result = await request<Schema['Receipt']>('work', body)
      revision.value++
      if ('selections' in result) {
        const accepted = result.selections.filter(r => r.assignment_id)
        if (accepted.length !== result.selections.length) {
          problem.value = `${accepted.length} of ${result.selections.length} requests confirmed. Check Status for existing work or a conflicting Run.`
          return
        }
        await router.push(accepted.length === 1 ? `/status/${accepted[0].assignment_id}` : '/status')
      } else await router.push(`/status/${result.assignment_id}`)
    } catch (e) {
      problem.value = e instanceof ApiError ? e.message : 'Reply lost. Check Status before retrying.'
    } finally { pending.value = false }
  }
  return { pending, problem, submit }
}

// Coalesce invalidations behind an in-flight read. Only navigation discards
// the visible record; an active transfer must not starve a slower response.
export function usePage<K extends 'Stashes' | 'Inventory' | 'Detail' | 'Status' | 'OperationDetail'>(kind: K) {
  const route = useRoute()
  const data = shallowRef<Schema[K]>()
  const error = ref('')
  const page = computed(() => Number(route.query.page ?? 1))
  const refresh = ref(0)
  watch(() => route.fullPath, (_, __, cleanup) => {
    const controller = new AbortController()
    data.value = undefined
    error.value = ''
    const params = new URLSearchParams({page: String(route.query.page ?? 1)})
    if (kind === 'Detail' && route.query.version != null) params.set('version', String(route.query.version))
    const id = encodeURIComponent(String(route.params.id ?? ''))
    const path = kind === 'Status' ? 'status' : kind === 'OperationDetail' ? `operations/${id}` : kind === 'Detail' ? `items/${id}` : kind === 'Stashes' ? 'stashes' : id ? `stashes/${id}` : 'vault'
    let busy = false, dirty = false
    async function load() {
      if (busy) { dirty = true; return }
      busy = true
      try {
        const result = await request<Schema[K]>(`${path}?${params}`, undefined, controller.signal)
        if (!controller.signal.aborted) { data.value = result; error.value = '' }
      } catch (e) {
        if (!controller.signal.aborted) error.value = e instanceof ApiError ? e.message : 'Could not reach Stashd.'
      } finally {
        busy = false
        if (dirty && !controller.signal.aborted) { dirty = false; void load() }
      }
    }
    const stop = watch([refresh, revision, ...(kind === 'Status' || kind === 'OperationDetail' ? [resources] : [])], load, { immediate: true })
    cleanup(() => { stop(); controller.abort() })
  }, { immediate: true })
  return { data, error, page, retry: () => refresh.value++ }
}

export const identity = (item: Item) => item.id.startsWith('urn:') ? item.id : `urn:uuid:${item.id}`
export function title(item: Item) {
  const facet = item.observation?.facets.find(f => ['urn:stashd:youtube:uploads-yt-dlp:1', 'urn:stashd:youtube:atom:1', 'urn:stashd:youtube:uploads-api:1'].includes(f.schema))
  return facet?.title || item.observation?.id || identity(item)
}
export function preservation(item: Item, snapshot: Schema['Snapshot']) {
  if (item.version) return `${item.incomplete ? 'Partially preserved' : 'Preserved'} · ${item.version}`
  return snapshot.state === 'snapshot' ? 'Discovered · no preservation recorded' : 'Preservation unknown'
}
