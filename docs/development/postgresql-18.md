# PostgreSQL 18 upgrade

Stashd supports PostgreSQL **18 or later** for Operations and the Catalogue.
Use PHP with `pdo_pgsql`; `SHOW server_version;` verifies the server, which may
differ from the version printed by a local `psql --version`. For a new
installation, create an empty database owned by the unprivileged application
role, configure `STASHD_OPERATIONS_*` as described in the
[Filesystem setup](../filesystem-round-trip.md#configure-through-the-cli), then
run `php tempest operations:install`. That command applies the Tempest
migrations and initializes the Durable journal and message transport.

## Container storage

With the official `postgres:18-alpine` image, mount a **new named volume or
bind directory at `/var/lib/postgresql`**. Leave `PGDATA` unset so the image
uses `/var/lib/postgresql/18/docker`. For example, the `volumes` entry for the
18 service can be `stashd_pg18:/var/lib/postgresql`, with `stashd_pg18`
declared as a new named volume.

The official 16 image defaults to `/var/lib/postgresql/data`. Keep its volume,
mount configuration and image intact. Swapping the tag or changing `PGDATA`
does not upgrade a cluster and can leave the application pointed at a different,
empty database. For Lerd, check the actual server major: `.lerd.yaml` selects
the `postgres` service, whose version and storage are managed outside this
checkout. Coordinate changes to a shared service with its other consumers.

## Upgrade a PostgreSQL 16 installation

Use a logical dump and restore into a separate cluster. Rehearse against a copy
first and budget for the dump, both clusters and the maintenance window.

1. Record the old Stashd revision, database roles, ownership, extensions, database
   locale/encoding, privileges and connection settings. Prepare those roles and
   dependencies on PostgreSQL 18. On a self-managed cluster, capture globals
   with `pg_dumpall --globals-only`; review them before provisioning roles,
   memberships and tablespaces on the target. Protect the globals file and
   dump as secrets. On a managed service, use its supported role and extension
   provisioning. Preserve the application owner and grants.
2. Stop Stashd writers and prevent new work: web writes, schedulers, CLI jobs
   and workers. Let running work reach its normal stopping point and keep
   workers paused until validation is complete. Retain queued work in the
   database. Take a verified backup of the 16 cluster and a coordinated backup
   of Vault and any external output affected by work. Keep the source volume
   and its matching image for rollback.
3. With PostgreSQL 18 client tools, dump the entire Stashd database, including
   the migration ledger, Operations, transport, and Catalogue schemas. Restore
   into a newly created empty database with matching locale/encoding and owner.
   Keep ownership and ACLs in the restore. Configure authentication separately
   (for example using a protected `.pgpass`).

   ```sh
   umask 077
   pg_dump --format=custom --file=stashd-pg16.dump "$OLD_DSN"
   pg_restore --exit-on-error --single-transaction \
     --dbname="$NEW_DSN" stashd-pg16.dump
   psql -X -v ON_ERROR_STOP=1 "$NEW_DSN" -c 'ANALYZE;'
   ```

   Here `OLD_DSN` and `NEW_DSN` are libpq connection strings for the separate
   databases. Recreate any database-level settings and grants separately when
   restoring into a pre-created database. Do not run application initialization
   on the target before the restore.
4. Before enabling writers, verify the target version, database and schema.
   Compare migration names and hashes and compare application rows and
   relationships: configurations, Assignments, Demands, Attempts, Results,
   queued envelopes, durable journal, Catalogue membership, Item/source
   identity links and publication reports. Check that existing catalogue IDs
   still resolve to the same Vault Items and historical pins. Point the
   Stashd configuration at 18 and run `php tempest operations:install`.
   On the same application revision it should not reapply tracked migrations.
   Inspect existing records with the CLI before restarting writers and monitor
   the first worker deliveries.

## Rollback

Before PostgreSQL 18 accepts writes that matter, stop the new application and
point the previous Stashd revision and workers back to the retained PostgreSQL
16 cluster. PostgreSQL 16 cannot open PostgreSQL 18 data files.

After writes resume, the retained 16 cluster is stale. Stop writers again and
account for new Vault versions, pending deliveries and externally published
files before deciding whether to fix forward or restore a coordinated checkpoint.
Switching back to the old database alone can lose records or repeat work; a
dump made after cutover is not a guaranteed downgrade path. Keep both volumes
and backups until the cutover has been accepted.
