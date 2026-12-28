<script setup lang="ts">
import { usePage } from '../api/browser'
import ReadState from '../components/ReadState.vue'
import ItemTable from '../components/ItemTable.vue'
const { data, page, retry, error } = usePage('Inventory')
</script>

<template>
  <main class="mx-auto max-w-4xl space-y-6 px-4 py-8 sm:px-8">
    <header class="space-y-1.5">
      <h1 class="text-2xl font-semibold text-highlighted">Vault</h1>
      <p class="text-sm text-muted">Indexed preserved Items, including those outside your Stashes.</p>
    </header>
    <ReadState :error="error" :snapshot="data?.snapshot" :page="page" :more="data?.more" @retry="retry">
      <ItemTable v-if="data" :inventory="data" />
    </ReadState>
  </main>
</template>
