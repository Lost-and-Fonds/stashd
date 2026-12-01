# Architectural decisions

## 001: PostgreSQL owns durable admission and Attempt publication

**Accepted for the first slice.** Use Laravel Rust's connection and
`db::transaction`, migration ledger and parameterized `db::query!`. Use
PostgreSQL SQL within those facilities for partial unique indexes, `SKIP
LOCKED`, `LATERAL`, `ON CONFLICT ... WHERE`, and database-time lease conditions.
The portable schema/query builders do not represent this combination of
constraints and conditional transitions. No separate SQLx pool or custom
migration machinery.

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
oldest unfinished Demand in an Assignment; interactive beats routine among
eligible unlocked Assignments. No transaction is held across file hashing.
Time is PostgreSQL's `clock_timestamp()`. The final fenced SQL mutation is
the authority decision; the Assignment row remains locked through COMMIT.
Expiry cannot create a successor during a live publication transaction.

A Tokio task owns ephemeral work; no task handle, channel or semaphore is
durable authority. The current one-at-a-time worker bounds in-process load,
not the number of processes another operator starts. Remaining design work:
departmental desired state, per-target admission policies, general fenced
checkpoints, retry budgets, host capacity, durable pause/cancel and worker
supervision. Cross-Object publication and custody require separate Vault
authority and recovery evidence; an SQL fence grants neither.

Reevaluate native workflow/queue if a supported API can persist the runnable
intent and priority in the caller's transaction and join the publication
fence, or if a future independent path has no such constraints. Do not add
a second job ledger to approximate equivalence.

## 002: Read Stashd's acknowledged OCFL format directly

**Accepted for the local reader.** `rocfl` 1.7.0 was inspected without S3 features.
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

The current reader accepts the specific v1.1/SHA-512 Stashd layout. Inspection
returns errors on corrupt acknowledged content; it does not rebuild indexes,
classify all provider failures, or recover damaged records. The historical
reader should be paired with independent standard validation and archival
record/custody checks before reuse for projection authority. No Vault writes
other than initialization are currently authorized by it. No power-loss or
distributed-writer guarantee is asserted. Revisit rocfl for independent
validation and any future upstream atomic writer that meets the crash contract.

## 003: Plugin runtime evaluation

**Decision to retain Bubblewrap; implementation pending at foundation.**
The released Laravel Rust process API provides fixed input, complete output
and chunk callbacks; it does not expose interactive binary stdin plus an
incremental reader able to check the size prefix before collecting output.
Use Tokio `process::Command`, bounded async stdio framing and one invocation
deadline. Bind only the installed revision and documented runtime paths;
close inherited descriptors, clear environment, unshare PID and network,
discard stderr, terminate the namespace/children on all exits. On this Linux
host Bubblewrap 0.13.1 with unshared namespaces successfully ran system
PHP 8.5.12. That is a prerequisite check, not an SDK interoperability proof.
A PHP SDK process is a useful independent WIT/RPC oracle. `wit-bindgen` targets
the Component Model; it does not encode this native JSON RPC transport. The
published WIT/schema and RPC vectors govern validation. Keep manifest/schema
checks versioned and run the original package without rewriting it.

Use the framework's logging for safe metadata and typed event dispatch when
Event Management has emitted facts. Do not equate an app dispatch, queue or
WebSocket delivery with a durable fact or PREMIS record.
