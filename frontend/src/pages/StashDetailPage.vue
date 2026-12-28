<script setup lang="ts">
import { usePage, useWork } from '../api/browser'
import ItemTable from '../components/ItemTable.vue'
import ReadState from '../components/ReadState.vue'
import MetaLine from '../components/MetaLine.vue'
const { data, page, retry, error } = usePage('Inventory')
const { pending, problem, submit } = useWork()
</script>

<template>
  <main class="mx-auto max-w-4xl space-y-8 px-4 py-8 sm:px-8">
    <ReadState :error="error" :snapshot="data?.snapshot" :page="page" :more="data?.more" @retry="retry">
      <template v-if="data?.stash">
        <header class="space-y-2">
          <h1 class="truncate font-mono text-2xl leading-tight text-highlighted">{{ data.stash.name }}</h1>
          <MetaLine :items="[{text:`${data.stash.known} known Items`}, {text:data.snapshot.state === 'missing' ? 'Preservation unknown' : `${data.stash.preserved} preserved`}]" />
        </header>
        <section class="space-y-3">
          <h2 class="text-base font-medium text-highlighted">Inputs <span class="font-mono text-sm text-muted">{{ data.stash.inputs }}</span></h2>
          <p v-if="!data.inputs.length" class="text-sm text-muted">No Inputs attached.</p>
          <p v-if="data.stash.inputs > data.inputs.length" class="text-sm text-muted">Showing the first {{ data.inputs.length }} Inputs.</p>
          <details v-for="{input, runs} in data.inputs" :key="input.id" class="space-y-3 rounded-md bg-muted p-3 text-sm [overflow-wrap:anywhere]">
            <summary class="cursor-pointer">
              <span class="font-mono text-highlighted">{{ input.plugin ?? input.component }} {{ input.entry }}</span>
              <span class="mt-1 block text-xs text-muted">{{ runs[0] ? `Latest ${runs[0].intent} · ${runs[0].state} · ${runs[0].coverage ?? 'coverage unknown'}` : 'No discovery Runs' }} · Input details</span>
            </summary>
            <div class="flex flex-wrap gap-2">
              <UButton v-if="input.component === 'external'" label="Refresh" :disabled="pending" @click="submit({action:'refresh', input:input.id})" />
              <UButton label="Complete discovery" variant="outline" :disabled="pending" @click="submit({action:'complete', input:input.id})" />
            </div>
            <p class="text-xs text-muted"><template v-if="input.component === 'external'">Refresh checks recent changes. </template>Complete discovery enumerates the source. Neither acquires media.</p>
            <p v-if="problem" role="alert" class="text-error">{{ problem }}</p>
            <p>Input <span class="font-mono">{{ input.id }}</span></p>
            <p v-if="input.revision">Package revision <span class="font-mono">{{ input.revision }}</span></p>
            <h3 class="font-medium">Recent discovery Runs · up to 10</h3>
            <div v-for="run in runs" :key="run.id" class="space-y-1 border-t border-default pt-2">
              <p>{{ run.intent === 'complete' ? 'Complete enumeration' : 'Refresh' }} · {{ run.state }} · {{ run.coverage ?? 'coverage unknown' }}</p>
              <p class="text-xs text-muted">{{ new Date(run.admitted_at).toLocaleString() }} · {{ run.items }} observed · {{ run.batches }} {{ run.batches === 1 ? 'batch' : 'batches' }}</p>
              <p class="font-mono text-xs text-muted">Run {{ run.id }} · <RouterLink class="underline" :to="`/status/${run.assignment}`">Assignment {{ run.assignment }}</RouterLink></p>
            </div>
          </details>
        </section>
        <section class="space-y-3">
          <h2 class="text-base font-medium text-highlighted">Catalogue</h2>
          <ItemTable :inventory="data" />
        </section>
      </template>
    </ReadState>
  </main>
</template>
