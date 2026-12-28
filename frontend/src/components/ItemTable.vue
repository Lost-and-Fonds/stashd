<script setup lang="ts">
import type { TableColumn } from '@nuxt/ui'
import { preservation, title, type Item, type Schema } from '../api/browser'

defineProps<{ inventory: Schema['Inventory'] }>()
const columns: TableColumn<Item>[] = [{accessorKey:'id', header:'Item'}, {accessorKey:'version', header:'Vault index'}]
const tableUi = { thead: 'bg-elevated/60', th: 'font-mono text-xs uppercase tracking-wider text-dimmed py-2 px-3', td: 'py-2 px-3', tbody: 'divide-y divide-default/60 [&_tr]:transition-colors [&_tr]:hover:bg-elevated/60' }
</script>

<template>
  <div v-if="!inventory.items.length" class="rounded-md bg-muted p-4 text-center text-sm text-muted">
    {{ inventory.stash ? 'No known Items on this page.' : 'No indexed Items on this page.' }}
  </div>
  <template v-else>
    <div class="hidden overflow-hidden rounded-md border border-default bg-muted md:block">
      <UTable :data="inventory.items" :columns="columns" :ui="tableUi" class="text-sm">
        <template #id-cell="{ row }">
          <RouterLink :to="`/vault/${row.original.id}`" class="block whitespace-normal font-mono text-highlighted hover:text-primary [overflow-wrap:anywhere]">{{ title(row.original) }}</RouterLink>
        </template>
        <template #version-cell="{ row }"><span class="text-xs" :class="row.original.version ? 'text-success' : 'text-muted'">{{ preservation(row.original,inventory.snapshot) }}</span></template>
      </UTable>
    </div>
    <div class="space-y-2 md:hidden">
      <RouterLink v-for="item in inventory.items" :key="item.id" :to="`/vault/${item.id}`" class="flex items-center gap-3 rounded-md bg-muted p-3 transition-colors hover:bg-elevated/40">
        <div class="min-w-0 flex-1">
          <p class="font-mono text-sm text-highlighted [overflow-wrap:anywhere]">{{ title(item) }}</p>
          <p class="mt-1 text-xs" :class="item.version ? 'text-success' : 'text-muted'">{{ preservation(item,inventory.snapshot) }}</p>
        </div>
        <UIcon name="i-lucide-chevron-right" class="size-4 text-muted" />
      </RouterLink>
    </div>
  </template>
</template>
