import { defineConfig, devices } from '@playwright/test'

if (!process.env.STASHD_BASE_URL || !process.env.STASHD_TEST_PASSWORD) throw new Error('Run tests/browser_acceptance.py against a disposable Core installation.')
export default defineConfig({
  testDir: './e2e',
  workers: 1,
  forbidOnly: true,
  reporter: 'list',
  use: { baseURL: process.env.STASHD_BASE_URL, trace: 'off' },
  projects: [
    { name: 'desktop', use: { ...devices['Desktop Chrome'] } },
    { name: 'phone', use: { ...devices['Desktop Chrome'], viewport: { width: 390, height: 844 }, isMobile: true, hasTouch: true } }
  ]
})
