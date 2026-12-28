import { createRouter, createWebHistory } from 'vue-router'
import LoginPage from '../pages/LoginPage.vue'
import StashesPage from '../pages/StashesPage.vue'
import StashDetailPage from '../pages/StashDetailPage.vue'
import VaultPage from '../pages/VaultPage.vue'
import VaultItemPage from '../pages/VaultItemPage.vue'
import NotFoundPage from '../pages/NotFoundPage.vue'
import { owner } from '../api/browser'

const router = createRouter({
  history: createWebHistory(),
  scrollBehavior: (_to, _from, saved) => saved ?? { top: 0 },
  routes: [
    { path: '/', redirect: '/stashes' },
    { path: '/login', name: 'login', component: LoginPage },
    { path: '/status', component: () => import('../pages/StatusPage.vue') },
    { path: '/status/:id', component: () => import('../pages/OperationPage.vue') },
    { path: '/stashes', component: StashesPage },
    { path: '/stashes/:id', component: StashDetailPage },
    { path: '/vault', component: VaultPage },
    { path: '/vault/:id', component: VaultItemPage },
    { path: '/:pathMatch(.*)*', component: NotFoundPage }
  ]
})
router.beforeEach(async to => {
  if (to.name === 'login') return
  try { await owner() } catch { return { name: 'login', query: { return_to: to.fullPath } } }
})
export default router
