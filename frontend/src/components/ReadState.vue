<script setup lang="ts">
import type { Schema } from '../api/browser'
defineProps<{ error: string, snapshot?: Schema['Snapshot'], page: number, more?: boolean }>()
defineEmits<{ retry: [] }>()
</script>

<template>
  <div v-if="error" role="alert" class="space-y-2">
    <UAlert color="error" variant="subtle" icon="i-lucide-circle-alert" title="Could not load this page" :description="error" />
    <UButton color="neutral" label="Try again" @click="$emit('retry')" />
  </div>
  <div v-else-if="!snapshot" role="status" class="flex items-center gap-2 rounded-md bg-muted p-4 text-sm text-muted">
    <UIcon name="i-lucide-loader-circle" class="size-4 animate-spin" />Loading…
  </div>
  <template v-else>
    <UAlert v-if="snapshot.state !== 'snapshot'" color="warning" variant="subtle"
      :title="snapshot.state === 'missing' ? 'Vault index unavailable' : snapshot.state === 'partial' ? `Incomplete Vault index · ${snapshot.incidents} incidents` : 'Vault index is over a day old'"
      description="Preservation may not be reflected here." />
    <slot />
    <nav v-if="page > 1 || more" aria-label="Pages" class="flex items-center justify-between gap-2 font-mono text-sm">
      <UButton color="neutral" variant="outline" :disabled="page <= 1" :to="{query:{...$route.query,page:page-1}}" label="Previous" />
      <span>Page {{ page }}</span>
      <UButton color="neutral" variant="outline" :disabled="!more" :to="{query:{...$route.query,page:page+1}}" label="Next" />
    </nav>
    <details class="text-xs text-muted [overflow-wrap:anywhere]">
      <summary class="cursor-pointer">Vault index · {{ snapshot.indexed_at ? new Date(snapshot.indexed_at).toLocaleString() : 'unavailable' }}</summary>
      <p class="my-1">A projection of verified records at indexing time, not a fresh fixity check. A missing entry does not prove archival absence.</p>
      <span class="font-mono">{{ snapshot.vault }}</span>
    </details>
  </template>
</template>
