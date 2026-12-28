<script setup lang="ts">
import type { TableColumn } from '@nuxt/ui'
import { computed, ref, watch } from 'vue'
import { preservation, title, useWork, type Item, type Schema } from '../api/browser'

const props = defineProps<{ inventory: Schema['Inventory'] }>()
const { pending, problem, submit } = useWork()
const checked = ref<string[]>([])
const eligible = (item: Item) => !!props.inventory.stash && !!item.selection && !item.selection.assignment
const selected = computed(() => props.inventory.items.filter(i => eligible(i) && checked.value.includes(i.selection!.observation)))
watch(selected, rows => {
  if (rows.length !== checked.value.length) checked.value = rows.map(r => r.selection!.observation)
})
function disabled(item: Item) {
  return pending.value || (checked.value.length >= 10 && !checked.value.includes(item.selection!.observation)) || (!!selected.value.length && selected.value[0].input_id !== item.input_id)
}
function acquire() {
  const input = selected.value[0]?.input_id
  if (!input || !confirm(`Acquire these ${selected.value.length} Items? This may transfer media and publish new versions.\n${selected.value.map(title).join('\n')}`)) return
  void submit({ action:'acquire', input, observations:[...checked.value] })
}
const columns: TableColumn<Item>[] = [{accessorKey:'id', header:'Item'}, {accessorKey:'version', header:'Vault index'}]
const tableUi = { thead: 'bg-elevated/60', th: 'font-mono text-xs uppercase tracking-wider text-dimmed py-2 px-3', td: 'py-2 px-3', tbody: 'divide-y divide-default/60 [&_tr]:transition-colors [&_tr]:hover:bg-elevated/60' }
</script>

<template>
  <div v-if="!inventory.items.length" class="rounded-md bg-muted p-4 text-center text-sm text-muted">
    {{ inventory.stash ? 'No known Items on this page.' : 'No indexed Items on this page.' }}
  </div>
  <template v-else>
    <div v-if="inventory.stash" class="space-y-2">
      <p class="text-xs text-muted">Select up to 10 Items from one Input on this page. Open an Item for individual acquisition or existing work.</p>
      <UButton v-if="checked.length" :label="`Acquire selected (${checked.length})`" :loading="pending" @click="acquire" />
      <p v-if="problem" role="alert" class="text-sm text-error">{{ problem }}</p>
    </div>
    <div class="hidden overflow-hidden rounded-md border border-default bg-muted md:block">
      <UTable :data="inventory.items" :columns="columns" :ui="tableUi" class="text-sm">
        <template #id-cell="{ row }">
          <div class="flex items-center gap-3">
          <input v-if="eligible(row.original)" v-model="checked" type="checkbox" :aria-label="`Select ${title(row.original)}`" :disabled="disabled(row.original)" :value="row.original.selection!.observation" />
          <RouterLink :to="`/vault/${row.original.id}`" class="block whitespace-normal font-mono text-highlighted hover:text-primary [overflow-wrap:anywhere]">{{ title(row.original) }}</RouterLink>
          </div>
        </template>
        <template #version-cell="{ row }"><span class="text-xs" :class="row.original.version ? 'text-success' : 'text-muted'">{{ preservation(row.original,inventory.snapshot) }}</span></template>
      </UTable>
    </div>
    <div class="space-y-2 md:hidden">
      <div v-for="item in inventory.items" :key="item.id" class="flex items-center gap-3 rounded-md bg-muted p-3 transition-colors hover:bg-elevated/40">
        <input v-if="eligible(item)" v-model="checked" class="size-5" type="checkbox" :aria-label="`Select ${title(item)}`" :disabled="disabled(item)" :value="item.selection!.observation" />
        <RouterLink :to="`/vault/${item.id}`" class="flex min-w-0 flex-1 items-center gap-3">
        <div class="min-w-0 flex-1">
          <p class="font-mono text-sm text-highlighted [overflow-wrap:anywhere]">{{ title(item) }}</p>
          <p class="mt-1 text-xs" :class="item.version ? 'text-success' : 'text-muted'">{{ preservation(item,inventory.snapshot) }}</p>
        </div>
        <UIcon name="i-lucide-chevron-right" class="size-4 text-muted" />
        </RouterLink>
      </div>
    </div>
  </template>
</template>
