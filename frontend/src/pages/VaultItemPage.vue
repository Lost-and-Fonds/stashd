<script setup lang="ts">
import { computed } from 'vue'
import { identity, preservation, title, usePage, useWork } from '../api/browser'
import ReadState from '../components/ReadState.vue'
const { data, page, retry, error } = usePage('Detail')
const record = computed(() => data.value?.record)
const { pending, problem, submit } = useWork()
function acquire() {
  const item = data.value?.item
  if (!item?.selection || !item.input_id || item.selection.assignment) return
  if (confirm(`Acquire ${title(item)} from the selected observation? This may transfer media and publish a new version.`)) {
    void submit({action:'acquire',input:item.input_id,observations:[item.selection.observation]})
  }
}
</script>

<template>
  <main class="mx-auto max-w-2xl space-y-8 px-4 py-8 [overflow-wrap:anywhere] sm:px-8">
    <ReadState :error="error" :snapshot="data?.snapshot" :page="page" :more="data?.more" @retry="retry">
      <template v-if="data">
        <header class="space-y-2">
          <h1 class="font-mono text-2xl leading-tight text-highlighted">{{ title(data.item) }}</h1>
          <p class="text-sm text-muted">{{ record ? `${record.contract === 'stashd:plugin@0.20.0' && record.outcome !== 'complete' ? 'Partially preserved' : 'Preserved'} · viewing ${record.version} · latest indexed ${data.item.version}` : preservation(data.item,data.snapshot) }}</p>
        </header>
        <section v-if="data.item.selection" class="space-y-2 text-sm">
          <template v-if="data.item.selection.assignment">
            <UButton label="View acquisition" :to="`/status/${data.item.selection.assignment}`" />
            <p class="text-xs text-muted">This observation already has work. Check its recovery options or discover a new observation before re-acquiring.</p>
          </template>
          <UButton v-else :label="data.item.version ? 'Re-acquire' : 'Acquire'" :loading="pending" @click="acquire" />
          <p class="font-mono text-xs text-muted">Source Run {{ data.item.selection.run }}</p>
          <p v-if="problem" role="alert" class="text-error">{{ problem }}</p>
        </section>
        <details class="space-y-2 rounded-md bg-muted p-3 text-sm">
          <summary class="cursor-pointer">Identity and source observations</summary>
          <p>Item <span class="font-mono">{{ identity(data.item) }}</span></p>
          <p v-if="data.item.input_id">Input <span class="font-mono">{{ data.item.input_id }}</span></p>
          <p v-if="data.item.source_id">Source <span class="font-mono">{{ data.item.source_id }}</span></p>
          <p v-if="data.item.observation?.id">Observed ID <span class="font-mono">{{ data.item.observation.id }}</span></p>
          <div v-for="(facet,index) in data.item.observation?.facets" :key="index" class="border-t border-default pt-2 font-mono">
            <p>{{ facet.schema }}</p><p v-if="facet.title">{{ facet.title }}</p>
            <p v-if="facet.channel">Channel {{ facet.channel }}</p><p v-if="facet.published">Published {{ facet.published }}</p>
          </div>
          <p class="text-xs text-muted">Current upstream availability is unknown. Discovery does not queue preservation.</p>
        </details>
        <template v-if="record">
          <section class="space-y-3">
            <h2 class="text-base font-medium text-highlighted">Item versions</h2>
            <div class="flex flex-wrap gap-2">
              <UButton v-for="v in data.versions" :key="v" :to="{query:{...$route.query,version:v}}" :variant="record.version === v ? 'solid' : 'outline'" :label="v" class="font-mono" />
            </div>
            <h2 class="text-base font-medium text-highlighted">Assets pinned by {{ record.version }}</h2>
            <p v-if="!record.assets.length" class="text-sm text-muted">No pins recorded for this version.</p>
            <div v-for="asset in record.assets" :key="asset.id" class="space-y-3 rounded-md bg-muted p-3">
              <h3 class="font-mono text-sm text-highlighted">{{ asset.components[0]?.asset ?? 'Asset' }} · {{ asset.version }}</h3>
              <p class="font-mono text-xs text-muted">{{ asset.id }}</p>
              <details v-for="(component,index) in asset.components" :key="index" class="space-y-2 border-t border-default pt-2 text-xs">
                <summary class="cursor-pointer text-sm">
                  <span class="font-mono">{{ component.name ?? component.file ?? 'Component' }}</span>
                  <span class="ml-2 text-muted">{{ component.media_type ? `${component.media_type} · ` : '' }}{{ component.bytes }} logical {{ component.bytes === '1' ? 'byte' : 'bytes' }}</span>
                </summary>
                <p v-if="component.file">File <span class="font-mono">{{ component.file }}</span></p>
                <p>{{ component.algorithm }} <span class="font-mono">{{ component.digest }}</span></p>
                <p v-if="component.receipt">Receipt <span class="font-mono">{{ component.receipt }}</span></p>
                <p v-if="component.attempt">Attempt <span class="font-mono">{{ component.attempt }}</span></p>
              </details>
              <p v-if="asset.truncated">Showing first 100 components.</p>
            </div>
            <p v-if="record.truncated">Showing first 100 pins.</p>
          </section>
          <details class="space-y-2 rounded-md bg-muted p-3 text-sm">
            <summary class="cursor-pointer">Archived metadata and provenance · {{ record.version }}</summary>
            <p>Object <span class="font-mono">{{ record.id }}</span></p>
            <p v-if="record.title">Title <span class="font-mono">{{ record.title }}</span></p>
            <p v-if="record.transaction">Transaction <span class="font-mono">{{ record.transaction }}</span></p>
            <p v-if="record.scope">Scope <span class="font-mono">{{ record.scope }}</span></p>
            <p v-if="record.basis">Capture basis <span class="font-mono">{{ record.basis }}</span></p>
            <p v-if="record.contract">Contract <span class="font-mono">{{ record.contract }}</span></p>
            <p v-if="record.outcome">Outcome {{ record.outcome }}</p>
            <p v-if="record.enumeration">Enumeration {{ record.enumeration }}</p>
          </details>
        </template>
        <p v-else class="rounded-md bg-muted p-4 text-sm text-muted">No preserved version is available in this index.</p>
      </template>
    </ReadState>
  </main>
</template>
