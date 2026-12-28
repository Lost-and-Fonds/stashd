<script setup lang="ts">
import { usePage } from '../api/browser'
import ReadState from '../components/ReadState.vue'
import MetaLine from '../components/MetaLine.vue'
const { data, page, retry, error } = usePage('Stashes')
function monogram(name: string) { return name.charAt(0).toUpperCase() }
</script>

<template>
  <main class="mx-auto max-w-4xl space-y-6 px-4 py-8 sm:px-8">
    <h1 class="text-2xl font-semibold text-highlighted">Stashes</h1>
    <ReadState :error="error" :snapshot="data?.snapshot" :page="page" :more="data?.more" @retry="retry">
      <div v-if="!data?.stashes.length" class="rounded-md border border-dashed border-default p-8 text-center">No Stashes on this page.</div>
      <div v-else class="divide-y divide-default rounded-md border border-default">
        <RouterLink v-for="stash in data.stashes" :key="stash.id" :to="`/stashes/${stash.id}`" class="flex items-center gap-3 p-4 hover:bg-elevated/40">
          <div class="flex size-11 shrink-0 items-center justify-center rounded-md bg-elevated font-mono text-sm text-muted">{{ monogram(stash.name) }}</div>
          <div class="min-w-0 flex-1 space-y-1">
            <h2 class="truncate font-mono text-base text-highlighted">{{ stash.name }}</h2>
            <MetaLine :items="[{text:`${stash.inputs} Input${stash.inputs === 1 ? '' : 's'}`}, {text:`${stash.known} known`}, {text:data.snapshot.state === 'missing' ? 'Preservation unknown' : `${stash.preserved} preserved`}]" />
          </div>
          <UIcon name="i-lucide-chevron-right" class="size-4 text-muted" />
        </RouterLink>
      </div>
    </ReadState>
  </main>
</template>
