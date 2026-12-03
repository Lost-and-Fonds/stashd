# PHP-to-Rust migration readiness

Use the pinned PHP Core `4f8c835` as the schema and behavior reference.
Archival interoperability and application cutover are separate gates.
No in-place schema migration or production cutover is implemented.

| State | Authoritative origin and proposed import | Readiness |
|---|---|---|
| Vault identity, Objects, historical metadata and exact pins | Keep `identity.json`, OCFL history and `extensions/stashd-transactions` together. Open a consistent copy under the original Vault identity, independently verify exact versions and pins, and rebuild disposable SQL projection from that copy. Preserve unresolved evidence rather than turning it into accepted success. | Bidirectional PHP/Rust fixtures and SQL replacement verified; full Volume/replica/repair and damaged-journal inventory still open. |
| Filesystem Input configuration | Export original `configurations.id`, kind/component and settings; confirm the current absolute root on the target host. Existing `input:restore-filesystem` can reclaim a known preserved Input UUID and verified canonical claims. | Verified with both a Rust-created Vault after SQL loss and a pinned PHP-created Vault with fresh Rust SQL. Inputs without any verified canonical claims need a configuration import path. Other operational state was outside these tests. |
| Catalogue associations | Export `acquisition_sources(input_id, source_id, item_uri)`, plus discovery `source_associations` and observations where needed. Preserve exact URI and Input UUID. Recompute any target-specific source keys only from confirmed original source data, and compare with Vault provenance. Unpreserved sources and associations with no surviving Vault witness cannot be rebuilt from OCFL. | Verified restoration covers preserved Filesystem claims; general source-row, pre-acquisition and external import are pending. |
| Stash membership and editorial state | Export `catalogue_stashes`, `catalogue_stash_inputs`, `catalogue_stash_items` and any deployment-specific selection or editorial data. Preserve membership identities explicitly. Rust currently derives membership from attached Inputs; this cannot encode independent editorial inclusion/ignore or manually selected state. | Cutover blocked for state Rust cannot represent; do not regenerate it as derived membership. |
| Installed plugin artifacts and pins | Export exact package contents, contract/component, legacy revision identity and any references. Import independently and verify the tree/artifact bytes; record a one-to-one legacy-pin → Rust-tree-digest mapping. Preserve Input UUID and full opaque resolved identity. Bind old continuation only if it is the exact same implementation and compatible pinned configuration. | Exact Rust pins and offline replay verified; PHP mapping, configured Input import and revision migration still pending. An opaque token has no defined generic migration protocol. |
| Durable Work and custody | Export assignments, ordered demands, attempts, checkpoints, results, custody receipts and reconciliations plus outstanding Integration run/acquisition/selection rows after quiescing PHP. Reconcile terminal and still-pending Work against verified custody/OCFL. Import logical intent/identity, immutable payload versions and safe checkpoint positions; do not reissue already-accepted effects or replay raw Messenger/Durable delivery data. Retain old attempts/errors as history and translate outstanding work only when compatible. | No import adapter or case-by-case conversion proof. Unknown job payload or custody is a migration incident, never a reason to discard accepted intent. |
| Broadcast configuration and prior results | Export configuration IDs, destinations, frozen `broadcast_runs`/`broadcast_selection` and earlier evidence in `broadcast_reports`. Check original exact pins, output mapping and independently verify any files retained at destination before accepting them. | Filesystem Broadcast runtime and inode reuse verified; config/selection/report import and non-Filesystem adapters pending. |

A cutover rehearsal uses a read-only database snapshot/export and a disposable
copy of the Vault and package store. Freeze producers before capturing the
authoritative handoff frontier. Inventory the exported identities and each
unsettled job; preserve the original database and original Vault together
for reversal. Use an isolated target schema and stable recovery evidence.
Check one-to-one identity, relationship and pending/terminal counts as
applicable, and verify representative exact-version bytes independently.
Run the target's reconciliation and repeat export/replay without making a
second version. Only then can an operator consider switching the sole writer.
Once Rust publishes new effects, reversal needs its own reconciliation;
restarting PHP against the former database is not a rollback procedure.

## Rust Core: PostgreSQL 18 to 19

Development and CI use **PostgreSQL 19.0**. Application statements still work
on 18.7 and use the same Laravel Rust 0.1.4 and SQLx PostgreSQL 0.9.1 driver.
Use the [PostgreSQL 19 release notes](https://www.postgresql.org/docs/release/19.0/#RELEASE-19-MIGRATION)
when evaluating cluster configuration and other schemas.

- Move data between major versions with dump/restore, `pg_upgrade`, or
  logical replication. The rehearsal uses the 19.0 dump and restore tools.
  PostgreSQL 19 requires `standard_conforming_strings=on`; recreate older
  dumps produced with it off. The fixture uses SCRAM, so the new MD5
  authentication warning and removal of RADIUS support do not affect it.
- Stashd's schema uses no `btree_gist` `inet`/`cidr` indexes, text-search or
  trigram indexes, `postgres_fdw`, or `json_array()` calls affected by 19.
  Review any local overrides of `max_locks_per_transaction` and the removed
  `io_workers`; a logical restore does not carry over server settings.
  JIT now defaults off and the default TOAST compression
  is LZ4. Compare actual plans and storage metrics after loading data.
- `pg_stat_lock` and `EXPLAIN (ANALYZE, IO)` can help investigate claim
  contention and read I/O. Concurrent `REPACK` is a candidate for maintaining
  busy tables. `ON CONFLICT DO SELECT … RETURNING` could eventually simplify
  idempotent lookups; requiring it here would drop 18 compatibility.

The [upgrade test](../tests/postgres_upgrade_acceptance.py) creates a fresh
18.7 database with the `e6a610b` executable and a disposable Vault, then
restores into a fresh 19.0 database. It compares schema, old row fields and
sequence positions before applying the new Core migrations. It resumes
pending work, checks the frozen Broadcast and rebuilds the archived projection
and Filesystem identities from the Vault. Both servers use separate loopback
ports; the fixture does not discover or connect to existing clusters.

```sh
podman pull docker.io/library/postgres:18.7-alpine
podman pull docker.io/library/postgres:19.0-alpine
python3 -B tests/postgres_upgrade_acceptance.py BASELINE_FAULT_BINARY CURRENT_FAULT_BINARY
STASHD_TEST_POSTGRES=18.7 python3 -B tests/persistence_acceptance.py
```

Build both binaries with `--locked --features custody-fault-injection` from
their respective checkouts. The six new scalar model keys on composite-key
tables are backfilled by PostgreSQL and leave the domain keys and constraints
in place. That `ALTER TABLE` takes an exclusive lock and rewrites the affected
tables; the fixture does not establish a production maintenance-window budget.
The rehearsal verifies a database-scoped logical restore, not a cluster-wide
physical upgrade, deployment role/ACL migration, or storage qualification.
