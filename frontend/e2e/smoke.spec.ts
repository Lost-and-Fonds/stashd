import { expect, test } from '@playwright/test'

test('UI boots, authenticates, browses the Catalogue and Vault, and survives a hard reload', async ({ page }, testInfo) => {
  const consoleErrors: string[] = []
  let protectedRequestsBeforeSetup = 0
  let signedIn = false
  page.on('request', request => {
    const url = new URL(request.url())
    if (url.origin !== process.env.STASHD_BASE_URL && url.protocol !== 'data:') consoleErrors.push(`External request: ${url.origin}`)
    if (!signedIn && /\/api\/v1\/(stashes|vault|items)/.test(url.pathname)) protectedRequestsBeforeSetup++
  })
  page.on('console', message => {
    if (message.type() === 'error' && !/status of (401|404)/.test(message.text())) consoleErrors.push(message.text())
  })
  page.on('pageerror', error => consoleErrors.push(String(error)))
  const phone = testInfo.project.name === 'phone'
  const fit = async () => {
    expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(page.viewportSize()!.width)
  }
  const menu = async () => {
    if (phone) await page.getByRole('button', {name:'Open navigation'}).click()
  }
  const next = () => page.getByText('Next',{ exact:true }).click()
  await page.goto('/')
  await expect(page).toHaveURL(/\/login(?:\?.*)?$/)
  await page.goto('/stashes')
  await expect(page.getByRole('button', { name: 'Sign in' })).toBeVisible()
  expect(protectedRequestsBeforeSetup).toBe(0)
  await page.getByLabel('Username').fill('owner')
  await page.getByLabel('Password').fill(process.env.STASHD_TEST_PASSWORD!)
  signedIn = true
  await page.getByRole('button', {name:'Sign in'}).click()
  await page.waitForURL('**/stashes')
  await expect(page.getByRole('heading',{name:'Stashes'})).toBeVisible()
  await expect(page.getByText('Vault index is over a day old')).toBeVisible()
  await page.getByRole('link',{name:/Empty/}).click()
  await expect(page.getByText('No Inputs attached.')).toBeVisible()
  await page.goBack()
  let release!: () => void
  const hold = new Promise<void>(resolve => { release = resolve })
  await page.route('**/api/v1/stashes/*', async route => { await hold; await route.continue() }, { times:1 })
  await page.getByRole('link',{name:/Browser fixture/}).click()
  await expect(page.getByText('Loading…')).toBeVisible()
  release()
  await expect(page.getByText('27 known Items')).toBeVisible()
  await page.locator('summary').filter({hasText:'Input details'}).click()
  await expect(page.getByText(/Complete enumeration · completed · exhaustive/)).toBeVisible()
  await fit()
  await next()
  await expect(page.getByText('Page 2')).toBeVisible()
  const untrusted = page.getByRole('link', {name:/<img onerror=alert\(1\)> observed/})
  await expect(untrusted).toBeVisible()
  await expect(page.locator('img[onerror]')).toHaveCount(0)
  await untrusted.click()
  await expect(page.getByText(/No preserved version/)).toBeVisible()
  await expect(page.getByRole('heading',{name:'<img onerror=alert(1)> observed'})).toBeVisible()
  await expect(page.locator('img[onerror]')).toHaveCount(0)
  await expect(page.getByText('Preservation unknown')).toBeVisible()
  await page.reload()
  await expect(page.getByText('Preservation unknown')).toBeVisible()
  await menu()
  await page.getByRole('link',{name:'Vault',exact:true}).click()
  await expect(page.locator('a[href^="/vault/"]:visible')).toHaveCount(2)
  await page.locator('a[href^="/vault/"]:visible').first().click()
  await expect(page.getByText('Assets pinned by v2')).toBeVisible()
  await page.getByText('v1',{exact:true}).click()
  await expect(page).toHaveURL(/version=v1/)
  await page.reload()
  await expect(page.getByText('Assets pinned by v1')).toBeVisible()
  await page.locator('summary').filter({hasText:'Archived metadata'}).click()
  await expect(page.getByText('<img onerror=alert(1)> version 1')).toBeVisible()
  await expect(page.locator('img[onerror]')).toHaveCount(0)
  await expect(page.getByText('Preserved · viewing v1 · latest indexed v2')).toBeVisible()
  await page.locator('summary').filter({hasText:'logical byte'}).click()
  await fit()
  await page.goto('/vault/11111111-1111-4111-8111-111111111111')
  await expect(page.getByText('Record not found.')).toBeVisible()
  await menu()
  await page.getByRole('button',{name:'Sign out'}).click()
  await expect(page).toHaveURL(/\/login$/)
  expect((await page.request.get('/api/v1/vault')).status()).toBe(401)
  expect(consoleErrors).toEqual([])
})
