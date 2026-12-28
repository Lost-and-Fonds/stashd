# NOW

**Rust Core supersession.** The planning files in this directory preserve the
imported PHP frontend's design history at `39f2fa8`. `DECISIONS.md` remains
the visual reference. The phase notes below, inventory, state matrix, roadmap
and integration gaps are historical, not available features. See the
[ratified slices](../../docs/frontend-reconciliation.md) and
[browser runbook](../../docs/browser.md) for actual routes and limitations.

## Current phase

**Phase 4 — Pages, one slice at a time**

## Goal

Build approved Stashd pages one slice at a time on the established visual
foundation, using fixtures/local state until the explicit integration phase.

## Allowed in this phase

- the specifically requested page slice
- fixture/local interactions needed to review that slice
- responsive behavior for desktop and phone-sized layouts
- build/typecheck fixes inside the frontend

## Explicitly not in this phase

- backend/API integration
- auth integration
- global state architecture
- legacy UI changes
- production build/deployment integration with the PHP app
- adjacent pages or approved slices not named by the current task

## Stop condition

Stop when the requested slice is reviewable with fixtures/local state and the
relevant build/typecheck checks pass.

Then wait for visual feedback or the next explicitly requested slice.
