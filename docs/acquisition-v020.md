# Plugin API v0.20 acquisition in Rust Core

[PR #12](https://github.com/Lost-and-Fonds/stashd-core-rust/pull/12)
implements a v0.20 Input host profile. It includes overlapping Discovery,
explicit Resume after an Operations stop, gap-only Retry Missing, and
contained helper transfer into a staged writer. The matrix distinguishes
this Input profile from the full protocol surface a Rust SDK must implement.

## Baseline and contract

- Rust Core starts at [`a85e6d8` (merged PR #11)](https://github.com/Lost-and-Fonds/stashd-core-rust/pull/11).
- The ratified [workspace decision](https://github.com/Lost-and-Fonds/stashd-workspace/blob/16d5c8a43c7ddd21a63160a09100ee7ef1667ee8/docs/architecture/acquisition-custody.md),
  [Rust implementation plan](acquisition-custody-plan.md) and
  [original Plugin API specification](https://github.com/Lost-and-Fonds/plugin-api/blob/a27c12e4d2128b56819c8b59531d9484767347f0/protocol/input-acquisition.md)
  define the baseline. The API's baseline
  [wire examples and decision traces](https://github.com/Lost-and-Fonds/plugin-api/blob/a27c12e4d2128b56819c8b59531d9484767347f0/protocol/input-acquisition-vectors.json)
  precede the reconciled pin below.
- The baseline had an ordered Vault journal and two atomic adoption adapters.
  It had no progressive expectation decisions, confirmation gate, reservation
  host, or compound Asset publication plan. The v0.19 adapter still adopts
  only the validated, successful lifecycle result, as documented in
  [Acquisition cutover](acquisition-cutover.md).
- The canonical distribution is [Plugin API v0.20.0](https://github.com/Lost-and-Fonds/plugin-api/releases/tag/v0.20.0)
  at `b33c7d9cc9ec0c7cd609aff2900c3652f379d323`. The released WIT, schemas,
  protocol and vectors are byte-for-byte identical to the original acceptance
  pin `01d44194852cbb28dea1f661a6e206644387b9c8`. The vector runner now pins
  the release commit. Core's manifest pins `stashd:plugin@0.20.0`; the wire
  transport uses RPC v1.

## Runtime and archive

Install the package normally and configure its Input with
`input:create-external … --producer-namespace DOMAIN`. The domain names the
producer's upstream instance, account or key conventions where they affect
identity. A pinned Input cannot be rebound to a different domain. Core binds
the package/component and domain to the canonical Item and separately binds
the exact saved source selection and observation to the capture scope. Asset
identity is derived from the Item, producer namespace, and semantic Asset key.
The component key is scoped to that Asset; neither key is used as a path.

To adopt a reviewed, identity-compatible v0.20 revision **for future Runs**,
repeat the configuration command with the new revision and `--replace-input INPUT_ID`.
This is an explicit operator assertion of source-ID compatibility. Core probes and
resolves the new package, locks the existing Input against admission, requires the
same plugin, component, non-null producer namespace and exact resolved identity,
and rejects a conflicting pin or unfinished non-abandoned discovery. A revision
change clears the opaque refresh baseline but retains the Input and its catalogue.
Existing Demands retain their immutable package selection; keep the old packages.
Omitting the option continues to configure revisions independently.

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
missing components and saved basis of a published partial result. The
producer must affirm the basis with `confirm-resume` before any acquisition
mutation. Publication verifies the exact prior Item and Asset evidence before
carrying forward applicable components.

The Core service can set `STASHD_PLUGIN_HELPERS` to a comma-separated list of
approved `/usr/bin` executable names. Helpers require Bubblewrap 0.10 or later
for `--ro-bind-fd`. The helper runs in its own sandbox
namespace inside the invocation's configured cgroup. A transferred writer is
unavailable to the plugin until returned on normal exit with the same resource
ID. The worker drains stdio independently of polls and bounds diagnostic
spooling at 16 MiB per stream, using reservation storage for transferred
stdout. The progressive invocation wall limit is 30 minutes, the helper wall
limit is 15 minutes, and the existing per-process CPU limit is 60 seconds.

An approved helper remains offline by default. For progressive
acquisition, an operator can additionally opt a named helper into the
[private HTTP broker](storage.md#plugin-http-grants) on the exact installed
revision/component. The helper can then use Core's existing mediated HTTPS
transport without a routable network namespace. This does not grant helper
credentials, a discovery helper or an additional plugin RPC capability.
A separate `helper_credential` policy can bind one optional slot to an exact
trusted filter command and environment name. Only its broker can dispatch
authenticated requests, only to the primary origin. No credentialed writer
helper, bearer combination or additional authenticated origin is supported.
The broker runs inside the helper lifecycle: teardown drops pending requests
and response allocations, including when a helper has stopped reading.
On 28 December 2026 NZDT the [isolated live Input trial](https://github.com/Lost-and-Fonds/youtube/blob/63eb2f0a8933efff55997157c14ebf93253c68aa/native/RECONCILIATION.md#accepted-single-video-trial--28-december-2026-nzdt) exercised Core `179bd9e39ce0103ae08bc1a1734d0ad1ed2f66d0`, SDK `52bbf4e43cbf0c33e7e5fd6d2481d4b482db752a`, Plugin API `b33c7d9cc9ec0c7cd609aff2900c3652f379d323` and YouTube `4a23c561e457265554c8479a588fbd2ca17fa144`, installed revision `b70ccb530b541cc24ae1903d3d051dd571e509f34fa6fb793befe3616d6ea87b`. A normal worker with private host/status counters and then the unmodified worker each acquired one selected source through synchronized custody. Three accepted components per transaction, six byte-checked exports, exact Item and two Asset pins at v1 then v2, unchanged v1 payload paths and released transactions. The repeat downloaded the bytes again. This is not storage qualification. The first publication sample measured 8,519,680 bytes in 1,040 writes over 55 s on synchronous storage. Total acquisition worker times were 662.160 s and 62.722 s, not isolated publication timings.

A separate `sparse_memory_filter` opt-in accommodates a trusted runtime's
large virtual reservations, not additional resident memory. Only the exact
reviewed filter command can use this profile; see [grant limits](storage.md#plugin-http-grants).

A separate [complete discovery key](storage.md#plugin-http-grants) can bind
an optional credential to a pinned HTTPS API origin. It is not a playback
credential. The [installed history test](https://github.com/Lost-and-Fonds/youtube/blob/2241bfcb548f5f24c83f35ea3e2875a408dd7d9d/native/tests/history.py)
exercises this with synthetic credentials, the anonymous alternative and
continuation recovery. The live 225-Item catalogue used anonymous enumeration;
it did not exercise a real API key or admit acquisition. See the
[publication profile](storage.md#synchronous-ocfl-publication-profile-28-december-2026-nzdt)
for the later removal of the erased-reader copy bottleneck.

### Staging invariants

- **Enforced by Rust:** Each staging registry accepts a single generated
  handle kind and stores that kind's payload. Transferring a writer moves its
  state and original handle out of the registry as a non-cloneable value. Only
  the helper's `Exited` terminal variant can carry that value. A finished reserved
  artifact carries its reservation identity and allocation together. Legacy
  adoption can only use artifacts carrying a v0.19 custody descriptor.
- **Checked at runtime:** A wire handle supplies a kind and ID, so Core must
  still check the kind, invocation-local membership, and whether a writer or
  reservation is live. Finishing a writer or failing a write leaves a closed
  handle; transferring removes the handle until return. Checkpoints
  still require the exact finished receipt, the owning reservation, and a
  valid grant. New staging handles and finished descriptors have separate
  limits of 64; a helper can return a previously issued writer after the
  handle registry fills, at most one per helper (eight helpers maximum).
  Writes still check the temporary pool or reservation byte allowance.
- **Lifetime:** Writers, finished artifacts, and readers retain their storage
  allocation. Blocking reads and writes and the custody preparation copy
  retain the charge until the I/O completes, even if the RPC wait is cancelled.

### Recovery and publication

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

Evidence below distinguishes the API reference verifier, the Core public
vector runner and the custody-only process suite. The runner drives the
independent peer and uses the custody boundary to inspect effects and fence
grants after the public process is cut.

| Canonical requirement | Rust Core implementation | Existing evidence | Gap or limit |
| --- | --- | --- | --- |
| Package loading, exact identity, and component execution; RPC v1 framing, re-entrant callbacks, exact WIT encodings and invocation-owned resources | `src/plugins/packages.rs`, `src/plugins/rpc.rs`, `src/json.rs`; `src/plugins/progressive.rs` rejects noncanonical tagged unit cases; separate v0.19 success-only adoption | `tests/plugin_acceptance.py` (published PHP SDK, malformed peer, package pins and teardown); `tests/fixtures/progressive_input.py` (independent v0.20 peer); progressive decoder regression | Verification: partial RPC vector coverage. Frames get recursive duplicate-member checks; JSON decoding has a depth bound. Streaming callback IDs are correlated in sequence without historical deduplication. |
| Canonical Input source, credentialless `can-resolve`, one `resolve`, retained cross-Input provenance | `src/integration/external.rs`, `src/plugins/rpc.rs`, `src/plugins/discovery.rs` | Public probe and resolution fixtures; malformed callback tests | Implementation: externally configured Input is explicitly selected and supplied with a reference; no generic route from a discovered `source` to another Input with provenance. |
| Bounded Discovery batch delivery; atomic Items, progress, terminal coverage and refresh state | `src/plugins/discovery.rs`, `src/integration.rs`, `src/integration/external.rs` | `tests/external_discovery_acceptance.py`; v0.20 overlap fixture loses a batch acknowledgement | Verification: dedicated v0.20 coverage for all terminal and invalid batch shapes is incomplete. |
| Discovery expectation observations, ordered import, overlap and seal gate | `save_expectations` and `DiscoveryImport::sync` in `src/integration/external.rs`; Vault gates new Asset and scope seals while the contribution is open | `overlap` in `tests/progressive_acquisition_acceptance.py`: first checkpoint, standalone Asset-seal refusal, late component import and checkpoint, invalid target, and exact publication before Input-wide terminal coverage | Verification: concurrent incompatible claims and basis selection alternatives lack a dedicated witness. |
| Canonical Item, namespace, source selection and semantic keys | `ExternalSource::progressive_binding` in `src/integration/acquisition.rs`; Vault custody and publication | Pinned namespace trace: foreign grant denied by Vault, malformed semantic key rejected by RPC; direct custody suite also refuses wrong producer and source bindings | Limit: exact pinned registrations; no automatic remapping across incompatible package or source changes. |
| Progressive declarations, size revisions, atomic updates, exact replay and continuation | `src/plugins/progressive.rs`, `src/records_and_archives/custody/{progressive,journal}.rs` | Direct custody fault suite and public notebook: failed update is atomic, exact replay leaves later progress intact | Verification: not every acquisition vector is driven through public RPC. |
| Bounded state snapshots, Resume compatibility and cancellation fencing | `src/plugins/progressive.rs`; Vault grant/confirmation and restart fence; `resume_stopped` in `src/integration/acquisition.rs` | Public notebook and direct custody: same receipts after losing reply, changed/wrong basis, stopped Assignment successor and stale Stop refused after successor activation | Limit: one entry per page is advertised and valid. Verification: remaining refusal/cursor permutations. |
| Independent `new` (including Re-acquire), scoped Retry Missing, no implicit custody credit | `acquire_progressive`, `retry_missing`, Vault retry plan, shared `confirm-resume` gate and progressive publication | `follow_up` and canonical Retry Missing traces: refused unconfirmed mutations, exact positive/negative replay, mismatch conflict, renewed affirmation after death or lost replies and exact prior pins on publication | Limit: known declared gaps in a published partial result; no Item-targeted Re-acquire operation against an existing Assignment. |
| Explicit reservations and extensions, staging ownership, exact counts, ranged reads and sticky EOF | `src/plugins/{progressive,staging}.rs`; Vault staging allocations; `resolve` and `discover` can use invocation-temporary staging; a failed read terminates data delivery | Public notebook and size sweep; staged range, ownership and EOF cases in `tests/external_acquisition_acceptance.py`; read failure regression in `staging.rs` | Operational bounds: 64 live reservations, 64 staged descriptors, a 16 MiB temporary pool. |
| Durable verified checkpoint, receipt replay, continuation and settlement ordering | Vault grant, preparation, journal and `validate_terminal`; artifact-free terminal parsing in `src/plugins/progressive.rs` | Public and direct custody suite: worker and peer death, package/SQL absence, lost checkpoint reply, cancellation, complete, partial and indeterminate coverage | Verification: alternate evidence shapes lack dedicated public peers. Host restart survival relies on supported, intact storage honouring syncs; operator-specific experiments are optional. |
| Recoverable partial preservation, exact archive pins and release | `custody/progressive_publication.rs`, `transactions.rs`, `input:reconcile-acquisition` | Watermark snapshots, later exact pins, independent OCFL inventory and publication fault injection | Limit: archive recovery works without SQL; reconstructing lost Operations history still requires backup. Archive format and scheduler details are Core policy. |
| Host-mediated HTTP and credentials, owned request/response streams | `src/plugins/{http,staging}.rs`; existing component binding and HTTPS policy | `tests/plugin_http_acceptance.py`: pinned TLS, revocation/rotation, range headers, typed errors and owned upload | Implementation: one primary binding, with optional [anonymous download origins](storage.md#plugin-http-grants) for progressive Acquisition; raw `input-host.open-credential` always denies. Limit: hard 16 MiB buffered upload budget; `maximum_transfer_bytes` can raise the response budget for v0.20. |
| Helper resources, output writer transfer, terminal events, cancellation observation and credentials | `src/plugins/{helper,rpc,staging}.rs`, private `src/helper_supervisor.rs` and existing sandbox/cgroup placement | Pinned helper event, ownership and lifecycle cases; separate worker-death, launch-failure and signal-vs-exit tests | Implementation: v0.20 acquisition only; one optional helper binding with policy, command and session rechecks (`src/plugins/http.rs` tests). Spool and time bounds are host policy. |
| Broadcast collection, invocation Asset grants/ranges, reporter, publication and operation | No external `broadcast-plugin` dispatcher; native Broadcast is a separate Core path | `tests/broadcast_acceptance.py` exercises native publication | Architectural gap in external host coverage. Native acceptance does not exercise the Plugin API Broadcast world. |
| Enrichment capability discovery/configuration and execution, Asset grants and derived-output adoption | No external `enrichment-plugin` dispatcher | API vectors only | Architectural gap in external host coverage. |
| One-shot Collection Export lifecycle, negotiated frame bounds and host-only artifact limit | No external `collection-export-plugin` dispatcher | API vectors only | Architectural gap in external host coverage. |

### Discovery Asset sealing

[Progressive expectations](https://github.com/Lost-and-Fonds/plugin-api/blob/v0.20.0/protocol/input-acquisition.md#progressive-expectations)
blocks premature acquisition-side sealing and makes a sealed constituent set
immutable. The standalone `seal-asset` is therefore subject to the same gate:
Discovery may still declare a second component for that Asset and basis.
Acquisition can declare and checkpoint while Discovery is open; it cannot
newly close an Asset or the scope. Discovery applies its own seals against
the combined expectations. Identical observations and exact replays still
work.

The public `overlap` witness saw the first receipt but failed to complete
on `71ef6f0` with the standalone seal assertion enabled. With the fix,
the peer received `conflict` and read the same position, accepted the late
component, and completed before Discovery's terminal batch. Independent
OCFL inspection verified both component payloads and exact pins.

The Vault applies the new Asset gate only to live decisions. A
two-binary check wrote a checkpoint and an early Asset seal with `71ef6f0`,
then restarted the corrected authority against that Vault and read the same
receipt, revision and Asset coverage. Recovery does not reopen those sealed
constituent sets. The accompanying Plugin API prose
change makes these semantics explicit. Separate authority-process checks
accepted an identical Discovery seal and exact replay while the contribution
was open, refused a new scope seal until terminal import, and verified that
a refused Asset seal in a mixed update does not commit a declaration,
revision or continuation.

### Retry Missing compatibility

The canonical reconciliation extends `confirm-resume` to initial
`retry-missing`, with the existing payload and result variants. The producer
can inspect `acquisition-state` and use separately authorised temporary I/O.
A matching basis echo is not consent. Until the producer affirms, the Vault
refuses reserve, declarations, sealing, continuation changes, and settlement
with `resume-required`; there is no valid reservation handle to checkpoint.
`changed` and `unverifiable` record a diagnostic and fence mutations in that
invocation with `source-incompatible`. A mismatched basis or conflicting
second decision returns `conflict`; exact retries preserve the original
decision without a second journal event.

The worker was killed before confirmation, after durable affirmation but
before its reply, and after accepting a gap checkpoint but before its reply.
Every replacement used `resume` with the saved basis and had to affirm
again; the last retained its original gap receipt. Changed, unverifiable and
unconfirmed cases left the gap scope unmutated and the prior Item at `v1`.
The test also issued a checkpoint request at the first barrier and observed
`resume-required` before staged-data lookup. The compatible case published
the exact verified prior and gap bytes. A two-binary upgrade test recovered
an old pre-echo Retry Missing receipt, required fresh confirmation and
published Item `v2`. Old journal replay recognises basis-echo records to
preserve already committed publication evidence; a live callback cannot
use that path.

The independent witness uses the public manifest and RPC v1 interface and
imports no Rust code. The Rust SDK should derive all four worlds from the
canonical WIT, schema, and protocol vectors and use an independent host peer
to exercise worlds beyond Core's Input profile. The PHP SDK's v0.19
acquisition API remains in use by legacy plugins. A conforming PHP SDK update
needs the v0.20 generated bindings, an acquisition request carrying position and
intent, typed expectation/state/confirmation and reservation APIs, and an
artifact-free terminal result. Its development host will also need the new
callback and replay model. Those changes and production migrations are outside
this PR.

## Packaged Input fixture

On 27 December 2026 the provider-owned `native/tests/channel.py` in
`Lost-and-Fonds/youtube` at `5b79036` exercised Core `0f44675` with the
unpublished Rust SDK `1832051`. This was a separate local run, not a Core
CI gate or a dependency of Core. See the provider's `native/README.md` for
exact build pins and reproduction instructions.

Core installed the external package and ran Discovery and Acquisition with
Operations, PostgreSQL and a proof Vault. Only upstream HTTPS responses were
synthetic. The helper selected a format offline. Core fetched the bytes using
an [explicit second origin grant](storage.md#plugin-http-grants); removing
that grant prevented the download and publication.

The two-Item run checked exported bytes, metadata, provenance and exact pins
across repeat and corrected captures. Recovery after worker death retained
the acknowledged media receipt without a second download. Cancellation drained
the plugin and helper cgroup. This tests process death, not storage failure,
live service compatibility, full-channel coverage or SDK conformance. The
[deployment limits](#qualification-and-limits) still apply.

## Reproduce the proof

Use the existing local qualification harness on disposable supported storage.
The proof binary enables deterministic faults and cannot serve normal custody.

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

Pass `--previous-core /path/to/71ef6f0/stashd-core` to the custody suite to
repeat the two-binary recovery witness. Both binaries must enable
`custody-fault-injection`.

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
Use `--extended-only --extended` on the same delegated command to run the
Discovery seal and Retry Missing witnesses without the notebook clearance
scenarios.

The authority suite kills the writer before checkpoint delivery and at Asset
publication, Item publication and release authorization. The public peer
suite kills the Core worker after activation, after staged-writer finish,
before checkpoint notification and before SQL projection. It pauses
PostgreSQL, verifies that the plugin cgroup drains, and recovers through the same
scope. The existing custody suite additionally
injects syscall failures, expires and revokes grants, and verifies quarantine
of contradictory evidence. Hosted CI also runs selected custody and cgroup proof suites; see
[Acquisition CI](acquisition-ci.md) for the gates and their limits.

Local regressions passed for the independent v0.19 SDK package and staged
artifact peer, PHP-authored v1 publication and transaction recovery, native
OTLP failure, provider cooldown and credential rotation, and Operations
fairness and graceful drain. `tests/persistence_architecture.py` reports zero
raw-SQL or import violations and 21 modeled tables. Plugin API's
`bin/verify-contract` passed its 21 acquisition wire examples and 20 decision
traces, plus the helper vectors. It validates the API's reference artifacts.

| Vector or decision group | Rust witness |
| --- | --- |
| Acquisition start, state, declarations, seal and immutable revision; exact and stale replay | Pinned `trace` vectors and public notebook peer |
| Grant/size refusals and staging without custody; namespace, source and component conflicts | Pinned capacity and staging vectors; the namespace trace uses the Vault authority for the foreign lookup and public RPC for all other steps |
| Lost ACK, compatible/incompatible Resume, kept receipts, partial and indeterminate settlement, publication recovery | Pinned `trace` vectors through real RPC, fault pauses and Vault/OCFL audit |
| Helper stdout/stderr, arbitrary bytes, frame splitting, zero/nonzero exit, cancel and EOF | Pinned helper event cases, including the 4 KiB frame limit |
| Helper ownership, activity, writer return, descendant and worker death | Pinned helper ownership, start failure, lifecycle and 1 GiB writer-return cases; separate public lost-start-ACK recovery |
| Helper interleaving, slow consumer, timeout, stream failure, child crash, late cancellation and credential mediation | Public helper event vectors include terminal failure, cancellation, and timeout; exact one-hour case uses a proof-only deadline; explicit filter session tested separately from anonymous vectors; other helper credentials denied |

### Running the canonical vectors against Core

Run the public acceptance harness with a checkout containing the API pin:

```sh
systemd-run --user --unit "stashd-capacity-vectors-$RANDOM" --wait --pipe --collect \
  --property=Delegate=yes --property=DelegateSubgroup=supervisor --working-directory="$PWD" \
  python3 -B tests/progressive_acquisition_acceptance.py "$binary" "$vault_parent" \
    --plugin-api /path/to/plugin-api
```

`--vector 'trace:*'`, `--vector 'wire:*'`, `--vector 'helper:*'` and
`--vector 'legacy:*'` select groups; patterns are repeatable. The driver
reads the original JSON from the pinned Git tree and installs it with the
peer. The package runs through normal registration, Discovery and Operations
with a disposable PostgreSQL database, Vault and delegated cgroup.
Use a release proof binary for the staged stdout vector's full 1 GiB
payload; the debug binary exceeded the witness's 180-second worker deadline.

| Input from Plugin API | How the harness executes and checks it |
| --- | --- |
| Acquisition `wire` and `legacy` | Send canonical callback `params` through the real framed RPC channel, or return the canonical lifecycle `result` to Core. Set up each case's declared preconditions through real prior calls. Bind symbolic resource IDs, descriptors, cursors and revisions to values actually issued by Core; verify their types and reuse the exact values for subsequent calls. For host-selected limits, check the advertised limit and the vector's transition (e.g. old allowance + increment), rather than requiring a sample initial allowance. Keep literal bytes and JSON types intact: the numeric `additional-bytes` case must exercise rejection of a JSON number without coercion. Run legacy and modern outcomes under separately pinned public manifests. |
| Acquisition `traces` | Interpret each abstract operation as a short script: `declare` uses `update-expectations`, `finish` uses reservation writer RPCs, `checkpoint` transmits the actual finished descriptor, `lookup` pages `acquisition-state`, and `settle` returns the lifecycle outcome. The driver coordinates `activate`, cancellation and lost replies through the established Operations controls and fault pauses. `checkpoint-lost` cuts the process after the durable decision and before the reply, then replacement reconciles through public RPC. Check both peer outcomes and the independently inspected journal, prepared bytes and exact OCFL pins. A stale peer may lose its channel where allowed; also prove no forbidden receipt or continuation was written. |
| Helper event, ownership and lifecycle groups | Drive real, allowlisted child processes with controlled output and barriers for ordering. Check raw event frames against the negotiated bound, then compare per-channel bytes and required observed order, allowing segmentation, coalesced cumulative activity and `pending` where the contract allows them. Test transferred handles for denial while owned by the helper, same handle on normal exit, disposal on abnormal exit or drop, sticky EOF and cgroup drain. For staged stdout, finish and checkpoint the returned writer through RPC and verify bytes and digest in Vault custody. Bound or scale stress cases only when reporting the actual workload separately from a canonical-size pass. |

The runner reports each selected supported or unsupported case and fails on
unmatched selectors, a failing assertion, or a selection with no executable
cases. On PostgreSQL 19.0/Btrfs, **59 groups passed with zero failures or
unsupported cases** across the short suite and the separate one-hour run:
20 acquisition traces, 12 wire groups covering 21 examples, four legacy
cases, and 23 helper executions. The namespace trace pauses Core after a
durable checkpoint and uses a real grant for the same Item and source under
a different producer namespace. Vault
refuses state and component access to the original scope under that grant.
The original receipt is unchanged, and reading the foreign scope returns no
entry. RPC binds the scope at launch and exposes no foreign lookup parameter.
The peer resumes through public RPC, receives the checkpoint receipt, and
sends the malformed semantic key. Core aborts that channel and the driver
independently verifies the retained receipt and bytes. The separate authority
suite also verifies that the same scope rejects foreign producer and source
bindings.

The four legacy isolation cases passed: both the v0.19 staged-artifact
response and the v0.20 artifact-free response published verified bytes and
exact pins under their respective manifests; each response was refused under
the other contract with no publication.

All **21 wire examples** passed in 12 executions, including the exact
Discovery batch, symbolic writer/checkpoint round trip, rejected numeric
`extend`, replacement receipt, and terminal-result encodings. Four helper
ownership and launch probes used separate real channels to attempt use of
an active helper's transferred writer and both kinds of resources consumed
by a refused start. A cgroup process limit forced a real sandbox launch
failure. The probes rejected the consumed handles, drained their cgroups,
and left no custody or published Object.

The 1 GiB staged stdout case passed with a one-second delay before polling.
The separate `helper:slow_consumer` case passed with the canonical 1 GiB
and **3,600 seconds** before the first poll. The first poll reported the
full staged byte count; stderr and normal exit followed before sticky EOF.
The peer received the same writer back and checkpointed it. The driver
independently hashed the OCFL bytes and verified their exact pins. The
delegated service ran for 1 h 1 min 5.478 s. The runner extends only the
proof build's acquisition deadline by setting
`STASHD_TEST_PROGRESSIVE_TIMEOUT_SECS` for this case. Normal Core keeps its
30-minute progressive invocation and 15-minute helper limits; the helper
finishes before the consumer polls.
Plugin API component execution leaves wall deadlines to host policy.

**Helper exit status:** At `8bf1c89` the real `child-crash-retains-output`
vector received the correct stdout but observed `exited(137)`. Bubblewrap
0.13.1 returns that launcher status for both `SIGKILL` and normal `exit(137)`.
Core now starts a private wait supervisor inside the existing sandbox.
It reports successful exec and the actual exit kind over an inherited
close-on-exec descriptor; the helper cannot write to that channel.
The host uses the namespace pidfd for teardown and publishes the terminal
only after draining accepted output. The pinned crash case now reports
`failed`; an attached writer is discarded on signal death and returned
on normal `exit(137)`.

The two acquisition protocol decisions now have canonical wording and
real-process witnesses. The corresponding Plugin API change is
[PR #71](https://github.com/Lost-and-Fonds/plugin-api/pull/71), merged before
Core PR #12 and included in the v0.20.0 distribution. An independent SDK
still needs independent peers for the worlds Core does not host.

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
or a power cut. Normal custody requires a supported storage profile, a successful
backend probe, recovered authority and durable payload and decision barriers,
not an operator restart experiment. See [storage support](acquisition-cutover.md#deployment-limits-and-qualification).
Proof-mode Vaults remain separate from normal Vaults.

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
Use a reconciled binary for recovery after a Retry Missing confirmation
has been written. Older progressive-aware binaries interpret
`confirm-resume` as Resume-only and cannot replay a decision made for an
initial Retry Missing invocation. Earlier binaries also cannot replay
progressive events. The upgrade proof covers forward recovery.
