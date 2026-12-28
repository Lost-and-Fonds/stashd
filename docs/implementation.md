# Implementation brief

## Current reading order

This is the entry point for Rust Core implementation work. Follow the owning
repository's [agent instructions](../AGENTS.md), then use the source for the
boundary being changed:

| Question | Current source |
|---|---|
| How should application persistence be expressed? | [Model-first instructions](../AGENTS.md) and [persistence foundations](persistence-foundations.md); early raw-SQL implementation notes are historical. |
| Which external capabilities does this host implement? | [v0.20 Input profile](acquisition-v020.md), including its separate legacy v0.19 path and explicit unsupported worlds. |
| Who can acknowledge or recover acquisition custody? | [Custody authority](acquisition-custody-authority.md), [adapter cutover](acquisition-cutover.md) and the current Input profile. |
| How are work, cancellation and resources controlled? | [Operations resources](operations-resources.md), [custody/Operations integration](custody-operations.md) and the current Input profile. |
| Which outcomes are implemented, evidenced or still open? | [Coverage matrix](coverage.md), [verification journal](verification.md), [Input evidence](acquisition-v020.md#reproduce-the-proof) and [CI gates](acquisition-ci.md). |
| Can a deployment or existing installation use this? | [Storage capabilities](storage.md), [custody qualification](acquisition-cutover.md#deployment-limits-and-qualification) and [migration readiness](migration.md). |
| How should the browser application and HTTP API be integrated? | [Frontend reconciliation and application API direction](frontend-reconciliation.md): ratified decisions and source mapping. [Browser runbook](browser.md): authenticated browsing, live Status, discovery and selected acquisition. |
| What is the plugin's contract rather than this host's coverage? | The exact [Plugin API release](https://github.com/Lost-and-Fonds/plugin-api/releases/tag/v0.20.0), its normative protocol and conformance vectors. |

Product decisions and ratified contracts describe intended behavior. Code
inspection describes implemented behavior; acceptance evidence establishes
only the boundaries it actually exercises. If they disagree, record the
gap and its provenance rather than changing the requirement to fit the code.
Keep unresolved decisions distinct from deliberately deferred capabilities.

The 27 December 2026 documentation reconciliation inspected published Core
[`5e1ca1e7`](https://github.com/Lost-and-Fonds/stashd/commit/5e1ca1e7c6dc128ec09924a7aba0aff229e692c6)
and linked published contract/dependency evidence. It did not inspect local,
uncommitted or unpublished SDK/provider work, run a new application acceptance
suite, or qualify a deployment. Before implementation, inspect the actual
checkouts and active branches; a workspace submodule pin is a selected
baseline, not proof that it contains every later release or local change.

The released `stashd-protocol` crate supplies wire types/codecs and is not a
Rust authoring SDK. Existing provider repositories and the PHP SDK have their
own contract generations. Verify the exact package, SDK and host profile
together; native Filesystem Broadcast evidence does not establish external
Broadcast, Enrichment or Collection Export hosting.

A subsequent [packaged Input fixture](acquisition-v020.md#packaged-input-fixture)
verified a bounded YouTube port with an unpublished Rust SDK and mediated
HTTPS. This was a local interoperability test, not a live provider check,
an SDK release or deployment qualification.

The later [native Input evidence](https://github.com/Lost-and-Fonds/youtube/blob/aa928440a54f02a4c0ff2d8f752c51af850ac1c1/native/RECONCILIATION.md#accepted-single-video-trial--28-december-2026-nzdt)
distinguishes two real captures of one video from two metadata-only channel
enumerations. These use different exact package and SDK revisions. The current
Input needs post-0.1.0 SDK capabilities pinned in its own lockfile; no SDK is
loaded from the workspace. See [runtime and archive](acquisition-v020.md#runtime-and-archive)
for explicit revision transitions and [storage](storage.md) for synchronized
publication and its measured limits.

## Mission

Stashd Core is the primary native Rust and Laravel Rust application. PHP
Stashd is deprecated and retained as the behavioural/interoperability reference
and for existing installations until verified migration. The [imported Vue
browser](browser.md) is now the single actively developed UI; see the
[frontend reconciliation](frontend-reconciliation.md). Preserve the departmental responsibilities,
terms and invariants, and the independently specified acceptance outcomes.
Keep PostgreSQL as operational authority (development and CI use 19.0) and OCFL Vaults as preservation
authority. A lost or corrupt projection cannot authorize archival changes or
invalidate previously preserved evidence. No production dependencies on sibling
workspaces, PHP Core, or private checkouts. The Plugin API, its WIT, manifests,
packages and RPC v1 remain authoritative; unmodified independent SDKs must
interoperate with an isolated host. Preserve current guarantees and keep incomplete
specifications distinguishable from verified behaviour.

The [v0.20.0 Input profile](acquisition-v020.md) describes current runtime
coverage. The dated provenance and early milestones below document the
reference baseline, including its v0.19 contracts.

## Provenance (2026-12-02)

Repository positions and PR states in this section were observations at that
baseline. They are not a current checkout inventory or an instruction to use
the old default branch. Current dependencies are pinned in `Cargo.lock`;
the current Input contract and runtime coverage are recorded in the
[v0.20.0 profile](acquisition-v020.md).

- Core upstream **`dev` `4f8c835a35870aefd29b6b7bdc2b902a95e36865`** (tree
  `bbd0e5113f0112dd72d7220c2b58b795b6b421fd`), checked read-only via
  `git ls-remote`. #99 sets PostgreSQL 18; #98 merges external Input package
  install, probe and resolve; #95 carries measured Filesystem proof. The local
  checkout/workspace pointer `8c6dc0b6ecf74ab4782c7c3196457103a03b1a39` is
  131 commits behind. Upstream default `main` is `a4336d9c8c50c7ad98f14b2d489f9bb49a421b14`
  (older plugin runtime, not the vNext implementation baseline).
- [PHP PR #100](https://github.com/Lost-and-Fonds/stashd-core-php/pull/100) at
  `d3d38baf6c9c5d5832a9fb5fd17929d14c7b1a63` is open; its distinct reference
  for external discovery includes commit/ack boundaries, resume positions and
  exact revision retention. External acquisition is explicitly blocked in that
  PR. Revision migration preserving existing input/Catalogue identities is
  unresolved. [PHP PR #96](https://github.com/Lost-and-Fonds/stashd-core-php/pull/96) is a draft
  stress CLI, not a public product contract. Older Operations branches cover
  historical Messenger/lease experiments.
- [PHP charter #38](https://github.com/Lost-and-Fonds/stashd-core-php/issues/38) and
  [Stashd Architecture Reset](https://github.com/orgs/Lost-and-Fonds/projects/1)
  govern department and repository boundaries and active planning. Workspace
  `docs/architecture/README.md` confirms the Vault/Broadcast boundary.
  `tests/Acceptance/Operations/README.md` also cites the Obsidian Operations
  specification (OPS-C01–10 and OPS-PSC01–12); locate that source for any
  contracts the checked-in evidence does not fully describe.
- Canonical WIT `stashd:plugin@0.19.0`; published API `v0.19.1` at
  `48e8a1f82def769d919283c744b241daa02bda86` supplies generated schema and vectors.
  SDK `v0.4.0` at `dc1807ed302b54683455ba442dad2f7a14f99862` is the independent
  minimal Input fixture source. The API `protocol/` directory, especially
  `rpc-v1.md`, `component-execution.md`, `input-discovery.md`,
  `input-preservation.md`, and `package-artifact.md`, specifies more than the
  merged PHP runner currently implements.
- Laravel Rust `0.1.4` from crates.io, source provenance
  `1bd3cdf1129c093b0c19042d5a5ebd4f16b4a610` (`.cargo_vcs_info.json`).
  Released requirements: Rust ≥1.99. The app uses the minimal form of official
  skeleton `laravel/rust` `v0.1.2` (`d72b9cec3a1ee5917950983e35148fff3f471321`):
  an `app` library, `ApplicationBuilder`, compiled migrations, console and
  `/up`. Frontend scaffolding defaults were unnecessary for the foundation.

## What translates and what does not

| Category | Examples |
|---|---|
| Essential domain guarantees | Coalescence, immutable Demand input, Attempt authority, reconciliation, custody, immutable exact-version pins and transaction bindings, fixity, projection recovery, scoped capabilities and package pins. |
| PHP-specific infrastructure | Separate process worker boot to enable concurrency, Tempest injected-connection forks and Doctrine adapters, PHP DTO mapper coercion, synchronous pipes/process multiplexing. Historical package APIs/workflows are evidence, not Rust interfaces. |
| Generic candidates | Tokio for task/process ownership; PostgreSQL for atomic locking, conditional transitions and durable data; rustix for descriptor-relative local filesystem access; SHA and URI/UUID libraries for exact archival identity. Bubblewrap remains an isolation boundary. |
| Laravel Rust integration | Container and config, native models and structured query builders, `db::transaction`, migration runner, console, health routing, task/context and logging. The [model-first persistence conversion](persistence-foundations.md) supersedes the initial application SQL calls; SQL generation belongs in the dedicated builder or schema definitions. Notifications, APIs, auth, typed event dispatch, scheduling, and tests should use applicable framework facilities as those paths are built. See [decisions](decisions.md) for workflow/queue and filesystem exceptions. |

## Milestones and order

This is the sequence used to establish the Rust implementation, including its
legacy v0.19 Input path. The later custody cutover, progressive v0.20 profile,
model-first conversion and supervised resource control supersede the
mechanisms and next-step wording at those earlier boundaries. Use the
[coverage matrix](coverage.md) for remaining obligations.

1. **Foundation — bounded slice.** Native Laravel boot and independent Postgres
   18, Vault identity/open, root sidecar reader, bounded CLI fixity worker.
   Verify these through real processes, independent database observations and
   historical Vault bytes before adding preservation effects.
2. **Protocol and isolation — probe/resolve slice verified.** Import and validate canonical manifests and
   immutable package revisions. Exercise real Bubblewrap processes, published
   PHP SDK, bounded duplex RPC, teardown and negative controls. Use #100's
   transaction/ack scenarios as the successor when wiring discovery.
3. **Preservation — local writer, transaction and projection slices verified.**
   Single Objects, exact pins, custody sealing, plan/ack replay, completion
   and custody release use the PHP-compatible archival format. Bidirectional
   local fixture reads and replay are verified. First publication now exposes
   only a complete v1, with independently observed process-death and short-write
   evidence. Sealed updates can finish exact detached successors, and
   journal audit contains damaged evidence without writing. Remaining gaps
   include legacy interrupted versions without matching intent and
   storage/repair coverage.
4. **One end-to-end Filesystem slice verified.** Catalogue/Stash linkage,
   bounded per-file acquisition and custody, exact-version Broadcast after
   source deletion and recovery across output publication are exercised.
   A replacement database can reclaim a known Input UUID and its canonical
   source associations, including recoverable custody for that Input.
5. **Broaden and challenge — external Input verified.** Durable external
   discovery uses the published wire contract and same discovery fence as
   Filesystem. Complete and Refresh are admitted independently and serialize
   on the same Input. Typed retryable failures resume durable checkpoints under
   one finite automatic budget. External acquisition now preserves staging-only
    plugins through exact pins and fenced, replayable custody. Bounded
    Discovery cancellation, single-host plugin capacity, and pinned HTTP
    with one mediated credential slot now have independent runtime evidence.
    Fixity coalesces newer acknowledged versions and hands off only uncovered
    work; a real predecessor binary's pending Demand survives upgrade.
    Continue with acquisition reconciliation, remaining departmental and
    public paths, Event Management, workload and resource/failure rules.
    Repeat the existing pinned 100/1,000/10,000-Item
   round trip, including unchanged archives and output inodes, independent
   corruption detection, resource data, and recovery evidence.

The [coverage matrix](coverage.md) distinguishes current Rust evidence from
reference results. A milestone commits only coherent implemented behaviour.

Admitted HTTP Input work shares a durable origin-wide cooldown and can
resume the same Demand without a retry debit. Operations can distinguish
actual local worker processes from database leases with 80,000 durable jobs.
Routine work gets a shared claim turn while higher-priority work is queued.
Subsequent [acquisition cutover](acquisition-cutover.md),
[v0.20.0 Input](acquisition-v020.md) and
[Operations resource](operations-resources.md) reports describe acquisition
reconciliation, custody cancellation, helpers and the single-host supervisor.
They retain the limits of that evidence; automatic scheduling, wider
departmental and public paths, and damaged-evidence coverage are not thereby
complete. The [storage capabilities](storage.md) and
[custody startup](acquisition-cutover.md#deployment-limits-and-qualification)
distinguish required backend checks from optional physical evidence. [Migration readiness](migration.md)
identifies state that needs operational export/import rather than Vault
reconstruction.

## Historical v0.19 acquisition boundary

The [custody implementation plan](acquisition-custody-plan.md) records the
successor design and its first proof independent of plugin RPC. The
account below describes the original v0.19 protocol boundary. The current
legacy adapter retains that protocol's success-only semantics but uses the
[Vault-local custody authority](acquisition-cutover.md#released-external-protocol).

The ratified acquisition design requires a completed component to receive a durable
custody acknowledgement before the plugin returns, then to remain recoverable
after plugin failure without being counted twice at terminal success. Plugin
API `v0.19.1` scopes finished-artifact receipts to their invocation and adopts
only receipts returned by successful lifecycle results. Its Input records
also lack stable Item-relative Asset/component identity and the generic
per-Asset expectations and reservation model. A provider-specific metadata
facet cannot establish those generic guarantees. The v0.19 adapter uses the
legacy bindings and records validated partial outcomes without inferring
stable replacements or Resume.

Plugin API v0.20.0 supplies the progressive checkpoint, identity, expectation
and confirmation contracts. Its size evidence may be exact, estimated or
explicitly unknown; unknown size still requires bounded authorisation.
See the [current profile](acquisition-v020.md#specification-coverage) for
implemented paths and remaining proof gaps.
