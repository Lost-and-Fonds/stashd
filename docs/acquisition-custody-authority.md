# Vault-local acquisition custody: first Rust milestone

This page records the prepared-payload authority proof and its limits at that
milestone. Statements about missing integration or release paths below are
historical. See
[Acquisition custody cutover](acquisition-cutover.md) for the acquisition
adapters, publication and release, and the current qualification profile;
see [v0.20.0 acquisition](acquisition-v020.md) for progressive Input custody.

Baselines: [workspace `16d5c8a`](https://github.com/Lost-and-Fonds/stashd-workspace/blob/16d5c8a43c7ddd21a63160a09100ee7ef1667ee8/docs/architecture/acquisition-custody.md),
[Plugin API `5a70952`](https://github.com/Lost-and-Fonds/plugin-api/blob/5a70952986276fc5b00976b82c945807132b7e4f/protocol/input-acquisition.md),
and [Rust plan `08b9b9d`](https://github.com/Lost-and-Fonds/stashd-core-rust/blob/08b9b9d0a83efd5043e1c53e762cd97cc8ad2bcc/docs/acquisition-custody-plan.md).
At this milestone the authority was exercised through internal Core commands
and prepared files. PostgreSQL scheduling, plugin RPC and OCFL publication
had not yet been integrated as callers. They still do not own the journal's
acceptance decisions; the later adapters call the Vault-local authority.

## Ownership and ordered decisions

Run `custody:serve` in the foreground under a process supervisor. It takes a
nonblocking exclusive `flock` on the stable `authority.lock` inode before
replay. All request tasks keep that descriptor alive; SIGTERM/SIGINT stop
admission and drain accepted connections before releasing it. Recovery
persists a fresh incarnation before the private Unix socket becomes
available. Never replace the lock inode or mount tree while the service
is running. The server and workers are cooperating Core processes under
one trusted service account. Core owns the journal writer in code; this
does not protect against arbitrary code running as that account or root.
Plugins must not see the socket or custody directory.

A grant binds an Attempt, random token, scope, incarnation, increasing epoch
and byte allowance; scope identity fixes the exact Item URI, producer
namespace and source basis. Activation compares the expected epoch. A live
grant blocks a competing offer; lease time is measured by Linux `CLOCK_BOOTTIME`
(including suspend). Renewal, revoke, cancel, acceptance and settlement are
serialized by the authority. It tests expiry again at the final decision
boundary after expensive verification. A cancellation affects its epoch
only; an explicit compatible successor may resume the scope. Recovery never
restores a lease. An accepted receipt is still visible across cancellation,
replacement and restart.

A worker checks its grant with the authority, then copies a bounded amount
into a unique private directory. It finishes the file read-only, syncs it
and publishes the preparation by same-mount non-replacing rename. The
authority checks the binding and independently hashes and syncs the
preparation outside the decision mutex. Inside the mutex it checks the grant
again and appends at most one decision for the component. The same prepared
identifier and continuation under a live grant return the original receipt;
different claims conflict. A successor queries the receipt by scope and
component. Settlement checks the caller's watermark against the last
acceptance sequence and records the outcome without moving payloads into
OCFL. The internal fixture supplies the outcome; validating sealed
expectations and producer evidence belongs to the acquisition adapter.

## Journal and recovery

`extensions/stashd-custody` contains `incarnation.json`,
`scopes/<scope>/<20-digit sequence>.json`, sibling
`scopes/<scope>.head.json` files, and `prepared/<preparation>/` payloads.
Version 1 journal records are immutable JSON envelopes with the exact UTF-8
JSON body and its SHA-512. The body binds the Vault, scope, writer
incarnation, sequence, previous record checksum and decision. Activation
records bind the Item and producer/source. Acceptance records bind
the key, Attempt grant, prepared ID, byte count, SHA-512, continuation and
receipt. Receipt IDs are UUIDv5 of the scope and canonical component key.

The authority syncs the payload and required directories first. It writes
and syncs a new record, installs it using `RENAME_NOREPLACE`, syncs the
scope directory, then writes and syncs the new head and its parent. It
only replies with success after those barriers. A persistence error after
starting a decision makes the live authority uncertain: it refuses new
decisions, reconciliation reads and collection until restarted. The error
is an unknown outcome, not a definite rollback.

Replay checks the envelope, exact sequence and chain, the acknowledged
head, legal transitions and referenced payloads. At most one surviving
final record beyond the head can be reconciled; replay verifies and
re-syncs it and advances the head. Private scratch files never become
decisions. Missing, damaged or contradictory accepted evidence quarantines
the scope; a missing scope directory is detectable from its sibling head.
The other scopes can serve, but collection refuses while any prefix is
unknown. There is no independent witness against whole-Vault loss or
rollback of the journal and its head together.

Preparation and acceptance verification hold a shared preparation lock;
explicit collection needs that lock exclusively. It snapshots retained
preparations and live grants under the decision mutex, then scans without
holding that mutex. It retains anything accepted or still bound to a live
grant. Only proven unreferenced preparations are moved to `.discard-*`,
then removed; a crash during deletion cannot turn them into valid
preparations. Accepted custody has no release path in this milestone.

The proof's baseline limits were 512 scopes, 4,096 decisions per scope,
64 KiB per record or command, 16 GiB per prepared payload (or the lower grant limit), and
five minutes per lease request. The per-Vault preparation budget charges
2,048 entries and at most 64 GiB, including retained custody, allocated
in-flight byte bounds and 128 KiB of bookkeeping per entry. A short local lock
serializes allocation and directory renames. A separate admission check
leaves 128 MiB of reported filesystem headroom after in-flight allowances;
it cannot reserve space from unrelated filesystem writers. The limit bounds
logical allocations, not a physical filesystem quota. Stop all older
proof workers before upgrading: they do not share this budget.
The [current cutover limits](acquisition-cutover.md#deployment-limits-and-qualification)
include configurable preparation, verification and retained-scope budgets;
the baseline numbers here are not a separate deployment configuration.

Collection examines at most 128 removable entries per call, without
requiring the directory to be below its admission cap. Repeated collection
can reclaim an overfull old directory, while a quarantined or uncertain
prefix still blocks deletion. Retained custody counts against the limit
until a future verified archival release is implemented. There is no
accepted-payload eviction, compaction or new persistence mechanism.

The private control socket admits eight connections. Acceptance verification
and collection use a separate socket with two slots; a request cannot move
heavy work into the control lane. Reads have an absolute per-frame deadline.
Decision sync still serializes mutations and can block control on faulty
storage. Replies carry a typed failure plus the diagnostic: refusal,
integrity incident or unknown decision outcome. These are internal Core
messages; they are not Plugin API types. Journal IDs are distinct Rust
types with the same JSON representation as the original format.

## Storage qualification and evidence

`custody:capabilities` inspects the existing Vault without opening a writer.
A supported candidate reports `storage_support: experimental`, `durability:
unqualified`, `operator_claim: null` and `backend_probe: not-run`. This does
not certify the hardware or mean an operator experiment is required. See
[storage support](storage.md) for the supported local block and OpenZFS stacks.
Unknown topologies are refused. Same-mount confinement is enforced below the Vault.
Startup independently tests locking from a second description, non-clobber
rename, directory installation, file/directory sync and byte readback
before running replay or serving any request. The probe proves these
capabilities at runtime, not crash durability.

**Normal installation.** Run `custody:serve` without flags. `synchronized-local`
means the authority uses the supported filesystem's durability contract:
with intact storage honouring sync, ordering and atomic rename, an ACK must
survive process failure and abrupt host restart. The host must not acknowledge
before both payload and decision are durable. A lost reply is uncertain; read
the receipt after recovery rather than inferring failure. This is not a
claim that an individual disk, controller or power supply has been tested.
`custody:request '{"op":"status"}'` reports the successful backend probe,
recovery counts, uncertainty, quarantined scopes and any operator claim.

**Optional evidence.** Only pass `--qualification /absolute/path` to report
an actual operator experiment. The private service-owned JSON must contain
the exact format-3 `profile` captured in the service namespace with its
configured limits, plus nonempty evidence references for `process_crash`,
`simulated_storage_failure` and `abrupt_host_restart`. Include `power_loss`
only with separate evidence. Invalid or mismatched files fail closed. Status
reports `operator_claim` as `attested-abrupt-host-restart` or
`attested-power-loss`, otherwise null. These are statements by the operator,
not facts verified from reference strings. They cannot broaden storage support,
change ordering or retroactively certify any receipt. Withdraw stale claims.

New normal journals bind host and storage independently of optional evidence.
For a legacy attested journal, supply the matching original manifest on the
first startup to transition from the host-only binding. Keep the original
binary, manifest and backup together; do not alternate writers across this
change. Proof journals cannot transition to normal operation.

**Developer verification.** Use disposable fixtures for process and storage
faults, replay and independent byte/decision comparisons. These tests inform
support policy; they are not installation steps or physical claims.

The feature-gated `--proof` mode uses the same writes and barriers, reports
`process-crash-proof` on every reply, and cannot be opened later as a
normal journal. No deployment attestation ships with Core.

```sh
mkdir -p .local
cargo build --locked --features custody-fault-injection
cp target/debug/stashd-core .local/stashd-core-vault-custody-fault
cargo build --locked
python3 -B tests/custody_acceptance.py .local/stashd-core-vault-custody-fault \
  --binary target/debug/stashd-core
```

The suite runs the real binaries on disposable Vaults on Btrfs and hashes
the payloads and chain independently. It exercises competing owners and
offers, expiry and takeover with a live worker, cancellation in both orders,
renewal/revocation, exact and conflicting replay, restart and quarantine,
cleanup versus preparation/recovery, and settlement surviving executor
failure. It stops real PostgreSQL while the authority is running, then
accepts, settles and reconstructs from a fresh authority without PostgreSQL.
Injected payload and journal-file sync failures leave no acceptance.
An injected directory-sync failure or SIGKILL after record installation
leaves a visible uncertain tail, which recovery verifies and completes.
SIGKILL before installation leaves no record. A client or authority killed
before delivery cannot erase a synced decision. These are process-crash
and simulated syscall-error observations, not actual storage EIO,
host-restart or power-loss evidence.

The extended process suite also races independent preparations at both
aggregate limits, collects an overfull directory in batches, and holds both
verification slots at a deterministic gate while independent clients send
status, renewal and cancellation. The final local run took **26.3–38.6 ms** per
control command, including CLI startup.

`tests/custody_replay.py` measured eager restart in a release build on
local Btrfs: 24 scopes, 208 decisions and 80 mixed-size payloads totalling
993.5 MiB. Three warm-cache runs alongside the regression suites took
**1.92–2.09 s** inside replay (**1.93–2.10 s** to process readiness);
ready RSS was about **28 MiB**. Replay hashed the full corpus, and the harness checked
record counts, bytes, an exact receipt and its physical digest. No cold
cache, near-limit history or abrupt-host-restart benchmark was run.

## Legacy acquisition cutover

Both the Filesystem and external v0.19 acquisition regressions stop at
`transaction-candidate-sealed`, observe the physical candidate and payload
with a live, uncommitted `operations::checkpoint` transaction, terminate
that PostgreSQL backend and kill the worker. The exact candidate bytes
and checksum remain with no settled SQL result and no OCFL plan yet. A
replacement later consumes that evidence even with the original source
or plugin unavailable. The SQL rollback cannot undo the rename and the
seal alone cannot prove durable custody authority.

Production acquisition remains separate and experimental. See the
[implementation plan](acquisition-custody-plan.md) for the migration sequence.
