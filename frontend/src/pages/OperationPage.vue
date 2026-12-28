<script setup lang="ts">
import { usePage } from '../api/browser'
import { live } from '../live/operations'
import OperationRow from '../components/OperationRow.vue'
const { data, error, retry, page } = usePage('OperationDetail')
const time = (date: string) => new Date(date).toLocaleString()
</script>
<template>
  <main class="mx-auto max-w-2xl space-y-6 px-4 py-8 text-sm [overflow-wrap:anywhere] sm:px-8">
    <RouterLink class="text-primary" to="/status">All operations</RouterLink>
    <h1 class="font-mono text-2xl text-highlighted">Assignment</h1>
    <p v-if="!live" class="text-warning">Reconnecting to live updates…</p>
    <UButton v-if="error" color="error" :label="`${error} Try again`" @click="retry" />
    <p v-else-if="!data">Loading…</p>
    <template v-else>
      <OperationRow :operation="data.operation" detail />
      <h2 class="text-base font-medium text-highlighted">Demands</h2>
      <p v-if="data.operation.job.total > data.demands.length">Latest 25 shown</p>
      <details v-for="d in data.demands" :key="d.id" class="space-y-2 rounded-md bg-muted p-3">
        <summary class="cursor-pointer">{{ d.cancelled_at ? 'Cancelled' : d.failed ? 'Failed' : d.finished_at ? 'Finished' : 'Outstanding' }} · {{ d.attempts }} attempts · {{ d.retry_failures }} retry failures</summary>
        <p class="font-mono text-xs">Demand {{ d.id }}</p>
        <p>Eligible from {{ time(d.available_at) }}<span v-if="d.finished_at"> · ended {{ time(d.finished_at) }}</span></p>
      </details>
      <h2 class="text-base font-medium text-highlighted">Attempts</h2>
      <p v-if="!data.attempts.length">No attempts on this page.</p>
      <details v-for="a in data.attempts" :key="a.id" class="space-y-2 rounded-md bg-muted p-3">
        <summary class="cursor-pointer">{{ a.outcome?.replaceAll('_',' ') ?? (a.expired ? 'Lease expired · recovery pending' : 'Leased') }} {{ a.failure_kind }} {{ a.failure }} · {{ time(a.started_at) }}</summary>
        <p class="font-mono text-xs">Attempt {{ a.id }} · Demand {{ a.demand_id }}</p>
        <p>{{ a.ended_at ? `Ended ${time(a.ended_at)}` : `Lease until ${time(a.lease_until)}` }}</p>
      </details>
      <nav v-if="page > 1 || data.more" class="flex items-center justify-between"><UButton :disabled="page <= 1" :to="{query:{page:page-1}}" label="Previous" />Page {{ page }}<UButton :disabled="!data.more" :to="{query:{page:page+1}}" label="Next" /></nav>
    </template>
  </main>
</template>
