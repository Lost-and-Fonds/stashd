use laravel::db::{AnyTransaction, query};

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    query!(tx, "CREATE TABLE browser_owners (
        id bigint PRIMARY KEY DEFAULT 1 CHECK (id = 1), username text NOT NULL UNIQUE,
        password text NOT NULL, remember_token text
    )").statement().await?;
    query!(tx, "CREATE TABLE archive_snapshots (
        vault_id text PRIMARY KEY, indexed_at timestamptz NOT NULL DEFAULT clock_timestamp(),
        versions bigint NOT NULL, incidents bigint NOT NULL
    )").statement().await?;
    // Pre-migration rows have no snapshot; never infer an empty archive from them.
    query!(tx, "ALTER TABLE archive_items ADD COLUMN head boolean NOT NULL DEFAULT false,
        ADD COLUMN ordinal bigint GENERATED ALWAYS AS (substring(version from 2)::bigint) STORED,
        ADD COLUMN transaction_id text").statement().await?;
    query!(tx, "ALTER TABLE archive_pins ADD COLUMN files json").statement().await?;
    query!(tx, "CREATE UNIQUE INDEX archive_head_by_uri ON archive_items(vault_id,uri) WHERE head").statement().await?;
    query!(tx, "CREATE INDEX archive_history_by_uri ON archive_items(vault_id,uri,ordinal DESC)").statement().await?;
    query!(tx, "CREATE INDEX source_observation_history ON discovery_items(input_id,source_id,model_id DESC)").statement().await?;
    query!(tx, "CREATE INDEX run_by_assignment ON discovery_runs(input_id,assignment_id DESC)").statement().await?;
    Ok(())
}
