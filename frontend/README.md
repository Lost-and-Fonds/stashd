# Stashd frontend

The Vue 3 / Vite / TypeScript frontend for Stashd. It uses Vue Router, Nuxt UI
v4 and Tailwind CSS; it is not a Nuxt application.

## Source provenance and exclusions

The imported source is from `Lost-and-Fonds/stashd-core-php` at revision
`39f2fa8d8c0089e8fe573092d6dd7b2471ad9a66`, imported into Core's `frontend/`
in commit `6b10f00`. The upstream frontend history is authored by Hazel. The
upstream `composer.json` declares MIT and the upstream tree has no LICENSE
file; see `public/THIRD-PARTY.txt` for the source and asset notices.

The import excludes the PHP application, PHP dependency directories, generated
files, secrets and deployment state. The frontend is self-hosted and does not
use an external CDN for its assets.

`planning/DECISIONS.md` preserves the approved UI decisions. The other planning
files are historical reference material, not statements of current Rust Core
capabilities.

For authenticated Status, SSE, discovery and selected acquisition use the
[Core runbook](../docs/browser.md). `e2e/operations.spec.ts` needs the real
supervised fixture in `tests/browser_operations.sh`; the browse-only suite
intentionally skips it. Never run the write workflow against a live archive.

## Build and development

Run these commands from `frontend/`:

```bash
npm ci
npm run check:fixtures
npm run build
```

`npx vite build` performs the asset build directly. The production output is
`dist/`; Vite cleans it before building and copies `public/` into it. Vite also
generates `dist/DEPENDENCIES.md` for JavaScript dependency notices.

For development:

```bash
npm run dev
```

Vite listens only on loopback at `http://127.0.0.1:5174/`. This is for asset
work only, not an API server. Follow the [browser runbook](../docs/browser.md)
for a real same-origin build, generated types and Playwright acceptance.

## Supported first-slice routes

The supported route set is limited to login, Stashes, Stash detail, Vault and
the shared Item detail route:

- `/login`
- `/stashes` (`/` redirects here)
- `/stashes/:id`
- `/vault`
- `/vault/:id`

Other imported pages and routes are legacy reference material, not supported
first-slice capabilities.
