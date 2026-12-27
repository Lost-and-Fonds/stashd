# Acquisition custody cutover

## Select one observed source

`input:discoveries RUN` returns an opaque `source_id` for each observation.
Use `input:acquire RUN --source-id ID` to admit or retry only that source.
The returned Assignment refers to the selection, including on a repeated
request. A missing observation never falls back to a full refill. Input-wide
conflicts and the Run's outstanding limit still apply. Omitting `--source-id`
retains the bounded bulk refill. `input:admission` reports the whole Run,
so it can remain pending after the selected Assignment succeeds. Inspect
`operations:status ASSIGNMENT` and `input:acquisitions RUN` for its outcome.
Selection does not restrict a worker to that Assignment or cancel other work.

## Filesystem

Filesystem preserves the existing Item URI and the `original` Asset
identity. The component is `original` / `data.bin`; the admitted transaction
UUID is the stable custody scope and OCFL transaction identity. The
source fingerprint binds the discovered locator, not an assertion that
the provider's previous generation still exists. Capture rereads the
same file descriptor, verifies size and digest, and checks the original
inode and timestamps before making preparation visible. A changed or
substituted source cannot count as a finished preparation.

PostgreSQL offers work. The offered worker asks custody to activate at the
observed epoch, then copies, adopts and publishes without a SQL lease
check. One durable decision accepts the finished component, fixes capture
provenance and settles the single-file scope. Cancellation before that
decision stops the scope; after it, the accepted capture is settled and
must be published even if execution ends. The ordered stop is replayable
from a persisted scheduling request. SQL execution history and PID
observation do not decide what becomes custody.

The authority publishes a capture without the original source or
PostgreSQL. It stages a preservation candidate from the exact retained
bytes, checks its metadata and fixity against accepted evidence, and
uses the existing recoverable OCFL plan. Asset publication precedes the
Item and its exact versioned pins. Unchanged bytes with matching
provenance reuse the exact historical Item and Asset versions. Read-only
legacy completed history also remains readable as archived evidence.

This path uses Linux `syncfs` on the confined Vault mount before critical
publication transitions and before authorizing release. It is deliberately
conservative and can flush unrelated activity on that filesystem. Same-mount
confinement applies to the OCFL and transaction paths. A publication return
is insufficient: the authority independently verifies the archived Item,
pins, and replacement bytes, syncs them, then records the exact result in
the custody journal. Only after the release decision is durable can the
duplicate transaction copy and raw preparation be removed. Restart can
verify the archived replacement after authorized cleanup; missing or
contradictory evidence quarantines the scope. Release cannot remove an
unrelated archive version or overwrite existing accepted evidence.

The worker projects the result after verified publication. The projection
accepts that fact even if the originating SQL offer is stale. A later
`input:reconcile-acquisition <assignment>` can project the same result
again, using the Vault journal, while retaining old Attempt history. An
operator can also send `{"op":"publish","scope":"<transaction UUID>"}` to
the authority locally during a database outage; this does not create a
new grant or a new capture.
Stash membership remains a Discovery fact. `stash:items` reports archival
availability separately from membership, using a verified OCFL Item and
its exact pins even when the acquisition receipt has not reached SQL.

For a replacement PostgreSQL database, restore the Input with
`input:restore-filesystem`. When the Vault contains a custody journal,
restore requires its running authority. The authority finishes captures
for the original Input without consulting the lost database. Only then
does restore derive source claims from verified OCFL history and install
them in PostgreSQL. Reconstructing the old scheduling and Attempt
history still requires a database backup.

## Released external protocol

The v0.19 plugin host validates the entire successful lifecycle result
against its finished writers before passing it to the adapter. Duplicate,
unknown or forged receipts cannot produce partial adoption. Finished
artifacts omitted from an otherwise valid result remain private and are
discarded by the v0.19 host. Failed lifecycle results produce no custody.

The authority needs one atomic adoption step for the validated result.
One checkpoint per artifact would let a death or cancellation leave a
subset accepted. The adapter packages a deterministic manifest and the
exact returned bytes into one private, bounded preparation. The same
`Adopt` operation used by Filesystem validates the manifest binding and
shape, checks the live grant, and accepts and settles that bundle with
one decision. A valid zero-artifact or partial result retains its actual
outcome and deficiencies. The bundle is internal and never becomes an
Asset or a Plugin API type.

Publication expands the bundle using the original v0.19
`acquisition.<transaction>.<ordinal>` Asset keys. Existing Item revisions
and inherited exact pins are preserved. Before release, the authority
reconstructs the bundle digest from archived metadata and bytes at the
exact pinned versions. `input:reconcile-acquisition` works without the
plugin executable or store once the batch is accepted.

## Legacy containment

Stop admission and quiesce all old workers and manual transaction writers
before switching binaries; confirm process teardown separately from SQL
lease state. Use `vault:audit-transactions` and match the candidate
identity, digest, provenance, plan, exact OCFL versions, completion and
release facts against Operations history. An unplanned `.preparing-*`
directory is scratch; the cutover does not adopt or erase it. A verified
completed legacy Item remains historical publication, with any still
retained copies treated as its separate release evidence.
An incomplete legacy seal has no durable SQL checkpoint marker that can
prove authorization; even an intact plan is insufficient. A verified
completed legacy transaction or independently verified historical OCFL
publication is preserved as history. Legacy copies left over from a
verified completed transaction remain eligible for the legacy release
procedure; ambiguous and damaged cases are distinct and remain retained.

A legacy acquisition seal without verified completion cannot prove the
SQL fence survived its installation. Do not automatically publish or
delete it. For an exact unplanned seal whose bytes and Item base still
verify, an operator may run:

```sh
stashd-core vault:retain-legacy-acquisition TRANSACTION CANDIDATE_SHA512 --quiesced
```

This moves the complete evidence directory without replacement into
`extensions/stashd-transactions/retained-legacy/` and syncs the move.
Operators must quiesce the deployment; the flag is an attestation, not
automatic process exclusion for older binaries. Work can then be
recaptured under the new authority. A plan, detached effects,
contradictory evidence, or a moved Item base requires individual
reconciliation; the command does not move those cases. Keep abandoned
preparation and ambiguous evidence until an operator has resolved their
retention. `vault:recover-transaction`, release and Filesystem restoration
do not automatically promote a contained legacy acquisition.

## Deployment limits and qualification

Use `custody:capabilities` under the intended service account, then start a
normal build with `custody:serve`. Wait for `ready` and `synchronized-local`.
No interruption, evidence file or separate certification is required. The
[storage profile check](../src/records_and_archives/custody/storage.rs)
accepts barrier-enabled Btrfs, ext4 or XFS on one native PCIe NVMe device
(optionally through linear dm-crypt), or the [experimental single-disk
OpenZFS profile](storage.md#experimental-local-openzfs). Unsupported stacks
are refused even with a manifest. Startup independently verifies actual
storage operations and recovers the journal before acknowledging anything.
The [hosted CI loop-volume opt-in](acquisition-ci.md) is test-only.

On the authority set `STASHD_CUSTODY_MAX_ENTRIES` (1–8,192, default
2,048), `STASHD_CUSTODY_MAX_BYTES` (128 KiB–256 GiB, default 64 GiB), and
`STASHD_CUSTODY_VERIFICATIONS` (1–8, default 2). `STASHD_CUSTODY_MAX_SCOPES`
(1–32,768, default 512) bounds new scope admission; lowering it does not
delete or hide existing evidence. Released and refused-after-activation
scopes still count. There is no journal rotation, compaction or snapshot
in this cutover. Plan the deployment's lifetime scope budget before
enabling admission. The authority supplies
limits to its cooperating preparers. These values are in the version-3
qualification profile; get the profile with the intended configuration.
A 16 GiB per-payload bound and the existing 128 MiB filesystem headroom
still apply. The charged allowance covers prepared custody.
Publication can temporarily need additional space for the transaction
copy and OCFL staging; v0.19 also retains its separate private staging
quota. Logical allowance is not a physical reservation.
Verification and publication use the data lane; control has its own
socket and slots. A hung filesystem can still delay serial decisions.

Normal acquisition refuses the process-crash proof authority. The
Vault root and metadata may be readable by other users, but must be
service-owned and cannot be group- or world-writable. The custody
journal, its sockets and its prepared payloads require private permissions.
Check ownership and permissions on a legacy Vault during quiescence.

Optional [operator evidence](acquisition-custody-authority.md#storage-qualification-and-evidence)
is reported separately from the acknowledgement contract. Never promote a
proof journal. Do not use a failed or missing evidence check as a reason to
ignore a storage fault. Stop admission and reconcile before resuming.

## Process witnesses

Build Core and the two pre-cutover binaries with
`--features custody-fault-injection`. Use `05fc6d5` for the legacy Filesystem
seal and `f882822` for the legacy external seal. Run against disposable
PostgreSQL 19.0 and a Vault on a supported local mount:

```sh
python3 -B tests/filesystem_custody_cutover.py CUTOVER_BINARY LEGACY_FILESYSTEM_BINARY
python3 -B tests/external_acquisition_acceptance.py SDK_FIXTURE PHP_REFERENCE \
  CUTOVER_BINARY LEGACY_EXTERNAL_BINARY
python3 -B tests/filesystem_restore_acceptance.py CUTOVER_BINARY
```

These tests independently inspect the journal, private and retained
bytes, archived versions and pins, and SQL receipts. They reproduce both
legacy SQL rollbacks with the old binary and check containment and fresh
custody with the replacements.

## Plugin API v0.20

The progressive adapter uses the same authority and publication machinery.
See [v0.20 acquisition](acquisition-v020.md) for its contract coverage,
compatibility gates and independent process verification.
