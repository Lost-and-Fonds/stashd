import { defineConfig } from 'vite'
import vue from '@vitejs/plugin-vue'
import ui from '@nuxt/ui/vite'

export default defineConfig({
  root: '.',
  publicDir: 'public',
  build: {
    outDir: 'dist',
    emptyOutDir: true,
    license: { fileName: 'DEPENDENCIES.md' }
  },
  server: {
    host: '127.0.0.1',
    port: 5174,
    strictPort: true,
    watch: {
      ignored: ['**/.env', '**/dist/**']
    }
  },
  plugins: [
    vue(),
    ui({
      // ponytail: no light/dark toggle yet, so skip the color-mode runtime
      // and let the static `class="dark"` in index.html decide the theme.
      colorMode: false,
      // Never fetch interface assets from the public Iconify service.
      icon: { clientBundle: { icons: ['lucide:menu', 'lucide:loader-circle', 'lucide:circle-alert', 'lucide:chevron-right'] } },
      ui: {
        colors: {
          primary: 'amber',
          neutral: 'stone'
        }
      }
    })
  ]
})
