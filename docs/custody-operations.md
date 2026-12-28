# Operations and acquisition custody

This page records the prepared-payload proof and its original migration
plan. Its baseline limitations are historical. See
[Acquisition custody cutover](acquisition-cutover.md) for the implemented
acquisition paths and operator procedure, and
[v0.20.0 acquisition](acquisition-v020.md) for the later progressive profile.

This proof builds on custody `a761631` and model-first Operations `2b551e4`.
At that proof baseline the Filesystem and external Input handlers retained
their legacy behavior. Its new entry points were explicit
`operations:custody-schedule`, `operations:custody-work` and
`operations:custody-reconcile` commands for prepared payloads. The ordinary
worker excludes that Work type.

## Ordered custody, separate execution history

1. The proof scheduler freezes a Vault, Item URI and compatible source
   basis in a typed Demand. One Assignment maps to one Vault-local scope.
   The proof lane offers work only for its Vault. PostgreSQL still
   controls selection, priority, offer expiry and Attempt history.
2. The worker reads the authority's epoch, verifies the SQL offer is still
   eligible and asks for activation at that epoch. It never refreshes
   the epoch and retries an obsolete offer. The PostgreSQL eligibility
   check applies only to *offering* work; it holds no lock across the
   authority call. A previously committed offer and a later request can
   race; the authority's own durable decision decides which takes effect.
3. Once granted, the worker prepares, renews, accepts and settles through
   custody with no database calls. It renews on the control lane while
   preparation/verification is running. A definite execution failure asks
   custody to revoke its grant. If the outcome is uncertain, it leaves the
   decision for reconciliation. An expired SQL offer cannot revoke a
   granted worker; the authority's own expiry, restart or decisions do.
4. Reconciliation conditionally upserts a model-backed SQL projection by
   increasing journal sequence. It persists epoch, latest owning Attempt,
   accepted count, watermark, effective cancellation and typed settlement.
   It checks that the Attempt belongs to the Assignment. No grant token is
   stored in PostgreSQL. The projection contains no clock-derived
   `live_grant`; expiry can occur without a new record. Duplicate and delayed
   updates cannot rewind settlement or cancellation. SQL can reconstruct
   the projection when scheduling/history rows are intact.
5. A request to cancel first stores scheduling intent. The authority
   orders an immutable stop against acceptance and settlement. Even a
   scope with no grant can record a stop; approval of a replacement grant
   then fails. If settlement already won, that settlement is projected.
   The durable SQL `cancelled` phase means the stop is effective, even if
   worker cleanup is pending. The open Attempt and worker observations
   remain separate; reconciliation closes an orphaned terminal Attempt
   only after local PID namespace and start-time observation shows it
   is gone. A disconnected worker is never inferred successful from a
   settlement. If an earlier scheduler transition already recorded an
   interruption, a late worker does not rewrite it.

Use `operations:custody-reconcile <assignment>` to rebuild a mirror or
retry a persisted cancellation after an authority or database outage.
There is no fleet-wide reconciliation daemon or acquisition deployment
switch in this milestone. Loss of all scheduling/history rows would
require restoring them separately; the journal remains the source of
accepted bytes and decisions.

## Reproduce the proof

```sh
mkdir -p .local
cargo build --locked --features custody-fault-injection
cp target/debug/stashd-core .local/stashd-core-custody-operations-fault
cargo build --locked
python3 -B tests/custody_acceptance.py .local/stashd-core-custody-operations-fault \
  --binary target/debug/stashd-core
python3 -B tests/custody_operations_acceptance.py .local/stashd-core-custody-operations-fault
python3 -B tests/persistence_acceptance.py
python3 -B tests/persistence_architecture.py
cargo build --release --locked --features custody-fault-injection
python3 -B tests/custody_replay.py target/release/stashd-core
```

The process test stops real workers before activation and after a grant,
crashes the authority while PostgreSQL remains live, replaces an expired
offer with an old worker still alive, and faults the executor after
settlement. It inspects payloads and the immutable journal independently
of SQL. It races stop against a verified checkpoint and against an
already accepted checkpoint, checks that effective cancellation does not
fabricate a teardown, and delivers a delayed projection after a newer
terminal decision. It pauses a disposable PostgreSQL server after granting
and expiring the SQL offer, observes real acceptance and settlement, then
reconstructs both the delayed and deleted projection. Journal durability
remains at the [evidence level of the host](acquisition-custody-authority.md).

## Legacy cutover sequence

This is the original sequence proposed after the prepared-payload proof.
Use [the implemented containment and cutover procedure](acquisition-cutover.md#legacy-containment)
for an actual deployment. The later v0.20 integration is documented separately;
the sequence below does not identify today's remaining backlog.

1. **Contain and quiesce.** Freeze legacy acquisition admission and drain
   or stop every process that can execute Filesystem or external acquisition.
   Confirm Worker/Attempt state and actual process teardown, including old
   binaries and grant-bearing helpers. During reconciliation, disable
   legacy seal/recovery/release entry points for the affected acquisitions;
   keep evidence inspection read-only. Do not treat a SQL lease or an
   idle queue as proof there can be no remaining Vault writer. This
   milestone does not add the production containment switch.
2. **Classify before moving bytes.** Inventory the existing
   `stashd-transaction-1` buckets under the quiesced Vault. Match candidate
   IDs to the typed acquisition ledger, assignment/demand, run, Vault,
   exact Item identity and producer binding; verify the candidate checksum,
   byte fixity, plan, exact OCFL pins, completion and release where present.
   Retain verified completed history as archived evidence; don't turn it
   into invented custody ACKs. A plan or seal without trustworthy evidence
   of publication and authority remains ambiguous because both legacy
   callers can rename before SQL rolls back. Keep those buckets and their
   bytes intact, out of automatic recover/publish/release. Classify missing
   and contradictory records as incidents. `.preparing-*` is scratch,
   never accepted custody. Keep an operator-reviewed reconciliation record
   for any ambiguous evidence reused by explicit adoption or recapture.
3. **Replace both callers atomically.** Convert the Acquisition and
   affected Discovery-binding persistence to model-backed typed IDs and
   queries, removing the corresponding debt fingerprints. In
   `src/integration/acquisition.rs`, replace `acquire` and `acquire_external`
   together. Replace the `operations::checkpoint` wrapped
   `Vault::accept_custody` calls, including the paths that recover a sealed
   legacy transaction. Keep the Filesystem `original` identity; require
   explicit evidence before mapping older external synthetic names to new
   stable keys. Eligibility and cancellation intent remain in Operations;
   prepare outside the authority lock, and let the authority own grants,
   changes and authoritative acceptance. A v0.19 adapter, if retained,
   still waits for the old successful-result validation before submitting
   components. Do not make failed v0.19 launches acquire new effects.
4. **Publish from a frozen authority decision.** Adapt
   `src/records_and_archives/transactions.rs` to construct an immutable
   per-Item candidate from a fixed accepted watermark. Verify archived
   Asset revisions before publishing exact Item pins. Only an explicit
   durable release decision referencing a verified archived replacement
   can reclaim accepted copies. Prove faults between custody, candidate
   sealing, OCFL publication, projection and release. Until then, accepted
   copies remain retained and budgeted.
5. **Original cutover plan (superseded).** Per-installation host interruption
   is no longer required; see [current storage support](storage.md). The
   migration and developer checks remain: reconcile history, exercise PostgreSQL outages and
   cutover races, and verify both legacy code paths can no longer install
   new seals. At this stage v0.20 callbacks and source/expectation validation
   were a later integration boundary; their implemented scope and remaining
   limits are now recorded in [the v0.20.0 profile](acquisition-v020.md).
