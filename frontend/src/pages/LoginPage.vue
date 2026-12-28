<script setup lang="ts">
import { ref } from 'vue'
import { useRoute, useRouter } from 'vue-router'
import { login } from '../api/browser'

const route = useRoute()
const router = useRouter()
const username = ref('')
const password = ref('')
const error = ref('')
const loading = ref(false)

async function submit(): Promise<void> {
  error.value = ''
  loading.value = true
  try {
    await login({ username: username.value, password: password.value })
    const target = route.query.return_to
    await router.replace(typeof target === 'string' && /^\/(stashes|vault|status)(?:[/?]|$)/.test(target) ? target : '/stashes')
  } catch (e) {
    error.value = e instanceof Error ? e.message : 'Could not reach the server.'
  } finally {
    password.value = ''
    loading.value = false
  }
}
</script>

<template>
  <main class="flex min-h-svh items-center justify-center px-5">
    <div class="w-full max-w-sm">
      <div class="mb-6 text-center">
        <div class="font-mono text-2xl font-semibold tracking-tight">stashd<span class="text-primary">_</span></div>
        <p class="mt-2 text-[13px] text-muted">Because the internet forgets.</p>
      </div>
      <form class="space-y-3 rounded-lg border border-default bg-elevated/60 p-5" @submit.prevent="submit">
        <UAlert v-if="error" color="error" variant="subtle" icon="i-lucide-circle-alert" :description="error" />
        <UFormField label="Username" required>
          <UInput v-model="username" autocomplete="username" required class="w-full" />
        </UFormField>
        <UFormField label="Password" required>
          <UInput v-model="password" type="password" autocomplete="current-password" required class="w-full" />
        </UFormField>
        <UButton block type="submit" :loading="loading" label="Sign in" />
      </form>
    </div>
  </main>
</template>
