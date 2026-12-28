import { ref } from 'vue'

// One owner connection per tab. Payloads only invalidate local views. Never
// replay commands, infer completions from disconnection or merge event data.
export const live = ref(false)
export const revision = ref(0)
export const resources = ref(0)
export function startLiveUpdates() {
  let source: EventSource
  let timer: ReturnType<typeof setTimeout>
  let delay = 1000
  function connect() {
    source = new EventSource('/api/v1/events')
    source.addEventListener('update', event => {
      if (event.data === 'reconcile') revision.value++
      if (event.data === 'resources') resources.value++
      live.value = true
      delay = 1000
    })
    source.onerror = () => {
      source.close()
      live.value = false
      timer = setTimeout(connect, delay)
      delay = Math.min(delay * 2, 30000)
      revision.value++ // includes an authenticated read, detecting revoked sessions
    }
  }
  connect()
  return () => { clearTimeout(timer); source.close(); live.value = false }
}
