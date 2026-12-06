# Plugin API v0.20 acquisition in Rust Core

PR #12 at [`cf5fa5a`](https://github.com/Lost-and-Fonds/stashd-core-rust/pull/12/files)
implements a v0.20 Input host profile. It includes overlapping Discovery,
explicit Resume after an Operations stop, gap-only Retry Missing, and
contained helper transfer into a staged writer. The draft PR description
predates those changes. The matrix distinguishes this Input profile from the
full protocol surface a Rust SDK must implement.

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
- The canonical v0.20 tree is `a27c12e`; there is no v0.20 distribution tag
  at this checkpoint. Core's manifest pin and RPC v1 negotiate entirely
  separate identities.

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

Each progressive reservation has its own Vault-budgeted disk allocation.
Extensions are explicit and can be refused without changing the allowance.
Exact component length is a separate write/checkpoint constraint. The 16 MiB
pool remains for invocation-temporary writers; reservation staging stays charged
while Core holds live writers, descriptors, readers, or in-flight copies.
Preparation and accepted custody are charged in addition to staging. Disposable
allocations left by process death are collectable. Typed Operations telemetry
distinguishes staged writer RPC bytes received, successful staged bytes,
verification work, new acceptances, verified component publication and complete
Items. Exact replays and cumulative publication snapshots do not add new receipt
credit. The adaptive controller and OTLP exporter use the existing facilities.

Committed Discovery observations are imported into the Vault in order for the
bound Item and capture basis. An Item seal or the terminal batch closes the
contribution once the corresponding prefix is imported. `STASHD_PLUGIN_CGROUP`
may provision `<sha256 of plugin ID>.discovery` alongside the acquisition group
to allow both invocations to run concurrently within the deployment envelope.

After reconciling a permanently cancelled Assignment, use
`input:resume-acquisition ASSIGNMENT` to create a successor on the same scope.
`input:retry-missing ASSIGNMENT` uses a distinct scope seeded with the declared
missing components of a published partial result. The producer must affirm
the same basis before settlement. Publication verifies the exact prior Item
and Asset evidence before carrying forward applicable components.

The Core service can set `STASHD_PLUGIN_HELPERS` to a comma-separated list of
approved `/usr/bin` executable names. The helper runs in its own sandbox
namespace inside the invocation's configured cgroup. A transferred writer is
unavailable to the plugin until returned on normal exit with the same resource
ID. The worker drains stdio independently of polls and bounds diagnostic
spooling at 16 MiB per stream, using reservation storage for transferred
stdout. The progressive invocation wall limit is 30 minutes, the helper wall
limit is 15 minutes, and the existing per-process CPU limit is 60 seconds.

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

Evidence below names existing witnesses; a reference vector passing in the API
repository does not establish Rust Core behaviour. Core does not execute the
canonical acquisition or helper vectors as fixtures. The acquisition decision
traces use abstract operations such as `checkpoint-lost`; replaying them
directly at the Vault would not verify public RPC framing or ownership.

| Canonical requirement | Rust Core implementation | Existing evidence | Gap or limit |
| --- | --- | --- | --- |
| Package loading, exact identity, and component execution; RPC v1 framing, re-entrant callbacks, exact WIT encodings and invocation-owned resources | `src/plugins/packages.rs`, `src/plugins/rpc.rs`, `src/json.rs`; `src/plugins/progressive.rs` rejects noncanonical tagged unit cases; separate v0.19 success-only adoption | `tests/plugin_acceptance.py` (published PHP SDK, malformed peer, package pins and teardown); `tests/fixtures/progressive_input.py` (independent v0.20 peer); progressive decoder regression | Verification: partial RPC vector coverage. Frames get recursive duplicate-member checks; JSON decoding has a depth bound. Streaming callback IDs are correlated in sequence without historical deduplication. |
| Canonical Input source, credentialless `can-resolve`, one `resolve`, retained cross-Input provenance | `src/integration/external.rs`, `src/plugins/rpc.rs`, `src/plugins/discovery.rs` | Public probe and resolution fixtures; malformed callback tests | Implementation: externally configured Input is explicitly selected and supplied with a reference; no generic route from a discovered `source` to another Input with provenance. |
| Bounded Discovery batch delivery; atomic Items, progress, terminal coverage and refresh state | `src/plugins/discovery.rs`, `src/integration.rs`, `src/integration/external.rs` | `tests/external_discovery_acceptance.py`; v0.20 overlap fixture loses a batch acknowledgement | Verification: dedicated v0.20 coverage for all terminal and invalid batch shapes is incomplete. |
| Discovery expectation observations, ordered import, overlap and seal gate | `save_expectations` and `DiscoveryImport::sync` in `src/integration/external.rs`; Vault `ImportDiscovery` and `custody/progressive.rs` | `overlap` in `tests/progressive_acquisition_acceptance.py`: late component, early scope-seal refusal, invalid target, completion before Input-wide terminal coverage | Verification: concurrent incompatible claims and basis selection alternatives lack a dedicated witness. See the seal question below. |
| Canonical Item, namespace, source selection and semantic keys | `ExternalSource::progressive_binding` in `src/integration/acquisition.rs`; Vault custody and publication | `tests/progressive_custody_acceptance.py`: wrong namespace/source and component claims refused | Limit: exact pinned registrations; no automatic remapping across incompatible package or source changes. |
| Progressive declarations, size revisions, atomic updates, exact replay and continuation | `src/plugins/progressive.rs`, `src/records_and_archives/custody/{progressive,journal}.rs` | Direct custody fault suite and public notebook: failed update is atomic, exact replay leaves later progress intact | Verification: not every acquisition vector is driven through public RPC. |
| Bounded state snapshots, Resume compatibility and cancellation fencing | `src/plugins/progressive.rs`; Vault grant/confirmation and restart fence; `resume_stopped` in `src/integration/acquisition.rs` | Public notebook and direct custody: same receipts after losing reply, changed/wrong basis, stopped Assignment successor and stale Stop refused after successor activation | Limit: one entry per page is advertised and valid. Verification: remaining refusal/cursor permutations. |
| Independent `new` (including Re-acquire), scoped Retry Missing, no implicit custody credit | `acquire_progressive`, `retry_missing`, Vault retry plan and progressive publication | `follow_up`: only missing slots, changed-basis refusal, Resume after a lost gap checkpoint reply, exact prior pins checked | Limit: known declared gaps in a published partial result; independent Discovery runs can admit fresh work, but no Item-targeted Re-acquire operation against an existing Assignment. See the Retry Missing question below. |
| Explicit reservations and extensions, staging ownership, exact counts, ranged reads and sticky EOF | `src/plugins/{progressive,staging}.rs`; Vault staging allocations; `resolve` and `discover` can use invocation-temporary staging; a failed read terminates data delivery | Public notebook and size sweep; staged range, ownership and EOF cases in `tests/external_acquisition_acceptance.py`; read failure regression in `staging.rs` | Operational bounds: 64 live reservations, 64 staged descriptors, a 16 MiB temporary pool. |
| Durable verified checkpoint, receipt replay, continuation and settlement ordering | Vault grant, preparation, journal and `validate_terminal`; artifact-free terminal parsing in `src/plugins/progressive.rs` | Public and direct custody suite: worker and peer death, package/SQL absence, lost checkpoint reply, cancellation, complete, partial and indeterminate coverage | Verification: alternate evidence shapes lack dedicated public peers. Abrupt host restart remains a deployment qualification obligation. |
| Recoverable partial preservation, exact archive pins and release | `custody/progressive_publication.rs`, `transactions.rs`, `input:reconcile-acquisition` | Watermark snapshots, later exact pins, independent OCFL inventory and publication fault injection | Limit: archive recovery works without SQL; reconstructing lost Operations history still requires backup. Archive format and scheduler details are Core policy. |
| Host-mediated HTTP and credentials, owned request/response streams | `src/plugins/{http,staging}.rs`; existing component binding and HTTPS policy | `tests/plugin_http_acceptance.py`: pinned TLS, revocation/rotation, range headers, typed errors and owned upload | Implementation: one mediated HTTP binding; raw `input-host.open-credential` always denies. Limit: hard 16 MiB buffered upload budget; `maximum_transfer_bytes` can raise the response budget for v0.20. |
| Helper resources, output writer transfer, terminal events, cancellation observation and credentials | `src/plugins/{helper,rpc,staging}.rs` and existing sandbox/cgroup placement | Public size sweep and worker-death fixture: stdout activity, splitting, normal nonzero exit, explicit cancel, sticky end and writer return | Implementation: v0.20 acquisition only; helper credentials always deny. Verification: full timing/failure/cancellation vector coverage is missing. Spool and time bounds are host policy. |
| Broadcast collection, invocation Asset grants/ranges, reporter, publication and operation | No external `broadcast-plugin` dispatcher; native Broadcast is a separate Core path | `tests/broadcast_acceptance.py` exercises native publication | Architectural gap in external host coverage. Native acceptance does not exercise the Plugin API Broadcast world. |
| Enrichment capability discovery/configuration and execution, Asset grants and derived-output adoption | No external `enrichment-plugin` dispatcher | API vectors only | Architectural gap in external host coverage. |
| One-shot Collection Export lifecycle, negotiated frame bounds and host-only artifact limit | No external `collection-export-plugin` dispatcher | API vectors only | Architectural gap in external host coverage. |

### Questions for the canonical contract

- [Discovery and acquisition seals](https://github.com/Lost-and-Fonds/plugin-api/blob/a27c12e4d2128b56819c8b59531d9484767347f0/protocol/input-acquisition.md#progressive-expectations):
  the prose blocks a “premature acquisition-side seal” while a contribution is
  open. It does not explicitly distinguish an Asset constituent seal from an
  Item scope seal. Core currently gates the latter. A forcing example should
  establish whether acquisition may close an Asset before Discovery finishes
  contributing to that Item and basis: Discovery declares an Asset, acquisition
  checkpoints its first component and attempts to seal the Asset, and Discovery
  then contributes a second component under the same basis.
- [Retry Missing compatibility](https://github.com/Lost-and-Fonds/plugin-api/blob/a27c12e4d2128b56819c8b59531d9484767347f0/protocol/input-acquisition.md#start-reconcile-and-resume):
  `confirm-resume` is Resume-only. An initial Retry Missing invocation must
  echo the preloaded basis in `update-expectations` before Core will settle;
  a later Resume can establish compatibility through `confirm-resume`.
  The canonical contract does not specify the initial prerequisite, when
  it should gate mutation, or how the producer reports an incompatible
  observation. This needs a canonical decision and forcing vector before an
  SDK can expose the flow as a portable guarantee. The vector should make the
  compatible and changed-observation paths explicit, including whether
  `reserve` and `checkpoint` are permitted before an affirmative decision.

The independent witness uses the public manifest and RPC v1 interface and
imports no Rust code. The Rust SDK should derive all four worlds from the
canonical WIT, schema, and protocol vectors and use an independent host peer
to exercise worlds beyond Core's Input profile. The Discovery seal and
Retry Missing decisions need canonical wording and forcing vectors before
stabilising those SDK flows. The PHP SDK's v0.19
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
  python3 -B tests/progressive_acquisition_acceptance.py "$binary" "$vault_parent" --faults --extended
```

The notebook fixture has primary text, JSON metadata and an optional CSV
index. The real plugin process exits after accepting the primary, then a new
invocation confirms its basis, observes the receipt and obtains just the
missing files. A changed edition is refused with its first receipt retained.
The tests compare physical OCFL inventory, SHA-512, and exact Asset and Item
versions. `--php-reference` also inspects those Objects with the pinned,
independently installed PHP Core reference.

The checkpoint rerun used disposable PostgreSQL 19.0, Btrfs and a delegated
cgroup. The original head passed the public overlap, Retry Missing, permanent
stop, helper and process-death scenarios. The follow-up adds a witness for
temporary staging in Resolve and Discovery, indeterminate settlement with
unchanged opaque evidence, and stable writer identity on helper return.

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
traces, plus the helper vectors. It validates the API's reference artifacts.

| Vector or decision group | Rust witness |
| --- | --- |
| Acquisition start, state, declarations, seal and immutable revision; exact and stale replay | Public notebook peer and `progressive_custody_acceptance.py` |
| Grant/size refusals and staging without custody; namespace, source and component conflicts | Public peer and custody process suite; separate Vault checks cover stale grants and cancellation ordering |
| Lost ACK, compatible/incompatible Resume, kept receipts, partial and indeterminate settlement, publication recovery | Public peer plus direct custody process suite; alternate diagnostic shapes still lack dedicated public-RPC witnesses |
| Helper stdout/stderr, arbitrary bytes, frame splitting, zero/nonzero exit, cancel and EOF | Public helper event fixture and size sweep |
| Helper ownership, activity, writer return, descendant and worker death | Public helper transfer and lost-start-ack fixture |
| Helper interleaving, slow consumer, timeout, stream failure, child crash, late cancellation and credential mediation | Spooling, teardown and typed terminal paths are in Core; the full timing/error vector set and credential mediation are not covered by this proof |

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
was back at target zero at the final poll. Against the earlier PR #11 result
of **147.14 s**, that single run was **11.90 s** slower. A same-host A/B/B/A
repeat with six CPUs and 4 GiB gave:

| Order | Binary | Clearance | Acquisition completion |
| --- | --- | ---: | ---: |
| A | `a85e6d8` | 156.28 s | 143.05 s |
| B | `b90b36d` | 149.29 s | 139.88 s |
| B | `b90b36d` | 152.72 s | 139.48 s |
| A | `a85e6d8` | 155.57 s | 142.78 s |

Each repeat finished 1,608 acquisitions, 32 fixity jobs, and returned to idle.
The apparent 11.90 s regression did not reproduce. The small repeated sample
does not establish a speedup or isolate a cause.

### Payload-size sweep

The release proof used local Btrfs, PostgreSQL 19.0, a six-CPU service with
a 1 GiB memory limit, and a 192 MiB plugin cgroup. Clearance runs from Input
registration through verified publication and SQL projection. The disk
column reports concurrent staging allocations when the writer finished;
the later preparation copy is charged separately. Worker RSS is the
high-water mark at writer finish; custody RSS is its high-water mark
through publication.

| Path | Payload | Clearance | To writer finish | Staging charge | Worker / custody RSS (KiB) | Reacquired |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| RPC write | 64 KiB | 0.63 s | 0.40 s | 16 MiB + 64 KiB | 45,144 / 31,672 | 0 B |
| RPC write | 32 MiB | 8.86 s | 7.86 s | 16 + 32 MiB | 82,960 / 30,976 | 0 B |
| Helper transfer | 32 MiB | 2.00 s | 0.69 s | 16 + 32 MiB | 37,508 / 31,696 | 0 B |
| Helper transfer | 256 MiB | 8.56 s | 1.60 s | 16 + 256 MiB | 38,068 / 30,720 | 0 B |
| Helper transfer | 2 GiB | 89.25 s | 7.90 s | 16 MiB + 2 GiB | 37,796 / 31,388 | 0 B |
| Helper transfer, plugin exit after checkpoint | 2 GiB | 90.78 s | 8.74 s | 16 MiB + 2 GiB | 38,740 / 31,224 | 0 B |

The 2 GiB runs recorded a 1 GiB aggregate cgroup memory peak and 16.2 MiB
swap peak, including filesystem cache. The test compares streaming-byte
telemetry with the exact accepted length and independently hashes the OCFL
payload. On the interrupted trial the replacement sees the existing receipt
before sealing; none of the accepted bytes were transferred again. Separate
worker-death tests kill the process with a helper still holding the writer
and while a checkpoint reply is outstanding.

To repeat, build the proof binary with `--release` and run the above delegated
service with `CPUQuota=600%`, `MemoryMax=1G` and these harness options:

```text
--extended-only --sweep events:16 stream:65536 stream:33554432 \
  helper:33554432 helper:268435456 helper:2147483648 helper-resume:2147483648
```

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
The disk budget enforces logical reservations among Core workers; external
filesystem writers can still consume real space. Progressive streaming RPCs
are correlated one at a time without retaining a history of their IDs; peers
are still required to use unique IDs. Core retains duplicate-ID checks and
a 16,384-call budget for other calls. Intermediate snapshots retain raw
accepted bytes until settlement and final release. They do not make an
indefinitely interrupted scope eligible for eviction. The baseline's manual recovery boundary still
applies if another writer has published contradictory history.
Older Rust binaries do not understand progressive journal events. Quiesce
writers and use a progressive-aware binary for recovery once those events exist.
