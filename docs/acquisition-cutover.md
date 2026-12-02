# Acquisition custody cutover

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

## Legacy containment

Stop admission and quiesce all old workers and manual transaction writers
before switching binaries; confirm process teardown separately from SQL
lease state. Use the read-only transaction audit and match the candidate
identity, digest, provenance, plan, exact OCFL versions, completion and
release facts against Operations history. An unplanned `.preparing-*`
directory is scratch; the cutover does not adopt or erase it. A verified
completed legacy Item remains historical publication, with any still
retained copies treated as its separate release evidence.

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

On the authority set `STASHD_CUSTODY_MAX_ENTRIES` (1–8,192, default
2,048), `STASHD_CUSTODY_MAX_BYTES` (128 KiB–256 GiB, default 64 GiB), and
`STASHD_CUSTODY_VERIFICATIONS` (1–8, default 2). The authority supplies
limits to its cooperating preparers. These values are in the version-3
qualification profile; get the profile with the intended configuration.
A 16 GiB per-payload bound and the existing filesystem free-space
headroom still apply. Logical allowance is not a disk reservation.
Verification and publication use the data lane; control has its own
socket and slots. A hung filesystem can still delay serial decisions.

Normal acquisition refuses the process-crash proof authority. The
qualification labels describe matching operator attestations, not
independent confirmation of their experiments. Local tests exercised
capability probes, process death, injected failures, and real PostgreSQL
outage. No abrupt host restart, physical I/O failure, or power cut was
demonstrated by this work.
