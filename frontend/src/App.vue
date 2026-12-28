<script setup lang="ts">
import { useRoute, useRouter } from 'vue-router'
import { ref, watch } from 'vue'
import { startLiveUpdates } from './live/operations'
import { logout } from './api/browser'

const open = ref(false)
const failed = ref(false)

const route = useRoute()
const router = useRouter()
watch(() => route.matched.length > 0 && route.name !== 'login', (enabled, _, cleanup) => {
  if (enabled) cleanup(startLiveUpdates())
}, { immediate: true })

async function signOut(): Promise<void> {
  open.value = false
  failed.value = false
  try {
    await logout()
    await router.replace({ name: 'login' })
  } catch {
    failed.value = true
  }
}

const primaryLinks = [
  { label: 'Stashes', icon: 'i-lucide-inbox', to: '/stashes' },
  { label: 'Vault', icon: 'i-lucide-archive', to: '/vault' },
  { label: 'Status', icon: 'i-lucide-activity', to: '/status' }
]

</script>

<template>
  <UApp>
    <div class="flex min-h-svh flex-col">
      <header v-if="route.path !== '/login'" class="flex h-14 shrink-0 items-center gap-1 border-b border-default px-4 sm:px-6">
        <RouterLink to="/" class="mr-2 shrink-0 font-mono text-lg text-highlighted">
          stashd<span class="text-primary">_</span>
        </RouterLink>

        <nav class="hidden items-center gap-1 md:flex" aria-label="Primary navigation">
          <RouterLink v-for="item in primaryLinks" :key="item.to" :to="item.to" class="rounded-md px-2.5 py-1.5 font-mono text-sm text-muted transition-colors hover:bg-elevated/50 hover:text-highlighted">
            {{ item.label }}
          </RouterLink>
        </nav>

        <div class="ml-auto hidden items-center gap-2 md:flex">
          <UButton label="Sign out" variant="ghost" color="neutral" size="sm" class="font-mono" @click="signOut" />
        </div>

        <UDrawer v-model:open="open" title="Navigation" direction="left" :handle="false" class="ml-auto md:hidden">
          <UButton icon="i-lucide-menu" variant="ghost" color="neutral" aria-label="Open navigation" />
          <template #body>
            <div class="flex w-64 flex-col gap-6">
              <p class="font-mono text-lg text-highlighted">
                stashd<span class="text-primary">_</span>
              </p>
              <nav class="flex flex-col gap-1" aria-label="Primary navigation">
                <RouterLink v-for="item in primaryLinks" @click="open = false" :key="item.to" :to="item.to" class="rounded-md px-2.5 py-2 font-mono text-sm text-muted transition-colors hover:bg-elevated/50 hover:text-highlighted">
                  {{ item.label }}
                </RouterLink>
                <UButton label="Sign out" variant="ghost" color="neutral" class="font-mono" @click="signOut" />
              </nav>
            </div>
          </template>
        </UDrawer>
      </header>

      <main class="min-h-0 flex-1 overflow-y-auto">
        <UAlert v-if="failed" color="error" title="Sign out could not be confirmed. Reload and try again." />
        <RouterView />
      </main>
    </div>
  </UApp>
</template>
