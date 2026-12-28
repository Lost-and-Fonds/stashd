<script setup lang="ts">
import { computed } from 'vue'
import { usePage } from '../api/browser'
import { live } from '../live/operations'
import OperationRow from '../components/OperationRow.vue'
const { data, error, page, retry } = usePage('Status')
const health = computed(() => data.value?.worker)
const sample = computed(() => health.value?.resources)
const activeJobs = computed(() => data.value?.operations.filter(o => !o.job.ended_at) ?? [])
const history = computed(() => data.value?.operations.filter(o => o.job.ended_at) ?? [])
function formatBytes(bytes?: number | null) {
  if (bytes == null) return '—'
  if (bytes < 1024 * 1024) return `${Math.round(bytes / 1024)} KiB`
  if (bytes < 1024 ** 3) return `${(bytes / 1024 ** 2).toFixed(1)} MiB`
  return `${(bytes / 1024 ** 3).toFixed(1)} GiB`
}
</script>
<template>
  <main class="mx-auto max-w-2xl space-y-8 px-4 py-8 sm:px-8">
    <header class="space-y-1">
      <h1 class="text-2xl font-semibold text-highlighted">Status</h1>
      <p class="text-sm text-muted">Stashd health, active work and recent problems.</p>
      <p class="font-mono text-xs" :class="live ? 'text-success' : 'text-warning'">{{ live ? 'Live updates connected' : 'Reconnecting to live updates…' }}</p>
    </header>
    <UButton v-if="error" color="error" :label="`${error} Try again`" @click="retry" />
    <p v-else-if="!data">Loading…</p>
    <template v-else>
      <section class="space-y-3 text-sm">
        <h2 class="text-base font-medium text-highlighted">System health</h2>
        <UAlert v-if="!health" title="Operations worker unavailable" description="History is readable. Check the worker before submitting work." color="warning" />
        <UAlert v-else-if="!health.custody || health.pending" title="Check custody or indexing" :description="`${health.quarantined} quarantined scopes · ${health.pending} pending index updates`" color="warning" />
        <div class="space-y-3 rounded-md border border-default bg-muted p-4">
          <p>Database readable · {{ data.ledger.leased_attempts }} leased · {{ data.ledger.expired_attempts }} expired Attempts</p>
          <p v-if="health">Custody {{ health.custody ? 'responding' : 'not confirmed healthy' }} · {{ health.capacity?.active ?? '—' }} active / {{ health.capacity?.target ?? '—' }} target · {{ health.capacity?.reason?.replaceAll('_', ' ') }}</p>
          <p v-for="(reason, kind) in health?.capacity?.excluded_workloads" :key="kind" class="text-warning">{{ kind }}: {{ reason }}</p>
          <details v-if="sample" class="space-y-2 font-mono text-xs text-muted">
            <summary class="cursor-pointer">Resources · {{ health?.sampled_at && new Date(health.sampled_at).toLocaleTimeString() }}</summary>
            <p>Vault · {{ formatBytes(sample.vault_storage?.available_bytes) }} free / {{ formatBytes(sample.vault_storage?.total_bytes) }}</p>
            <p>Host · {{ sample.host_cpu_busy_percent?.toFixed(1) ?? '—' }}% CPU · {{ formatBytes(sample.host_available_memory_bytes) }} memory available</p>
            <p>Worker group · {{ sample.cgroup?.cpu_used_millicores?.toFixed(0) ?? '—' }} millicores · {{ formatBytes(sample.cgroup?.memory_current_bytes) }} memory</p>
            <p>Group I/O · {{ formatBytes(sample.cgroup?.io_rate?.input_bytes_per_second) }}/s read · {{ formatBytes(sample.cgroup?.io_rate?.output_bytes_per_second) }}/s written</p>
            <p>Network namespace · {{ formatBytes(sample.network_namespace_rate?.input_bytes_per_second) }}/s in · {{ formatBytes(sample.network_namespace_rate?.output_bytes_per_second) }}/s out</p>
          </details>
          <p class="font-mono text-xs text-muted"><span v-for="(count,key) in data.ledger.assignments" :key="key" class="mr-3 inline-block">{{ count }} {{ key.replaceAll('_',' ') }}</span></p>
        </div>
      </section>
      <section class="space-y-3">
        <h2 class="text-base font-medium text-highlighted">In progress</h2>
        <OperationRow v-for="op in activeJobs" :key="op.job.id" :operation="op" />
        <p v-if="!activeJobs.length" class="rounded-md bg-muted p-4 text-sm text-muted">No active work on this page.</p>
      </section>
      <section class="space-y-3">
        <h2 class="text-base font-medium text-highlighted">History</h2>
        <OperationRow v-for="op in history" :key="op.job.id" :operation="op" />
      </section>
      <nav class="flex items-center justify-between text-sm"><UButton :disabled="page <= 1" :to="{query:{page:page-1}}" label="Previous" />Page {{ page }}<UButton :disabled="!data.more" :to="{query:{page:page+1}}" label="Next" /></nav>
    </template>
  </main>
</template>
