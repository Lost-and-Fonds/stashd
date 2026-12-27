# Architectural decisions

This record includes the original implementation decisions and later
supersession notes. Historical mechanisms are retained to explain the
evidence they produced. For current persistence use
[the model-first conversion](persistence-foundations.md); for acquisition
authority use [the cutover](acquisition-cutover.md) and
[v0.20.0 Input profile](acquisition-v020.md).

## 001: PostgreSQL owns durable admission and Attempt publication

**Accepted scheduling boundary; persistence mechanism updated.** Use Laravel
Rust's connection, models, structured query builders, `db::transaction` and
migration ledger. The dedicated PostgreSQL builder extensions express partial
conflict targets, locking, lateral sources and atomic conditional transitions
without putting SQL strings in application code. There is no separate SQLx
pool or custom migration machinery.

The first slice used parameterized `db::query!` because the released portable
builders could not express those statements. Operation Zero replaced those
application calls while retaining their transactional semantics. That initial
implementation is historical, not an exception to [AGENTS.md](../AGENTS.md).
See [the persistence audit](persistence-foundations.md) for the framework
extension choices and their limits.

Read the released framework sources, not just the feature list:

- `laravel-rust-workflow` 0.1.4 `workflow/start.rs`: `PendingStart::send` builds a
  run, then `start_after_commit` registers a callback when inside a database
  transaction. Both `store.create` and `advance::schedule` occur after the
  caller's commit. Rejection/crash before `create` leaves no run for
  `workflow:sweep`; sweep of saved runnable rows cannot recover that gap.
  Dispatch and journal records also do not share an atomic commit with
  arbitrary downstream effects. `workflow/advance.rs` renews and scopes replay;
  `workflow/store/database.rs` uses a token on framework state, not authority
  for Stashd's writes. Its `record` check and step update are distinct calls;
  the `holding` predicate does not test `leased_until`. These are source
  observations, not tested upstream bug claims.
- `laravel-rust-queue` 0.1.4 `queue/dispatch.rs` uses `after_commit` even on the
  database driver. `queue/database.rs` reserves by ordered queue and guards
  acknowledgements by reservation attempt. That does not provide in-transaction
  admission, promotion of a retained invitation, or a fence on departmental
  writes. `Driver::push` directly on the internal database driver is not
  the supported application dispatch path.

The Assignment and its unfinished Demands **are** the durable runnable state.
There is no independent outbox relay or broker in this slice, which removes
message forwarding and acknowledgements as separate failure points. Assignment
uniqueness and priority change lock the same row as claim and publication. A
Demand has immutable input and its own Attempt history. Workers take the
oldest unfinished Demand in an Assignment. Interactive normally wins between
eligible unlocked Assignments. Every eighth claim attempt across workers
gives first refusal to the oldest eligible routine Assignment, then falls back
if none can be locked. The PostgreSQL sequence coordinates preference only;
it has no role in durable identity or authority. No transaction is held
across file hashing.
Time is PostgreSQL's `clock_timestamp()`. The final fenced SQL mutation is
the authority decision; the Assignment row remains locked through COMMIT.
Expiry cannot create a successor during a live publication transaction.

Fixity admission uses the acknowledged OCFL head as an ordered observation.
One newer observation can be retained on the same Assignment; subsequent
observations replace it only if they are newer still. The current Demand stays
immutable. The worker inspects actual bytes and reports the verified head.
If that covers the retained watermark, no further Demand is needed. Otherwise
the finish transaction creates the one follow-up alongside accepting the current
result. Cancelling the Assignment clears its unclaimed intent. Missing or
damaged metadata still allows a diagnosis request; it carries no watermark.

A Tokio task owns ephemeral work; no task handle, channel or semaphore is
durable authority. The serial default bounds one process's load. Optional
fixed or adaptive supervision adds a shared host lock, resource reservations,
physical teardown checks and bounded admission across participating local
entry points; see [Operations resources](operations-resources.md). Provider
cooldowns and custody control now have their own implemented boundaries.
Wider departmental reconciliation and deployment-scale proof remain incomplete.
Cross-Object publication and acquisition custody use separate Vault authority
and recovery evidence; an SQL fence grants neither.

`operations:work --watch` without supervision flags waits for eligible work
and executes one claimed Attempt at a time. `--adaptive` or `--concurrency N`
uses the supervisor under the documented host lock and resource policy.
SIGINT and SIGTERM stop further claims and drain active Attempts; neither
signal is user cancellation. Worker plugin invocations drain with their
Attempts; a directly invoked probe/resolve still has its own signal-driven
cleanup. Process death continues to use lease takeover for SQL work, with
separate custody and physical-process reconciliation where required.

Each Core worker records its Linux boot/PID namespace identity, PID and
start time, and links its new Attempts to that record. Status treats leases
and these process observations separately. A dead process with an unexpired
lease still has leased work; a process in a different namespace is unknown
to the local observer. Status is read-only and never grants or revokes a lease
from process evidence. A graceful exit records its stop; a dead unclosed
registration remains visible pending later administrative reconciliation.

A pause request is an Assignment control value in the claim database. Work
with no unclosed Attempt pauses immediately. Active Filesystem Discovery
can acknowledge pause at an accepted nonterminal batch; other active
handlers report that they cannot safely pause. The worker drops the scanner
before closing its Attempt as paused. Resume reuses the exact same Demand
and accepted continuation without a retry debit. An expired lease alone
cannot establish achieved pause: after worker loss a pending request stays
visible until explicitly resumed. This is not a cancellation or capacity
mechanism.

For Discovery and fixity, cancellation shares the Assignment lock with claim
and SQL publication. Queued Work closes immediately. Active Work first
records the request, forbids new claims/checkpoints, and closes only once its
handler is physically finished. Discovery abandons a Run only before accepted
terminal coverage. Its earlier observations and checkpoint remain evidence;
a later explicit Discovery starts a new Run. A live Attempt may confirm its
own cleanup after lease expiry; an already superseded Attempt cannot. If the
supervisor dies after the request, state stays `cancelling` until independent
process reconciliation is available. Custody-bearing acquisition uses the
[separate ordered-stop path](acquisition-cutover.md): SQL records the request,
the Vault authority orders the stop against acceptance and settlement, and
reconciliation preserves already accepted effects. An effective custody stop
and confirmed process teardown are separate facts. The v0.20 profile adds
[explicit Resume after Stop](acquisition-v020.md#runtime-and-archive).

External Discovery classifies validated `plugin-error-detail.retryable`
as a retryable invocation failure. The initial policy waits 2, 4 and 8 seconds
with up to 25% positive jitter, then reaches Needs Attention on the fourth
failure. Delay, consumed allowance and failure record commit under the same
Attempt fence. A manual retry renews the allowance on the same Demand and
promotes its Assignment, preserving prior Attempts and acknowledged position.
Process interruption is separate from a classified failure. Only canonical
failure tags enter the operational journal from the plugin error; plugin
error messages are not retry policy. Host/transport failures still use the
existing failed path. For granted worker HTTP, the origin-wide 429 cooldown
is recorded independently of the result. Validated retryable rate limits with
that host evidence defer the same Demand without a failure debit. The circuit
is checked before plugin launch and at HTTP dispatch. Already accepted
preservation and Discovery are still reconciled before any new invocation.

Reevaluate native workflow/queue if a supported API can persist the runnable
intent and priority in the caller's transaction and join the publication
fence, or if a future independent path has no such constraints. Do not add
a second job ledger to approximate equivalence.

## 002: Read Stashd's acknowledged OCFL format directly

**Concluded: retain Stashd's existing OCFL reader and writer.** The feasibility
investigation did not select a `rocfl` production dependency, fork, or
format-layer extraction project.

`rocfl` 1.7.0 was inspected without S3 features.
It provides an independent OCFL validator (`validate_object_at`) and mature
standard layout/staging helpers. Its `ocfl/store/fs.rs::write_new_version`
renames the version directory and `copy_inventory_files` then uses separate
`fs::copy` calls for the root pair. A killed copy can damage the incumbent
sidecar and `get_inventory` does not implement Stashd's acknowledgement
selection. Stashd's PHP `ocfl_layout.json` is the exact historical five-field
layout configuration; standard-layout discovery cannot be assumed to open
it or preserve Stashd's acknowledgement rules.

Use the local reader to preserve or report the previously acknowledged
inventory even if the root inventory has advanced. Read and hash the same
bytes that are decoded. Check immutable inventory copies and payloads; exact
file reads hash only selected content. Use `rustix::fs::openat2` relative to
the owned Vault descriptor, reject links, and stream bytes instead of loading
payloads. The framework's `Storage` abstraction does not expose scoped file
descriptors or `openat2`, and local storage writes do not supply a non-clobber
commit or the sidecar acknowledgement sequence. Use its facilities for
ordinary storage where this precision is not required.

The local writer shares PHP's Vault authority inode. It uses close-on-drop
file handles, private acquisition copies, bounded inventories, staging next to
the destination, non-replacing version rename and root sidecar rename as the
acknowledgement point. It verifies payloads before and after publication and
refuses to append past unreconciled material. PHP round-trip testing showed that
PHP reserializes historical `created` values at UTC seconds precision on its
next append; use that exact wire format for new Rust versions so this leaves
the historical inventory blocks unchanged. Keep the v1 UUID preimages as
public format, including existing JSON escaping rules for Asset identity keys.
No power-loss or distributed-writer guarantee is asserted here. The feasibility
probes found that normal `rocfl` reads could return a newer root inventory
before the acknowledgement changed, and that its filesystem writer could not
participate in the Vault authority and replay protocol. Adopting it would
require replacing a substantial part of the storage and publication path.

The first version has no previous acknowledgement to fall back to. Rust
builds and verifies the complete Object in a private scratch slot under
`extensions/stashd-transactions/first-publication`, then renames it without
replacement into its canonical layout path. Retry clears only this private
slot under the Vault lock; it is never custody, a journal or a published
Object. The rename requires the staging and object parent to share a mount.
Legacy incomplete canonical Objects still require explicit reconciliation;
existing acknowledged Objects retain the root-sidecar update boundary.
For a sealed transaction that appends to an existing Object, Rust uses the
same private scratch for transient writes. After the version directory has
been renamed, replay can acknowledge that exact detached version without
reconstructing or replacing it. The retained plan, candidate, custody,
predecessor inventory histories, exact binding, payloads and pins must
agree before advancing the root pair. A wrong or ambiguous successor and
a root inventory inconsistent with both the acknowledged and planned
versions are contained. Direct append commands without a plan continue to
refuse interrupted canonical Objects. None of this changes the archive format.

`vault:rebuild-projection` holds the same publication lock from physical
scan through SQL replacement. Per-Item failures discard that Item's
entire row group, while unsafe/incomplete root discovery and SQL failures
leave the existing projection intact. The spool is private and temporary;
the Vault remains the only source. Laravel owns the PostgreSQL transaction.
The projection covers Item revision records and exact pins; it cannot yet
prove a multi-Object preservation transaction is complete.

**Single-file local preservation transactions retain the PHP v1 journal format.**
An immutable candidate seals accepted bytes. An immutable plan binds the
predecessors and resulting deltas; each exact version supplies physical evidence
before completion is saved. A missing plan cannot be inferred from an already
published version naming that transaction. Replays do not read producer paths.
Custody release requires verified completion, durable release authorization and
unchanged copies; it touches only the candidate's named custody files.
The later progressive path uses `stashd-transaction-2` for a compound Asset
candidate while preserving the published Item, Asset and OCFL formats. PHP
can inspect those published Objects but cannot replay the compound Rust
transaction; see [recovery and publication](acquisition-v020.md#recovery-and-publication).

PHP v1 plan hashes require its JSON escaping and array shape, shortest finite
double representation, and a distinction between `1` and `1.0`. These are
archival serialization rules, not a PHP runtime dependency. Verified fixtures
include Unicode/slash escapes, signed integers, decimal types, representative
exponents and exact predecessor ordering. Broad numeric-encoding property tests
are still needed. Journals over 16 MiB are rejected;
manifest/inventory and resource bounds still need the full contract review.

`vault:audit-transactions` reads one journal at a time from a consistent
offline snapshot, spools the evidence report and never recovers or removes
content. It distinguishes unsealed scratch, sealed candidates, valid plans,
verified detached successors pending acknowledgement,
completion, interrupted release, released custody and unverified evidence.
A plan with contradictory versions or invalid hashes does not authorize
automatic recovery. The operator can replay an identified transaction with
the existing recovery command after reviewing its evidence.

## 003: Plugin runtime evaluation

**Accepted for unpacked native Input packages.**
The released Laravel Rust process API provides fixed input, complete output
and chunk callbacks; it does not expose interactive binary stdin plus an
incremental reader able to check the size prefix before collecting output.
Use Tokio `process::Command`, bounded async stdio framing and one invocation
deadline. Bind only the installed revision and documented runtime paths;
close inherited descriptors, clear environment, unshare PID and network,
discard stderr, terminate the namespace/children on all exits. On this Linux
host Bubblewrap 0.13.1 with unshared namespaces successfully ran system
PHP 8.5.12 and the published SDK, independently built and pinned. `wit-bindgen` targets
the Component Model; it does not encode this native JSON RPC transport. The
published WIT/schema and RPC vectors govern validation. Keep manifest/schema
checks versioned and run the original package without rewriting it.

Core consumes the released `stashd-protocol` crate, generated from Plugin API
v0.20.0 at `b33c7d9cc9ec0c7cd609aff2900c3652f379d323`. WIT owns the Input
lifecycle values and callback records; Core owns resource lifetime, grant
checks, capacity, and custody. The RPC hello and resource-drop envelopes are
transport controls. The v0.19 acquisition result remains an isolated
success-only adapter; a v0.20 terminal result never adopts staged artifacts.

Live Discovery expectations and `update-expectations` require a diagnostic
record (`{"message": …, "evidence": […]}`). Rejection of previously tolerated
positional arrays is intentional. The old decoder normalized those arrays
before storing them. Discovery validates a typed view and retains the original
observation representation for writing and hashing. Stored observations and
expectation documents replay without a fallback decoder or a storage rewrite.
Discovery tokens, credential references, and metadata JSON strings remain
opaque to the WIT codec. Core still checks that metadata documents are objects
with unique members and preserves the JSON strings themselves.

The bundled manifest is the byte-for-byte public generated schema (API
`v0.19.1`, SHA-256 `c7c0e384c1c44190b4ada2ee83d4aedd82b2a329972885e600fab937759d7388`).
`jsonschema` validation has no HTTP/file resolver features; duplicate-name
rejection precedes schema or RPC interpretation. The operator provides a
stable unpacked import directory. The installer copies bounded material into a
private directory, confines component artifacts and contained symlinks, and
publishes a digest-named revision by non-replacing rename. At launch it
rechecks that digest. The versioned tree digest encodes relative entry names,
kind, link targets, regular-file hashes and executable status unambiguously.
It is local to Rust's operational store; existing PHP package-directory keys
are not Rust keys. Re-import unpacked packages when migrating a deployment,
retaining the mapping if migrating references. This is not a change to the
manifest, wire or package artifact formats. No tag fallback is permitted.

Use close-on-exec on inherited descriptors before `prlimit`/Bubblewrap,
`kill_on_drop` for Tokio ownership and explicit supervisor cleanup for normal,
timed-out, cancelled and failed exchanges. There is no OCI distribution path.
Probe grants no callbacks; resolve grants at most 100 diagnostic callbacks and logs only
host-owned correlation fields.

The trusted Bubblewrap launch reports its namespace-init PID over a private
descriptor while the plugin is behind Bubblewrap's launch gate. Bind that
direct child to a pidfd before releasing the gate. On exit or revocation,
terminate the PID namespace and observe that pidfd become readable before
reaping the launcher; waiting only for the wrapper does not prove descendant
reaping. The Database does not hold the pidfd and a new process cannot
reconstruct its authority by trusting an old numeric PID.

An explicitly delegated cgroup v2 profile puts all invocations of the same
plugin ID in one configured leaf, regardless of package revision or worker.
The process enters before exec. Group population, a short deployment flock
and a plugin lock serialize conservative memory/task reservations across
CLI processes. Contention defers the same Demand without a retry debit.
The profile uses kernel ceilings and does not use OOM or fork failure as
its admission policy. See [plugin deployment capacity](storage.md#plugin-deployment-capacity)
for deployment assumptions and limits beyond this profile.

Opt-in Input HTTP grants attach to the exact installed revision and component.
The sandbox remains offline; only the host opens a connection to the approved
origin and numeric address. Recheck the grant and any approved bearer token
when used. No raw credential is granted, and a changed policy requires a new
invocation. Use the already-locked reqwest transport for TLS and HTTP framing;
disable its redirect, proxy and retry policies. The invocation owns every
handle, transfers a request body once even on typed denial, and exposes a
response body through the existing frame-sized reader from an anonymous file.
See [deployment policy](storage.md#plugin-http-grants) for scope and limits.

Use the framework's logging for safe metadata and typed event dispatch when
Event Management has emitted facts. Do not equate an app dispatch, queue or
WebSocket delivery with a durable fact or PREMIS record.

## 004: Discovery's continuation is department state

The Filesystem adapter retains at most 100 observations and the active
directory stack. Resume uses the stored stack positions and rejects a replaced
root inode. Native directory iteration does not provide an immutable namespace
snapshot; rescans of a changing tree can see different entries. The PostgreSQL
transaction commits the continuation, observation rows and Catalogue source
identities together; both initial and final checks use the same Attempt
publication authority as Operations. A terminal discovery outcome stays
authoritative through a worker crash ahead of Assignment completion. A
deficiency does not delete earlier observations or preserved Items.

Stash membership in this slice derives from existing Input attachments and
stable source associations; it does not need a duplicate membership write for
each discovery callback. Editorial membership requires further work.

## 005: Filesystem Broadcast stages anonymous destination inodes

Frozen selection rows retain exact Item versions from accepted acquisition
results and never grant access to the producer's source path. The bounded
plan validates archived provenance and pins and indexes folded file/directory
prefixes in PostgreSQL before writing output. Validated Vault file descriptors
supply the bytes. A destination-directory `flock` prevents overlapping builds
by cooperating local workers. A successor can wait for the prior process to
release that lock, with lease renewal and a bounded wait. Existing paths are
checked for case aliases, symlinks, type, and matching byte evidence.

Copy to an `O_TMPFILE` inode in the final parent filesystem; verify it, then
publish with a non-replacing `linkat` from its process descriptor. This links
a **new copy**, never a canonical Vault inode. Process death closes the
anonymous staging file automatically and cannot leave a stale named
workspace. Do not substitute an unproven fallback if the destination lacks
`O_TMPFILE`. The short, fenced local link/report boundary needs descriptor
operations beyond Laravel Storage. Final files can outlive a lost SQL report;
fresh Attempts verify and reuse equal outputs. Provisional reports are visible
only after Operations result acceptance. This does not provide filesystem
rollback, hostile writers, remote storage or distributed destination locks.

## 006: External discovery uses the same PostgreSQL checkpoint

The Demand freezes the package pin, resolved Input ID, intent and initial
refresh baseline. Active requests rejoin that Assignment without submitting
new input; explicit readmission after an interrupted failure retains the
original Demand bytes and Run. RPC acknowledges a batch only after the
observations, Catalogue associations and progress commit under the Attempt
fence. A lost terminal response cannot reopen a committed run. Baseline
replacement is part of exhaustive acceptance; partial and indeterminate
coverage preserve it.

External Refresh and Complete have independent Work keys and coalesce per
mode. Admission locks the Input and records a dependency on any active
opposite-mode Assignment. The dependent stays visible and unclaimed until
the predecessor settles; independent Inputs remain eligible. This keeps the
shared refresh baseline free from concurrent same-Input publication while
honouring distinct admitted Work. A new Refresh freezes the last baseline
committed at admission, including `none`; a later Complete cannot rewrite
its Demand. No second delivery ledger represents this dependency.

Opaque observations travel to SQL inside an escaped JSON envelope, preserving
legal embedded NUL characters despite PostgreSQL text restrictions. External
source links use the SHA-256 of the exact opaque ID as a bounded index key; the
complete discovered Item, including that ID and reference, is kept in its
accepted observation for a later independent lifecycle call.

## 007: Recover known Filesystem identities explicitly after database loss

An operator supplies the originally configured Input UUID and confirms the
current root before admission in the replacement database. When a custody
journal exists, the running Vault authority finishes accepted captures for
that Input before configuration is restored. Legacy incomplete acquisition
seals follow the [containment procedure](acquisition-cutover.md#legacy-containment);
an old SQL claim does not authorise their publication. Read verified canonical
Item history, checking its exact pins, and derive source associations from its
provenance. A conflicting claim, damaged relevant journal or mismatch with
verified history prevents configuration acceptance.
Unknown damaged evidence cannot identify an Input; restore that evidence
from backup when it is needed. This scan is an offline administrative
operation and holds the Vault lock across verification.

Configuration and restored Catalogue rows are accepted together in SQL. A
failed SQL commit can be retried using the same Vault evidence, including
any physical replay already completed. Stash attachments and previous
operational runs are not reconstructed from the Vault.

## 008: Discovery events observe accepted facts

Laravel's typed event dispatcher emits the transient continuation checkpoint
and the unclassified terminal coverage fact only after the fenced PostgreSQL
commit. The diagnostic listener receives the Run ID and a checkpoint number
or coverage kind. It receives no opaque state, credentials or raw plugin
diagnostics. Listener failure does not change a committed batch or its
acknowledgement. Delivery can be lost on process death after commit; the Run
remains authoritative. Neither event authorizes durable history, PREMIS or
client projection.

## 009: External acquisition adopts artifacts only with their outcome

**Historical SQL-fenced v0.19 implementation, superseded.** The account below
records the original adapter and its evidence. The current v0.19 adapter
still validates a successful lifecycle result as one unit, but then submits
one atomic adoption to the Vault-local authority. It no longer obtains custody
authority from an SQL fence. The [cutover](acquisition-cutover.md#released-external-protocol)
describes that replacement and legacy containment. The separate
[v0.20.0 profile](acquisition-v020.md) checkpoints components during an
invocation; its terminal result carries no artifact adoption.

The worker gets the complete saved observation and the pin from the Run's
immutable Discovery Demand. It invokes the package with local staging and a
16 MiB cumulative staged-byte allowance. Any HTTP grant is evaluated afresh
and is independent of that storage allowance.
Resources and completed receipts are invocation-scoped. Host-supplied size,
media type and opaque facets must match on use and on successful adoption.
Errors and invalid successes adopt nothing; unreturned output is discarded.

Initial custody copies and hashes bytes outside SQL. A live Attempt and the
Vault publication lock are both required to rename the sealed candidate.
The same short SQL fence applies to Filesystem acquisition. Once sealed,
physical reconciliation is authorized by the journal and the Vault lock.
The successor verifies the Demand binding and can finish without invoking a
plugin. An expired Attempt cannot accept the SQL result.

Adoption uses the existing v1 Item, Asset and transaction formats. Each
returned artifact gets an acquisition-scoped Asset key; the protocol does not
give a stable cross-invocation artifact key or applicability rule for replacing
prior representations. Preserve the previous exact pins and keep the validated
complete or partial outcome, diagnostics and opaque facets in the Item revision
with the new pins, even for zero artifacts. Do not archive the transient
receipt locator. A later Discovery/Acquisition can append evidence; retry of a
partial capture within the same Run is not yet implemented. The Filesystem
Broadcast adapter rejects a Stash containing externally acquired Items until
it has explicit publication paths; plugin references are not paths.
