<script setup lang="ts">
import { computed } from 'vue'
import { useWork, type Schema } from '../api/browser'
import OperationProgress from './OperationProgress.vue'
const props = defineProps<{ operation: Schema['Operation'], detail?: boolean }>()
const job = computed(() => props.operation.job)
const custody = computed(() => props.operation.progress?.custody)
const { pending, problem, submit } = useWork()
const labels: Record<Schema['Control'], string> = { pause: 'Pause', resume: 'Resume work', retry: 'Retry', cancel: 'Cancel', reconcile: 'Reconcile', resume_capture: 'Resume capture', retry_missing: 'Retry Missing' }
function act(action: Schema['Control']) {
  if (action === 'cancel' && !window.confirm('Cancel this Assignment? Accepted custody and published versions are retained.')) return
  void submit({ action, assignment: job.value.id })
}
const phase = computed(() => ({
  queued: 'Admitted · queued', running: 'Running', waiting_capacity: 'Waiting for capacity', waiting_provider: 'Waiting for provider', retry_delayed: 'Retry delayed', needs_attention: 'Automatic retries exhausted', pausing: 'Pause requested', paused: 'Paused', blocked: 'Waiting for earlier work', cancelling: 'Cancellation requested', cancelled: 'Cancelled', completed: 'Completed', failed: 'Failed'
})[job.value.phase])
const name = computed(() => job.value.intent ? `${job.value.intent === 'refresh' ? 'Refresh' : 'Complete discovery'} · ${job.value.input?.slice(-8)}` : props.operation.item ? `Acquisition · ${props.operation.item.slice(-8)}` : job.value.job_type)
</script>
<template>
  <div class="space-y-2 rounded-md bg-muted p-3 text-sm [overflow-wrap:anywhere]">
    <div class="flex flex-wrap items-center justify-between gap-2">
      <RouterLink class="font-mono text-highlighted hover:text-primary" :to="`/status/${job.id}`">{{ name }}</RouterLink>
      <span :class="['needs_attention','failed'].includes(job.phase) ? 'text-error' : 'text-muted'">{{ phase }}</span>
    </div>
    <OperationProgress v-if="job.phase === 'running'" :percent="null" variant="compact" :label="custody?.terminal ? 'Publishing' : job.intent ? 'Discovering Items' : 'Processing'" />
    <p v-if="job.discovered != null" class="font-mono text-xs">{{ job.discovered }} observed · {{ job.batches }} {{ job.batches === 1 ? 'batch' : 'batches' }} · {{ job.coverage ?? 'coverage unknown' }}</p>
    <p v-if="operation.progress?.transferred != null" class="font-mono text-xs">{{ operation.progress.transferred.toLocaleString() }} bytes transferred · this worker</p>
    <p v-if="custody" class="font-mono text-xs">{{ custody.accepted }} {{ custody.accepted === 1 ? 'component' : 'components' }} accepted · {{ custody.bytes.toLocaleString() }} bytes in custody scope<span v-if="custody.stopped"> · stopped</span><span v-if="custody.terminal && !custody.released"> · publication pending</span></p>
    <p v-if="custody?.published || job.publication" :class="(custody?.status ?? job.publication) === 'partial' ? 'text-warning' : 'text-success'">
      <span v-if="job.phase === 'cancelled'">Shared scope now: </span>{{ (custody?.status ?? job.publication) === 'partial' ? 'Partially preserved' : (custody?.status ?? job.publication) === 'unchanged' ? 'Unchanged' : 'Published' }} {{ custody?.published?.version }}
    </p>
    <p class="text-xs text-muted">{{ new Date(job.admitted_at).toLocaleString() }} · {{ job.processed }}/{{ job.total }} Demands finished · <RouterLink :to="`/status/${job.id}`" class="underline">Assignment {{ job.id.slice(-8) }}</RouterLink></p>
    <RouterLink v-if="operation.item" class="block text-xs text-primary" :to="`/vault/${operation.item}`">View Item {{ operation.item.slice(-8) }}</RouterLink>
    <template v-if="detail">
      <p class="font-mono text-xs">{{ job.job_type }} · {{ job.id }}</p>
      <RouterLink v-if="job.predecessor" :to="`/status/${job.predecessor}`" class="block text-xs underline">Predecessor {{ job.predecessor }}</RouterLink>
      <p v-if="custody" class="font-mono text-xs">Custody scope {{ custody.scope }} · shared across compatible resumes</p>
      <p v-if="job.phase === 'failed'">Terminal failure. Inspect Attempts and correct the source or service before requesting fresh work. Existing versions are retained.</p>
    </template>
    <div v-if="operation.actions.length" class="flex flex-wrap gap-2">
      <UButton v-for="action in operation.actions" :key="action" :label="labels[action]" size="xs" variant="outline" :color="action === 'cancel' ? 'error' : 'neutral'" :disabled="pending" @click="act(action)" />
    </div>
    <p v-if="problem" role="alert" class="text-error">{{ problem }}</p>
  </div>
</template>
