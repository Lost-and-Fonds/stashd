# Plugin API v0.20 acquisition in Rust Core

This draft implements acquisition-originated expectations, progressive checkpoints,
same-scope Resume, terminal settlement, and recoverable preservation. It is a
subset of the ratified v0.20 host contract. The remaining compatibility gates
are listed below.

## Baseline and contract

- Rust Core starts at [`a85e6d8` (merged PR #11)](https://github.com/Lost-and-Fonds/stashd-core-rust/pull/11).
- The ratified [workspace decision](https://github.com/Lost-and-Fonds/stashd-workspace/blob/16d5c8a43c7ddd21a63160a09100ee7ef1667ee8/docs/architecture/acquisition-custody.md),
  [Rust implementation plan](acquisition-custody-plan.md) and
  [Plugin API specification](https://github.com/Lost-and-Fonds/plugin-api/blob/a27c12e4d2128b56819c8b59531d9484767347f0/protocol/input-acquisition.md)
  govern the implementation. The API's
  [wire examples and decision traces](https://github.com/Lost-and-Fonds/plugin-api/blob/a27c12e4d2128b56819c8b59531d9484767347f0/protocol/input-acquisition-vectors.json)
  are the conformance reference.
- The baseline had an ordered Vault journal and two atomic adoption adapters.
  It had no progressive expectation decisions, confirmation gate, reservation
  host, or compound Asset publication plan. The v0.19 adapter still adopts
  only the validated, successful lifecycle result, as documented in
  [Acquisition cutover](acquisition-cutover.md).

## Runtime and archive

Install the package normally and configure its Input with
`input:create-external … --producer-namespace DOMAIN`. The domain names the
producer's upstream instance, account or key conventions where they affect
identity. A pinned Input cannot be rebound to a different domain. Core binds
the package/component and domain to the canonical Item and separately binds
the exact saved source selection and observation to the capture scope. Asset
identity is derived from the Item, producer namespace, and semantic Asset key.
The component key is scoped to that Asset; neither key is used as a path.

Operations offers work and records Attempts. Vault custody activates the offer,
orders expectations and confirmation, and decides each acceptance after verifying
private prepared bytes. A response can be lost after the durable journal write.
Resume reads the recovered position, requires a producer confirmation against the
saved basis, and returns existing receipts without exposing the bytes or requiring
new writers. Retrying a live handle with the same finished descriptor and
continuation returns the same receipt. A successful terminal result contains
the scope revision and coverage. It never adopts staged artifacts.

Staging uses the Vault's existing preparation-budget lock, charges one 16 MiB
invocation pool, and keeps staged bytes private. An exact component length is a
separate write/checkpoint constraint; a forecast does not authorize extra bytes.
Extending a reservation consumes the remaining pool; retained custody and the
preparation copy have their own charge. Staging is disposable and may leave a
collectable allocation after process death. The pool remains charged while its
Core-held files can be read. The existing process namespace and configured
cgroup independently govern plugin teardown. Typed Operations telemetry
distinguishes staged writer RPC bytes received, successful staged bytes,
verification work, new acceptances, verified component publication and complete
Items. Exact replays and cumulative publication snapshots do not add new receipt
credit. The adaptive controller and OTLP exporter use the existing facilities.

For an interrupted scope with accepted components, `custody:request
'{"op":"publish","scope":"…"}'` can record a preservation snapshot without
settling it. This uses a fixed accepted watermark. The same command can
reconcile an interrupted publication without the plugin or PostgreSQL. Resume
can publish a later Item version with exact Asset pins; the earlier snapshot
remains readable. Intermediate snapshots retain the original custody payloads
for later compound publication. Final publication verifies the Item and exact
replacement bytes before recording release authorization and removing the
duplicate files. Inspection of the OCFL history is database-independent;
`input:reconcile-acquisition` can rebuild the published result for an existing
Assignment after projection failure.

The published Item and Asset records and OCFL storage layout are unchanged.
Core's internal compound candidate uses `stashd-transaction-2` to describe
multiple files for a single Asset. Single-file legacy candidates retain their
`stashd-transaction-1` shape. Recover compound candidates with Rust Core; the
PHP reference can inspect the resulting OCFL Objects but does not implement
the Rust compound transaction procedure.

## Specification coverage

| Ratified requirement | Implementation and evidence | Status |
| --- | --- | --- |
| Exact contract pin; RPC v1; v0.19 isolation | `src/plugins/packages.rs`, `rpc.rs`; public v0.20 peer and existing v0.19 adapter tests | Implemented |
| Canonical Item, namespace, source selection and semantic keys | `src/integration/acquisition.rs`, `custody/progressive.rs`; wrong namespace, source and component claims refused | Implemented for pinned registrations; package upgrades are not automatically remapped |
| Progressive declarations, size revisions, seals, atomic update/replay and continuation | `custody/progressive.rs`, `custody/journal.rs`; conflicting batch leaves no partial changes, old replay leaves later progress intact | Implemented for acquisition callbacks |
| Item-relative Discovery contributions and open Discovery seal gate | Existing `src/integration/acquisition/persistence.rs` requires completed Discovery before admitting acquisition. The v0.20 batch adapter accepts an empty expectations list and rejects nonempty contributions as a whole. | Open: order durable Discovery observations and the contribution-close fence with Vault expectation decisions before admitting overlapping work |
| Reservation, extension, grant-bound writer, finish and checkpoint | `src/plugins/progressive.rs`, `staging.rs`, `custody/storage.rs`; independent peer drives reservation, extend, staged output, receipt and exact replay | Implemented for RPC writers; helper-process staged-writer transfer remains unsupported |
| Immutable verified receipt and replay | Existing preparation and non-replacing acceptance record with canonical descriptor binding; real process and reply-loss tests | Implemented; durability is conditional on qualified storage |
| State pages and Resume confirmation | `src/plugins/progressive.rs`, `custody/journal.rs`; snapshot stamp, opaque cursor, compatible and changed observations | Implemented for the exact pinned scope; explicit Resume across a permanent Operations stop is unavailable |
| New / Re-acquire / Retry Missing | A fresh capture has no inherited credit; retries of interrupted execution keep their scope | Retry Missing scheduling and gap-only follow-up scope are open |
| Terminal settlement and independent publication | Sealed revision, coherent coverage and accepted exact lengths; terminal result carries no artifacts. Compound publication and release checked at restart. | Implemented |
| Recoverable partial publication and archival reconstruction | Watermark snapshot and later exact pins; process fault tests and independent OCFL inspection with SQL unavailable | Implemented for Rust recovery and existing SQL Assignment projection; recreating lost scheduling history still requires backup |
| Adaptive resource envelope, physical teardown and typed progress | Existing Operations supervisor and plugin runner; bounded staging budget; delegated cgroup and OTLP regressions | Implemented for the tested local deployment |

An SDK release is unnecessary for the independent witness. It uses the public
manifest and RPC v1 interface and imports no Rust code. The PHP SDK's v0.19
acquisition API remains in use by legacy plugins. A conforming PHP SDK update
needs the v0.20 generated bindings, an acquisition request carrying position and
intent, typed expectation/state/confirmation and reservation APIs, and an
artifact-free terminal result. Its development host will also need the new
callback and replay model. Those changes and production migrations are outside
this draft.

## Reproduce the proof

Use the existing local qualification harness on disposable supported storage.
The proof binary enables deterministic faults and cannot serve a qualified Vault.

```sh
cargo build --locked --features custody-fault-injection
binary="$PWD/target/debug/stashd-core"
vault_parent=/absolute/path/on/supported/local/storage

python3 -B tests/progressive_custody_acceptance.py "$binary" "$vault_parent"
systemd-run --user --unit "stashd-capacity-v020-$RANDOM" --wait --pipe --collect \
  --property=Delegate=yes --property=DelegateSubgroup=supervisor \
  --working-directory="$PWD" \
  python3 -B tests/progressive_acquisition_acceptance.py "$binary" "$vault_parent" --faults
```

The notebook fixture has primary text, JSON metadata and an optional CSV
index. The real plugin process exits after accepting the primary, then a new
invocation confirms its basis, observes the receipt and obtains just the
missing files. A changed edition is refused with its first receipt retained.
The tests compare physical OCFL inventory, SHA-512, and exact Asset and Item
versions. `--php-reference` also inspects those Objects with the pinned,
independently installed PHP Core reference.

The authority suite kills the writer before checkpoint delivery and at Asset
publication, Item publication and release authorization. The public peer
suite kills the Core worker after activation, after staged-writer finish,
before checkpoint notification and before SQL projection. It pauses
PostgreSQL, verifies that the plugin cgroup drains, and recovers through the same
scope. The existing custody suite additionally
injects syscall failures, expires and revokes grants, and verifies quarantine
of contradictory evidence. Hosted CI runs the Rust and PostgreSQL checks;
the custody and cgroup proof requires the named local storage and privileges.

Local regressions passed for the independent v0.19 SDK package and staged
artifact peer, PHP-authored v1 publication and transaction recovery, native
OTLP failure, provider cooldown and credential rotation, and Operations
fairness and graceful drain. `tests/persistence_architecture.py` reports zero
raw-SQL or import violations and 21 modeled tables. Plugin API's
`bin/verify-contract` passed its 21 acquisition wire examples and 15 decision
traces; the coverage above identifies the cases exercised against
Rust and the remaining contract work.

### Clearance measurements

The release-binary runs used local Btrfs, PostgreSQL 19.0, the actual RPC
runner and adaptive Operations under a six-CPU / 4 GiB delegated service.
The fixture plugin's own cgroup allows one invocation at a time with a
192 MiB memory cap. The timer includes source registration and Discovery and
ends when all verified Item publications have projected. Interactive time
is the measured upper bound at the status poll; the control probe is
`input:admission`. RSS is the separate process high-water mark, not aggregate
deployment memory.

| 24 Items / 60 components | Clearance | Received / reacquired bytes | Max control probe | Interactive upper bound | Clearance to idle | Worker / authority peak RSS |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Uninterrupted | 5.56 s | 1,716 / 0 | 31 ms | 241 ms | 76 ms | 38,292 / 31,700 KiB |
| Plugin exit after first receipt per Item | 8.66 s | 1,716 / 0 | 33 ms | 234 ms | 76 ms | 38,592 / 31,660 KiB |

All 24 interrupted Items confirmed Resume and preserved all 60 components.
The extra 3.10 s includes retry delay, new process launch, and reconciliation;
it does not isolate callback cost. Earlier sweeps exited the supervisor after
18 and 15 verified Items. The second logged an unconfirmed plugin namespace
exit. Core now retains the plugin lock and allows a bounded interval for
the cgroup's population observation after confirming namespace exit. Two
24-Item sweeps completed after that change. The final instrumented sweep saw
no late cgroup observations, so those runs do not prove the cause of the earlier
exits. The separate descendant regression confirmed that a replacement still
cannot admit work while a plugin group remains populated.

| 96 Items / 240 components | Clearance | Received / reacquired bytes | Max control probe | Interactive upper bound | Clearance to idle | Worker / authority peak RSS |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Uninterrupted | 18.23 s | 6,864 / 0 | 28 ms | 159 ms | 113 ms | 39,660 / 33,236 KiB |
| Plugin exit after first receipt per Item | 30.68 s | 6,864 / 0 | 33 ms | 343 ms | 131 ms | 39,472 / 33,284 KiB |

All 96 interrupted Items confirmed Resume. An initial 96-Item trial stalled
when the benchmark stopped draining the supervisor's Assignment reporting
pipe. The timed rerun redirects that stream as the catalogue-burst harness
does; it uses the same Core binary.

Use the public fixture harness with
`--items 24 --modes plain interrupt`, a release proof binary, and
`--property=CPUQuota=600% --property=MemoryMax=4G` on the delegated service.
The payloads are deliberately small; this measures orchestration and custody
overheads rather than large-stream or live-provider throughput.

The unchanged [1,608-Item Filesystem catalogue burst](operations-resources.md#whole-catalogue-clearance)
also finished in dedicated adaptive mode: **159.05 s** total clearance,
**147.94 s** to acquisition completion, four overlapping Attempts, and
32 interactive fixity jobs (median **210.5 ms**, max **263.5 ms**). The worker
was back at target zero at the final poll. The last PR #11 dedicated reference
was **147.14 s** total. This single shared-host follow-up was **11.90 s slower**;
it does not establish the cause or a throughput ranking.

## Qualification and limits

The local runs demonstrate process-death recovery and simulated failures. They
do not demonstrate an abrupt host restart, actual controller/device I/O failure
or a power cut. A normal binary requires the existing deployment qualification
for the actual writable storage stack, including abrupt-restart evidence, before
it can acknowledge plugin custody. See [storage qualification](acquisition-cutover.md#deployment-limits-and-qualification).
Proof-mode Vaults remain separate from qualified Vaults.

One writable Vault host and the journal's existing record, scope, verification
and storage budgets apply. The host currently serves one entry per state page,
allows up to 64 changes per update and 1,024 declared Asset/component entries
in total, and bounds opaque continuation/basis and staged descriptor records.
The pool is a local logical reservation; external filesystem writers can still
consume real space. Intermediate snapshots retain raw accepted bytes until
settlement and final release. They do not make an indefinitely interrupted
scope eligible for eviction. The baseline's manual recovery boundary still
applies if another writer has published contradictory history.
Older Rust binaries do not understand progressive journal events. Quiesce
writers and use a progressive-aware binary for recovery once those events exist.
