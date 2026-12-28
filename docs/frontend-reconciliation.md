# Frontend reconciliation and application API direction

Ratified product direction, 28 December 2026 (NZ). This document governs
frontend integration with Rust Core. It records decisions, source evidence
and implementation gaps; it is not a claim that the browser application or
its HTTP API has been implemented. For the subsequent browser, Status and
selected discovery/acquisition implementation,
see [browser scope and verification](browser.md) and [OpenAPI](openapi.yaml).

## Decisions

1. **One actively developed Stashd frontend, in this repository.** PHP Stashd
   is deprecated. It remains the behavioural/interoperability reference and
   may continue running existing installations until a separate, verified
   migration. Transplant the actual PHP repository's frontend into
   `Lost-and-Fonds/stashd/frontend/`, preserving source provenance, approved
   design decisions, licensing/attribution, build inputs and relevant tests.
   The legacy PHP snapshot is not a second actively developed UI. Do not
   create another frontend repository, long-term dual-backend compatibility
   layer, new dashboard, or new frontend framework. Release Core and its
   frontend together.
2. **Rust-native application HTTP API.** Define a versioned `/api/v1` contract
   reflecting Rust's actual application semantics; reuse PHP endpoint names,
   conventions and response shapes only where they fit. There is no PHP API
   compatibility requirement. Maintain OpenAPI as the application contract,
   generate TypeScript API types where practical, and test correspondence
   between the contract, implementation and client. The application API is
   independent of the versioned external Plugin API.
3. **One Item interface throughout its lifecycle.** A Stash presents known
   Catalogue Items (including discovered, ignored and preserved Items).
   Discovery, selection, preservation, upstream availability and current
   work are distinct facts, not mutually exclusive lifecycle values.
   The Vault is the canonical inventory of actual preservation, independent
   of Stash membership. Use a stable Item identity and detail route from
   discovery onward; display known metadata and an absent/empty Assets
   section until preservation exists. Add Assets, exact versions, pins and
   provenance as they become available. Do not create two competing Item
   models or detail pages. Ignoring or removing membership does not undo
   preservation or authorize deletion. Do not invent archival records for
   unpreserved Items.
4. **Simple day-to-day, inspectable all the way down.** Show understandable
   status, real counts, actionable failures and progress by default. Through
   progressive disclosure expose the relevant authoritative evidence:
   discovery intent and coverage, package pins, source observations, exact
   archival versions, Asset components and digests, provenance, Operations
   Assignments/Demands/Attempts, recovery and custody decisions, publication
   selections and reports. Do not require log or database access to explain
   normal operational failures. Protect secrets, security-sensitive internals
   and unsafe raw diagnostic data; absence of a public diagnostic service
   must be recorded as a gap, not filled with fabricated evidence. Versions
   and provenance are product features, not merely developer diagnostics.

These decisions supersede incompatible PHP frontend assumptions and old
frontend progress plans, not the ratified departmental responsibilities,
selection/editorial requirements, Plugin API, or archival guarantees.
Existing product capabilities which Rust lacks remain gaps or deliberately
deferred work.

## Inspected sources and limits

The source reconciliation inspected the following published commits:

- [PHP frontend baseline `39f2fa8`](https://github.com/Lost-and-Fonds/stashd-core-php/tree/39f2fa8d8c0089e8fe573092d6dd7b2471ad9a66).
  Read [frontend README](https://github.com/Lost-and-Fonds/stashd-core-php/blob/39f2fa8d8c0089e8fe573092d6dd7b2471ad9a66/frontend/README.md),
  [approved UI decisions](https://github.com/Lost-and-Fonds/stashd-core-php/blob/39f2fa8d8c0089e8fe573092d6dd7b2471ad9a66/frontend/planning/DECISIONS.md),
  [router](https://github.com/Lost-and-Fonds/stashd-core-php/blob/39f2fa8d8c0089e8fe573092d6dd7b2471ad9a66/frontend/src/router/index.ts),
  source pages, API clients, adapters, types, components and
  [OpenAPI](https://github.com/Lost-and-Fonds/stashd-core-php/blob/39f2fa8d8c0089e8fe573092d6dd7b2471ad9a66/docs/openapi.yaml).
  Some planning files describe placeholders, fixtures or old navigation;
  actual routes and API calls establish the implemented frontend. Reconcile
  contradictions with current approved decisions, not stale phase labels.
- [Rust Core `3ea4ec4`](https://github.com/Lost-and-Fonds/stashd/commit/3ea4ec44bd6eb11549baca8284cd384d1c798a9b)
  and [acquisition/discovery `d1db4fc`](https://github.com/Lost-and-Fonds/stashd/commit/d1db4fc4b5f2bf12127262021ca459135a315b88),
  now integrated in [main `029b658`](https://github.com/Lost-and-Fonds/stashd/commit/029b6589342d9b85015fc5b57ab19b88f342a26a).
  Rechecked the main application router, Catalogue, Input and Operations
  models, archive projection, Broadcast and migration/runtime documents
  after the merge.
- [Native YouTube `aa92844`](https://github.com/Lost-and-Fonds/youtube/tree/aa928440a54f02a4c0ff2d8f752c51af850ac1c1):
  [source](https://github.com/Lost-and-Fonds/youtube/blob/aa928440a54f02a4c0ff2d8f752c51af850ac1c1/native/src/main.rs)
  and [accepted live and historical discovery evidence](https://github.com/Lost-and-Fonds/youtube/blob/aa928440a54f02a4c0ff2d8f752c51af850ac1c1/native/RECONCILIATION.md#accepted-single-video-trial--28-december-2026-nzdt).
  The isolated deployment catalogued 225 distinct accessible Oculus Imperia
  uploads; one real video was preserved twice as two Item versions, with two
  Assets and three file components in each capture. The repeat transferred
  media again but reused identical physical payloads. The historical
  enumerations admitted no acquisition. Exhaustive accessible listing does
  not prove deleted/private history or playability. One subsequent Atom
  refresh failed and was cancelled without coverage.

This was source inspection and reconciliation of recorded evidence, not a
new test run, a frontend build, a live inspection of the installation, or a
production migration. Inspect the actual workspace, active/dirty worktrees,
current upstream revisions and deployment before implementation. Keep
provider and Core fixture/live evidence attributed to their exact tested
revisions. Preserve the existing PHP installation and its data.

## Reuse the actual frontend

The reference is a Vue 3 / Vite / TypeScript / Vue Router / Nuxt UI v4 /
Tailwind application, **not a Nuxt application**. The design is intentional:
IBM Plex typography, existing palette, navigation, tables, compact Input
rows, structured Broadcast facts, operation progress, responsive layouts,
loading/empty/error states and generic plugin forms. Preserve these rather
than reimplementing them from screenshots. Retain desktop and approximately
390 px phone checks, keyboard navigation and accessible text status.

The source lives in `frontend/src/`, but the reference build is rooted in
the PHP repository: bring across the relevant `package.json`,
`package-lock.json`, `index.html`, Vite and TypeScript configuration,
relevant Playwright configuration/tests and fixture-check script along with
frontend code and planning/decision records. Move/adapt their paths and
build output for the Rust application; do not copy unrelated PHP app,
dependency directories, generated files, secrets or deployment state.
The PHP composer metadata declares MIT but its GitHub repository metadata
does not identify a license file; verify the applicable frontend source
license/attribution and third-party notices explicitly rather than silently
relicensing inherited code. Record the exact imported revision and existing
source history/provenance. Keep the approved UI design document and
reconcile existing planning files to the actual routes and this direction.

The PHP project already has real API adapters and routes; it is not a
mockup. Preserve the semantic component contracts where still useful,
adapt the data layer, extend existing components for new semantics and
remove unsupported actions from active routes until real support exists.

## Domain and implementation reconciliation

| Boundary | PHP frontend assumptions / reuse | Rust truth and required integration |
|---|---|---|
| Shell, styling and navigation | `App.vue`, CSS, router; Stashes, Vault, Status, Configure | Preserve the implemented shell and navigation. Route availability follows real capabilities. A separate top-level Catalogue is not a first-milestone requirement. |
| Stashes | `StashesPage.vue`, `StashDetailPage.vue`, Stash count, size, state, input summary, edit/delete/preflight | [Catalogue](../src/catalogue.rs) has named Stashes, many-to-many Input links, bounded membership and availability reads; no comprehensive app list/detail/filter API. Add typed queries. Separate known count, preserved count, known/unknown bytes and work; do not fake zero/empty where unknown. |
| Membership/editorial selection | PHP `StashItemApiResource` has independent membership/ignore and one Item lifecycle; Stash detail can filter ignored Items | [Migration readiness](migration.md) identifies missing independent editorial inclusion/ignore/manual selection in the Rust derived-membership model. Retain these product requirements; do not introduce destructive or fake actions before supported. |
| Inputs | Stash-scoped provider configuration, generic declarations, source resolution, preflight | [Input models](../src/integration/models.rs) and [external configuration](../src/integration/external.rs) give stable Input identity, exact package/component pins and opaque resolved state. An Input may be shared between Stashes. Compatible explicit revision transitions preserve identity/history; do not expose opaque tokens, trust a browser-resolved identity, or copy PHP configuration semantics into Core. |
| Discovery | Sync operation, latest check, PHP job and observation metadata | [Integration](../src/integration.rs) has Complete and Refresh, acknowledged batches, stable source associations, Run continuations and coverage. UI distinguishes check for new Items from full enumeration; no implied media acquisition. Partial/indeterminate/cancelled/failed coverage stays distinct from exhaustive. |
| Acquisition | Download/retry/refetch job, one lifecycle status | [v0.20 Input profile](acquisition-v020.md) and [custody cutover](acquisition-cutover.md) govern admission, exact source selection, durable acceptance, reconciliation, compatible Resume and scoped Retry Missing. Use those services; a fresh Re-acquire is distinct from Resume/retry. Never label a queued/accepted work request or even custody of one component as a published complete Item. |
| Item detail | `VaultItemPage.vue`, source facts, Assets, plugin metadata, relationships, playback/refetch | Reuse one Item detail route/component for discovered and preserved identities. Provide schema-identified observation metadata and actual preserved facts separately; no assets/version invented when unpublished. Stable IDs and links converge as preservation happens. Existing preserved Item remains preserved if new acquisition fails or source disappears. |
| Vault list and detail | `VaultPage.vue`, global archive inventory, flat Asset records | [Records](../src/records_and_archives/records.rs) implement immutable Item and Asset versions and exact pins; [projection](../src/records_and_archives/projection.rs) stores historical Item/pin/incident rows. Build browse summaries and paginated histories; group components by Asset, show exact pinned Asset versions, not arbitrary current heads. Vault may include standalone/previously attached Items independent of Catalogue presence. |
| Export/playback | Old Item assumes single playable original and `/playback` | Verified exact-version reads already exist; HTTP export needs a bounded, confined authenticated service using actual Item/Asset/file identities. Split original video/audio is one media Asset with two components, not two Items or one assumed muxed file. First expose safe exact-version exports when implemented; defer playback/transcoding. |
| Operations/Status | `StatusPage.vue`, `JobApiResource`, `OperationProgress.vue`, live Mercure subscription | [Operations models](../src/operations/models.rs), [status](../src/operations/status.rs), [resources](operations-resources.md) distinguish Assignments/Demands/Attempts, leases and actual workers, admission, waiting, retry and terminal results. Reuse progress components, adapt list/detail and controls; use bounded polling first and authenticated SSE later. Do not manufacture a second job ledger. |
| Plugin forms and estimates | Generic field normalizers, `PluginField.vue`, `PreflightSummary.vue`, older registry/option types | Expose only supported capabilities/declarations and safe host-approved actions. Current Input profiles do not implement all PHP options. Actual estimate/unknown/partial evidence, never fixture arithmetic or a guessed preflight. Job/admission resource controls are still authoritative. |
| Credentials and authentication | `LoginPage.vue`, auth/session guard, Settings, password/file credential inputs and token management | Rust [HTTP routing](../src/app.rs) has only `/up` at the inspected revision. Implement single-owner authenticated application access, safe session management and browser security using framework facilities. Existing host-managed scoped credential binding is not a browser provisioning service; later support write-only replacement/revocation/status with correct scope. Never return or log credential values, cookies, signed upstream URLs or raw helper internals. |
| Broadcasts | Existing create, detail, destination, connection and action components | [Broadcast implementation](../src/integration/broadcast.rs) has built-in Filesystem selection/build/report with frozen exact pins, and refuses external captures without explicit supported destination mapping. External Broadcast worlds are not hosted. Preserve components for later integration, do not enable unsupported podcast/media-server/configuration flows or treat unbuilt/stale/trigger failure as damaged Vault content. |
| Connections, Collection Export and scheduling | Existing settings and PHP application flows | Separate remaining application capabilities, not prerequisites for browse. Expose real supported actions only; retain approved interaction patterns for later work. |

### Read-side and presentation design

- Distinguish the operational Catalogue (including never-preserved identities
  and observations) from the Vault's verified archival evidence. PostgreSQL
  is operational authority and may hold rebuildable archival projections;
  OCFL and accepted custody remain archival authority. A missing/stale
  projection is not proof of missing/destroyed archive, nor permission to
  change it. Show unknown/unverified/unavailable explicitly.
- Separate observation, selection, preservation and active work, with simple
  primary status for normal use. An ignored but preserved Item can have both
  facts. Discovery history need not imply a prior preserved version. Archive
  publication history is separate from current discovery facts and work.
- Build bounded, paginated model-backed reads for Catalogue, Stash and
  archive overview. Existing `catalogue::members` can verify Item head and
  pinned Assets on each read when given a Vault root. Do not turn every
  browser list page, refresh or count into a full OCFL/hash audit.
  Use an appropriate maintained read projection with explicit freshness and
  verification semantics. Actual exact reads/exports, fixity and archival
  evidence retain their integrity and confinement checks. Never equate
  absence from a projection with verified absence from a Vault.
- Source and archived metadata may differ. Native YouTube exposes
  schema-identified facets (including title/published data in its observed
  entry), not a universal flat PHP item row. Provide a generic display
  summary strategy; a narrowly scoped schema-aware frontend presentation
  adapter is acceptable for the initial known Input profile. Unknown
  schemas/fields fall back to identity and safe metadata display. No
  YouTube-specific parsing or provider logic in Rust Core; do not invent
  universal metadata semantics or change Plugin API to fit the first table.
- Display actual per-Item/Asset version identities and exact pins; do not
  infer completeness, size, fixity or equivalent upstream availability from
  a different dimension. Report logical versus physical sizes distinctly
  if both are presented, and do not sum duplicated history as unique bytes.
- Allow version selection, historical metadata, component identifiers and
  verified evidence to be inspected in the existing Item details layout.
  Missing fields remain absent/unknown, never synthetic. Source availability
  changes or subsequent failure do not revoke previously archived versions.

## Application HTTP contract and service boundaries

Define the versioned application contract in `docs/openapi.yaml` as HTTP
work is implemented, with explicit typed request/response resources and
consistent errors. Generate frontend types where practical with pinned
tooling; verify generation and contract conformance. The legacy PHP
specification is a reference inventory, not the new contract.

Use Laravel Rust routing, application services and appropriate framework
auth/scheduling/event facilities. The CLI and HTTP controllers must share
services, not invoke one another through subprocesses. When a current CLI
handler owns orchestration (e.g. safe cancellation), extract shared
service behavior without bypassing fences, typed authority or invariants.
Use [model-first persistence rules](../AGENTS.md), not raw SQL, a parallel
ORM, frontend-controlled transactions, or a second queue/worker system.
Bound reads and expensive operations; work admission returns actual operation
identity and state and long-running work runs through Operations.

Preserve single-owner access and same-origin browser security, with
protected sessions, redacted errors and appropriate CSRF protection for
session-authenticated mutations. Static asset serving and SPA fallback
must not mask missing API routes or expose Vault paths, configuration,
secrets or untrusted metadata as active content. Deploy privately using
the existing isolated target, with no public exposure or old-app cutover.
Make even read-only APIs authenticated. Event delivery is a later addition
to authoritative read endpoints: begin with bounded polling, then add
authenticated SSE with reconnect/refetch semantics. Reuse the client's
refresh patterns, not PHP's Mercure-specific transport as a backend
dependency. Don't equate process telemetry with durable results.

## Implementation order

These are ordered slices, not a mandate to complete all PHP parity at once.

**0 — Integrate source and agree on concrete first-slice API.** Inspect the
actual current workspace and preserve local work. Import the identified
frontend with build inputs, provenance and design records. Adapt the build
to Rust's deployment (serve compiled assets with Core's application or via
the coordinated private deployment), not a dependency on PHP. Reconcile
stale planning documentation, and record what routes are genuinely
available. Design and begin only the OpenAPI contracts required for the
first slice.

**1 — Browse an actual existing archive.** First useful browser milestone:
authenticated Stashes overview, Stash detail/Input summary and real
paginated Catalogue, shared Item detail, Vault inventory and exact
historical Item/Asset pins and components. Read existing Operations status
where needed; unsupported controls must not issue fake requests. Prefer
existing UI layouts. No live discovery/acquisition/media transfer required.

**2 — Observe and understand work.** Connect the Status page and operation
progress to bounded durable summaries and per-operation detail. Show
provider wait, capacity, retry, blocked/recovery/stop and terminal outcomes
as supported. Preserve independent verification/availability states.
Introduce SSE when appropriate, not as a gate to the first browse slice.

**3 — Operate from browser.** Wire Refresh, Complete discovery, selected
acquisition, exact-version export, and supported pause/resume/cancel/retry/
reconciliation controls through shared services. Add selection/edit/ignore
only when proper domain support exists. Exercise deterministic controlled
fixtures, then existing deployment workflows within their scope; broad live
acquisition remains separate.

**4 — Configuration and automation.** Input resolve/create/attach, safe
plugin package/configuration/credential services, supported options,
selection policy, scheduling, estimates and settings. Keep declaration-led
forms and reject unsupported operations correctly. No frontend access to raw
credential material after submission.

**5 — Broadcasts and remaining capabilities.** Connect the existing
Broadcast and connection designs to the actual hosted capabilities and
verified publication paths. Extend provider support separately as needed.
Playback, external Broadcast/Enrichment/Collection Export and wider
application/migration parity are not first browser prerequisites.

## First browser milestone: acceptance

Prove with a disposable database/Vault and real Core application services,
then on the existing isolated live-trial installation without modifying its
archive. The operator's selected deployment is the first archive target;
do not replace the legacy PHP service, mount its Vault as a second writer,
change production storage, or make the first UI milestone depend on a
second hardware durability campaign.

- Actual imported frontend builds from locked dependencies; TypeScript,
  generated contract correspondence, fixture-leak checks, applicable Rust
  tests/format/lint and model-first architecture checks pass. Reuse/adapt
  the existing [browser smoke test](https://github.com/Lost-and-Fonds/stashd-core-php/blob/39f2fa8d8c0089e8fe573092d6dd7b2471ad9a66/e2e/smoke.spec.ts);
  test authentication, unauthenticated API refusal, page navigation and
  reload/deep link, loading/empty/error/unknown states, desktop and 390 px.
- A signed-in user opens the actual Stashes list and selected channel Stash,
  sees real Input identity and discovery history/coverage at the exposed
  level, and browses/paginates the actual known Item membership. Verify
  counts/identities/metadata against independent CLI/model-backed evidence.
  The recorded baseline is 225 known uploads and one preserved video in
  that channel, not 225 queued jobs. Read actual counts at deployment;
  do not hard-code them, erase other archive Items or reinterpret old Runs.
- Open a discovered/unpreserved Item and preserved Item using the same detail
  surface; stable identities and links, useful known metadata if available,
  no invented Assets or preserved status for the former. Exercise ignored
  state in the interface when supported; otherwise record its domain gap
  explicitly. Keep existing preserved state if an independent operation
  fails or upstream becomes unavailable (controlled regression).
- Vault overview independently lists actual preserved Items (including other
  preserved test content, if present). Inspect both existing versions of
  the live preserved Item, media Asset with video/audio components and
  metadata Asset, exact pins and available provenance from real archive
  records. Compare to verified CLI/archival evidence; browsing must not
  synthesize history, switch to latest unpinned Assets or run a full audit on
  every page. Clearly distinguish a projection from verified exact reads.
- Check read/route authorization, malformed identifiers, unknown/missing/
  stale data, and escaped untrusted provider metadata. No exposure of
  credentials, absolute host paths or signed media URLs. No new writes
  to custody, preservation, selection policy or Operations solely because
  the browser browsed or refreshed. Account/session setup is separate
  application state. Export only if an actual authenticated exact-version
  read service exists; playback is not required.
- Verify existing archive identity, object inventories and preserved payload
  hashes unchanged; no unintended worker/admission/media activity. Existing
  PHP deployment remains intact and independently operational.
- Record source/import revisions, application API contract, commands,
  browser checks, independent counts/version/pin witnesses, deployment
  result and remaining limitations in owning documentation. Retain private
  deployment evidence outside public repositories. Distinguish fixture from
  actual browser/deployment evidence; do not describe former as latter.

The first goal is usable, truthful browser access to the archive that
already exists, not full UI parity, a broad migration, a new archive
acquisition campaign, or a redesign. Follow subsequent slices after this
vertical integration works.
