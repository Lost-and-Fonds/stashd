# Rust acquisition custody implementation plan

**Historical implementation plan.** The authority proof, Operations
integration and acquisition adapters described here have successors in
[the custody cutover](acquisition-cutover.md) and
[the v0.20.0 Input profile](acquisition-v020.md). Retain this plan's acceptance
obligations and provenance; do not treat every step below as unimplemented.
Deployment qualification and unproven cases remain explicit in those reports.

The [ratified architecture](https://github.com/Lost-and-Fonds/stashd-workspace/blob/16d5c8a43c7ddd21a63160a09100ee7ef1667ee8/docs/architecture/acquisition-custody.md)
defines custody authority. The first milestone proves it with two Core
processes and prepared bytes, independently of plugin RPC. This plan targets
`ca2e95a`; the acquisition path at that baseline was not a durable custody
implementation.

## First milestone: exclusive custody decisions

See the [Rust authority implementation and evidence](acquisition-custody-authority.md).

- **Owner and lifecycle:** A supervised Core process owns the custody writer
  for one Vault. Use a protected, stable lifetime lock for the custody
  journal, acquired before recovery and held until stop. Test a second process
  cannot serve while the first can still write; never replace the lock inode.
  Keep short decision serialization independent of the existing potentially
  long OCFL publication lock (`src/records_and_archives/ocfl/publication.rs`).
  Workers submit local commands; they never install authority records. Recover
  before listening, establish a durable new authority incarnation, and
  invalidate previous live grants without changing accepted evidence.
- **Journal:** Start with immutable, non-replacing records per acquisition
  scope, not a new global queue. Version the format; bind it to Vault, Item,
  scope and producer/source identities. Give records a sequence and previous
  record binding, checksum, deduplication key and exact decision data. Grant,
  revoke/cancel, accept, scope/continuation and settle records order effects.
  The accepted record binds component identity, receipt, byte length, SHA-512
  and private payload identity. Recover a verified prefix without promoting
  a prepared payload. A contradictory record or missing accepted payload
  contains the affected scope; never silently skip a broken prefix or
  overwrite its slot. Use bounded reads and explicit limits.
- **Storage:** Qualify private confinement, stable exclusivity, immutable
  payload installation, non-clobber record installation and persistence of
  file contents and required directory entries. In the local implementation,
  sync the prepared bytes and their namespace first, then the record and its
  directory. No ACK until both are durable; unknown sync/install outcomes
  block conflicting actions until verified. Refuse unsupported/read-only/
  unqualified mounts. `docs/storage.md` proves process-crash visibility on
  named setups, not power-loss durability. Separate capability probes,
  process fault tests and an abrupt restart proof.
- **Prepared bytes:** Stage outside the decision lock with unique private
  locations, a bounded byte grant, an immutable handoff, and no plugin path
  references. Retain preparation while the decision could be in flight.
  Reclaim only after the worker cannot write and the journal proves there
  is no reference. Verify accepted custody before promoting a candidate.
- **Proof:** Drive activate, prepare, accept/replay, revoke, takeover and
  cancel using independent processes. Inject death before/after payload sync,
  before/after record install and directory sync, after acceptance but before
  reply, and during startup invalidation. Inject failed writes, failed sync
  and missing/corrupt evidence. Check stale writers and same-slot conflicts,
  and read/hash exact bytes outside the implementation. Repeat with SQL
  disconnected and prove journal replay from a new process. This milestone
  does not require loading any plugin or claiming public API compatibility.

## Integrate Operations and replace legacy acquisition

See the [prepared-payload Operations proof and cutover sequence](custody-operations.md).

1. In `src/operations.rs`, keep durable scheduling, priority and Attempt
   history. For acquisition, treat SQL claim as an offer and wait for
   custody activation before starting execution. Route renewal, revocation,
   cancel and terminal settlement through the journal authority; mirror
   ordered facts to SQL idempotently. An effective cancellation precedes
   reaping; report achieved cancellation only when verified. A disconnected
   database cannot mint a successor or reverse a decision.
2. In `src/integration/acquisition.rs`, replace **both** `accept_custody`
   callers: `acquire` (Filesystem) and `acquire_external`. Remove physical
   sealing from the `operations::checkpoint` callback. Move the Filesystem
   adapter onto the same acceptance boundary, retaining existing `original`
   identity. Route legacy Input results through the new authority after
   successful lifecycle validation if still supporting that exact contract.
   The new Input adapter instead binds reservation writers and checkpoints
   while invoking; terminal results never adopt bytes.
3. In `src/records_and_archives/transactions.rs`, reuse the existing recoverable
   candidate and plan where their semantics match. Build immutable per-Item
   deltas from a fixed accepted watermark. The serial preservation authority
   publishes and verifies Assets, then exact Item pins. Reconcile projections
   from the journal and Vault, not from a worker's return. Preserve handles
   to accepted bytes until verified completion and durable release approval.
   Exercise failures between every OCFL step, SQL projection and release.
4. At cutover, quiesce legacy writers before enabling the new authority.
   Inventory sealed `stashd-transaction-1` evidence and classify completed,
   recoverable, missing and contradictory buckets. Keep verified completed
   history as-is. A legacy seal alone does not prove SQL authority at the
   physical rename; retain ambiguous pre-publication evidence and resolve it
   explicitly rather than promoting or deleting it. Never import private
   `.preparing-*` files as accepted. Keep old synthetic Asset keys unless
   supported by explicit identity evidence. Test offline recovery with the
   original producer and SQL projection absent.
