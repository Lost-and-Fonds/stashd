# Vault-local acquisition custody: first Rust milestone

Baselines: [workspace `16d5c8a`](https://github.com/Lost-and-Fonds/stashd-workspace/blob/16d5c8a43c7ddd21a63160a09100ee7ef1667ee8/docs/architecture/acquisition-custody.md),
[Plugin API `5a70952`](https://github.com/Lost-and-Fonds/plugin-api/blob/5a70952986276fc5b00976b82c945807132b7e4f/protocol/input-acquisition.md),
and [Rust plan `08b9b9d`](https://github.com/Lost-and-Fonds/stashd-core-rust/blob/08b9b9d0a83efd5043e1c53e762cd97cc8ad2bcc/docs/acquisition-custody-plan.md).
The authority is exercised through internal Core commands and prepared files.
PostgreSQL scheduling and history, plugin RPC and OCFL publication have no
authority over this journal and do not call it yet.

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

Initial limits: 512 scopes, 4,096 decisions per scope, 64 KiB per record
or command, 16 GiB per prepared payload (or the lower grant limit), and
five minutes per lease request. Replay eagerly verifies the retained
payloads. There is no aggregate disk reservation, compaction or archived
payload release. No new dependencies or unsafe Rust were added; the code
uses the existing `rustix`, `tempfile`, SHA-512 and UUID support. The Linux
filesystem and clock calls live in the storage module.

## Storage qualification and evidence

`custody:capabilities` reports an **unqualified** profile. The authority
requires service-account-owned confined storage, an identified writable
local block mount (initial allowlist: Btrfs, ext4 or XFS), stable host and
mount identity, same-mount atomic rename with no replacement, a reliable
local lock, and working file/directory sync. Unsupported mounts or failed
exclusion refuse startup. Mount type and syscalls are capability checks;
an operator needs separate abrupt-restart evidence for this exact storage
stack, including its cache and flush configuration.

For a qualified deployment, pass `custody:serve --qualification /absolute/path`
with private service-account-owned JSON containing the exact `profile`
reported by `custody:capabilities` plus `restart_evidence`, a reference to the
operator's verification record. The program checks the binding and presence
of the attestation; it cannot verify the physical observation. Qualify with
disposable data on the actual stack: demonstrate exclusion, stop/restart
the host abruptly at the decision boundaries, and externally verify that
every observed acknowledgement still has its exact bytes and decision,
that an unacknowledged tail reconciles safely, and that stale grants are
refused. Record genuine power interruption separately if performed.
Treat a changed or unhealthy storage stack as unqualified.

The feature-gated `--proof` mode uses the same writes and barriers, reports
`process-crash-proof` on every reply, and cannot be opened later as a
qualified journal. No host reboot or power-loss trial was run for this
milestone. No qualified deployment attestation ships with it.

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

## Legacy acquisition cutover

Both the Filesystem and external v0.19 acquisition regressions stop at
`transaction-candidate-sealed`, observe the physical candidate and payload
with a live, uncommitted `operations::checkpoint` transaction, terminate
that PostgreSQL backend and kill the worker. The exact candidate bytes
and checksum remain with no settled SQL result and no OCFL plan yet. A
replacement later consumes that evidence even with the original source
or plugin unavailable. The SQL rollback cannot undo the rename and the
seal alone cannot prove durable custody authority.

The new service stays separate; legacy acquisition remains experimental and
must be quiesced for cutover. This milestone adds no runtime switch or
automatic migration of legacy seals. To enable the replacement, qualify the
storage, route activation and other control through the authority, build
the expectation/Resume and writer adapter, replace both legacy seal callers,
and prove publication and release from accepted evidence. Inventory legacy
`stashd-transaction-1` journals before enabling new writers and retain
ambiguous seals for explicit reconciliation.
