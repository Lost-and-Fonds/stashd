# Browsing an existing Vault

This is the first private browser milestone, [slices 0–1](frontend-reconciliation.md),
not a replacement installation or a migration guide. The application owns one
Vue frontend. Source import `6b10f00` preserves the reviewed PHP frontend at
`39f2fa8d8c0089e8fe573092d6dd7b2471ad9a66` separately from its Rust adaptations.
The shell, typography, palette, compact Input rows, tables and phone layouts
come from that frontend; its [design record](../frontend/planning/DECISIONS.md)
is retained. Unrouted PHP-era controls and components are reference source for
later slices, not supported capabilities. No PHP service, Mercure hub, runtime
icon service, plugin execution or sibling checkout is needed to browse.

## What is available

`/` leads to `/stashes`. Sign in at `/login`. Open `/stashes/:id` for the
Input revision, recent discovery Runs and paginated Catalogue. `/vault` lists
projected heads independently of membership. `/vault/:id` is the same detail
surface from either list. A Catalogue UUID is the suffix of the exact
`urn:uuid:` identity; standalone records without such a URI use the archival
Item object URN. Selecting `?version=v1` changes the historical record, **not**
the source observation or head. Expand the Asset components and archived
metadata to see logical file evidence, exact versions and available capture
provenance. File sizes are decimal logical byte counts, not physical space.

[OpenAPI](openapi.yaml) defines the same-origin application API, separate
from the external plugin protocol. The only POSTs are login and logout.
The Laravel Rust web group supplies encrypted cookies, session and forgery
protection; protected reads also require the owner session. Login is throttled.
The application checks the configured origin, returns redacted errors, and
does not fall back to SPA HTML for missing API paths. Polling here means
refetch on navigation, reload and retry, not a live activity feed. There is
no browser job admission, playback, export, editing, settings, Status or
Broadcast surface. Independent editorial selection/ignore is not yet a domain
capability; no selection or upstream availability is inferred. A Run's state
and coverage describe that Run, not the channel's archival state.

The [read queries](../src/browser/reads.rs) use model-backed PostgreSQL reads:
25 rows plus lookahead, bounded page number, up to ten Inputs and ten recent
Runs each, up to eight observed facets, 100 pins and 100 files per pin with
truncation flags. Stash counts are aggregates, not estimates from a page.
Offset pagination is deterministic for unchanged data; pages are not a frozen
multi-request snapshot. Approved display fields are selected rather than
forwarding arbitrary provider JSON, paths or source URLs. The browser selects
known observation schemas for title presentation and falls back to identity.

The [verified rebuild](../src/records_and_archives/projection.rs) reads the
Vault and checks historical records and exact dependencies under the existing
publication lock. It atomically replaces the disposable projection including
heads, pin file evidence and a per-Vault indexing witness. This **does not**
give SQL archival authority. Use `vault:rebuild-projection` deliberately after
publication or when the index needs refreshing; do not serve through a rebuild
if a consistent cross-query view is required. No automatic indexing is implied.
`missing` means no completed scan, `partial` means incidents were isolated,
`stale` means a clean scan older than 24 hours. Even a recent clean `snapshot`
is evidence only as of the scan. A missing row never proves destruction or
absence. Browser reads neither walk the Vault nor verify payloads; use existing
verified CLI reads for an authoritative check.

## Build, verify and run privately

From Core with the pinned Rust toolchain, Node 22.24 or compatible, npm,
PostgreSQL client and the test suite's disposable Podman PostgreSQL image:

```sh
cargo fmt --all --check
cargo clippy --workspace --locked --all-targets --all-features -- -D warnings
cargo test --workspace --locked --all-features
cargo build --locked
python3 -B tests/persistence_architecture.py
python3 -B tests/persistence_acceptance.py
(
  cd frontend
  npm ci
  npm ci --prefix contract
  npm run check --prefix contract
  npm run check:fixtures
  npm run typecheck
  npm run build
  npx playwright install --only-shell chromium
)
python3 -B tests/browser_acceptance.py
cargo build --release --locked
```

Use `npm run generate --prefix frontend/contract` after changing OpenAPI. The
generator's TypeScript 5 peer is isolated from the application's TypeScript 6.
The disposable test launches the real application, uses a random temporary
owner, validates HTTP responses against the contract and runs Chromium on desktop
and at 390 × 844. It creates local test records only. Do **not** point that
harness at an existing archive.

For an existing isolated Rust installation, deploy the **normal** release
binary and the complete contents of `frontend/dist/` into a dedicated `public/`
below the web process working directory. Keep that directory read-only; never
serve a checkout, the Vault, keys, credentials or plugin store. Keep the
existing PostgreSQL connection and storage configuration for maintenance.
Run `migrate --force` only after reviewing pending migrations and preserving
recovery options. Confirm `vault:identity`, then deliberately run
`vault:rebuild-projection` with the Vault owner's normal lock access. Review
incidents before interpreting counts. If needed, use `stash:create NAME` and
`stash:input:attach STASH_ID INPUT_ID` with verified existing identities;
these are operator changes, **not** part of browsing.

Set `APP_ENV=production`, `APP_DEBUG=false`, a dedicated valid Laravel
`APP_KEY`, `APP_URL` equal to the exact private browser origin, `DB_CONNECTION=postgres`,
`DATABASE_URL` and `STASHD_BROWSER_VAULT` equal to the verified Vault identifier.
Create the singleton once with `stashd-core browser:create-owner USERNAME`
reading a strong 16–72 byte password from protected stdin (never argv or logs).
No unauthenticated setup or password-reset endpoint exists. Run one
`stashd-core serve --host 127.0.0.1 --port PORT` behind private transport.
Use a dedicated loopback origin with SSH forwarding for the trial; HTTP cookies
are only suitable on that local, tunnelled boundary. Use Secure cookies over
HTTPS. Sessions are server-side in memory and end on service restart. Logout
also rotates Laravel's remember token; do not assume all authentication traffic
can use a read-only transaction. The web process needs no Vault access.
Stop the browser before database shutdown. Do not expose the listener publicly,
replace PHP, start workers or change custody configuration to enable browsing.

## Verification — 28 December 2026 NZDT

- Import `6b10f00`, Rust read service and OpenAPI `211676f`, client and
  tests `faa5054`, selected-version presentation and notices `9627177`.
  The native build used `cargo build --release --locked`, not a fault build.
- Disposable: fmt, workspace Clippy with warnings denied, 30 tests plus the two
  PostgreSQL-dependent tests through `persistence_acceptance.py`, 23-table
  model boundary and `projection_acceptance.py` (including atomic rollback and
  incident isolation) passed. Both locked npm installs, generated-type check,
  production fixture check, TypeScript and Vite passed. Vite warned about a
  JS chunk over 500 kB. Icons were bundled after CSP exposed runtime requests
  to an external service; both final browser projects checked for those requests.
- `browser_acceptance.py` exercised seven operations with real HTTP and OpenAPI
  response validation, CSRF, auth refusal/logout, static isolation, malformed
  identifiers and pagination, 27 known local Items, independent Vault content,
  missing and stale indexes, a failed check after the upstream went offline,
  two historical pins and escaped hostile metadata. Desktop and 390 px
  Chromium smoke checks covered real login, navigation, hard reload, loading,
  empty, error, unknown and disclosure states. No live provider was needed.
- Separate private deployment: the existing Rust installation had no Stash
  or index. One Stash was attached to the existing active Input, not the
  earlier trial Inputs. One deliberate rebuild indexed four Item versions,
  six pin rows and no incidents. A separate loopback browser process on the
  same database was checked for denied access to the Vault and existing key.
  The custody authority, database and legacy PHP deployment were not replaced.
- On both 1440 × 920 and 390 × 844 Chromium viewports the authenticated UI
  traversed nine pages. All 225 distinct Oculus Imperia Catalogue identities,
  source associations, displayed titles and observation fields matched the
  earlier independent CLI enumeration plus subsequent refresh. Both exhaustive
  225-Item Runs and the later 15-observation indeterminate refresh remained
  separate. One channel Item had projected versions; 224 had no indexed
  preservation. An unpublished Item opened on the same surface without Assets.
- The independent Vault list also contained the filesystem fixture. For
  *Beastmen: Chaos Abhumans*, selecting and reloading v1 and v2 matched the
  independently inspected Item records and exact media and metadata Asset
  versions. Each had video, audio and metadata components (101,581,236 logical
  bytes per version). File identities, logical sizes, SHA-512, receipts,
  Attempts, transactions and capture basis matched. This is not a new download,
  unique storage measurement, or proof of upstream availability.
- Before/after comparisons matched the existing Vault identity, all 50 object
  files including 15 inventories and sidecars, 110 extension files, catalogue
  mappings, Runs, acquisitions and transaction evidence. No new assignments,
  leases or workers. Both PHP containers remained healthy with unchanged
  start times and restart counts. Deployment details, access material and
  browser captures are intentionally outside the repository.
