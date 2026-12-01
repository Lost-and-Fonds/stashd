use laravel::db::{AnyTransaction, query};

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    query!(tx, "DROP INDEX runnable_work").statement().await?;
    query!(
        tx,
        "CREATE INDEX runnable_work ON assignments (priority DESC, id) WHERE ended_at IS NULL"
    )
    .statement()
    .await?;
    query!(
        tx,
        "CREATE TABLE inputs (
            id uuid PRIMARY KEY DEFAULT uuidv7(), component text NOT NULL,
            root text NOT NULL UNIQUE
        )"
    )
    .statement()
    .await?;
    query!(
        tx,
        "CREATE TABLE discovery_runs (
            id uuid PRIMARY KEY,
            input_id uuid NOT NULL REFERENCES inputs(id),
            assignment_id uuid NOT NULL REFERENCES assignments(id),
            continuation text, coverage json, batches integer NOT NULL DEFAULT 0,
            CHECK (coverage IS NULL OR continuation IS NULL)
        )"
    )
    .statement()
    .await?;
    query!(
        tx,
        "CREATE UNIQUE INDEX live_discovery ON discovery_runs (input_id) WHERE coverage IS NULL"
    )
    .statement()
    .await?;
    query!(tx,
        "CREATE TABLE catalogue_sources (
            input_id uuid NOT NULL REFERENCES inputs(id),
            source_id text NOT NULL, item_uri text NOT NULL UNIQUE DEFAULT ('urn:uuid:' || uuidv7()::text),
            PRIMARY KEY (input_id, source_id)
        )"
    ).statement().await?;
    query!(
        tx,
        "CREATE TABLE discovery_items (
            run_id uuid NOT NULL REFERENCES discovery_runs(id), input_id uuid NOT NULL,
            source_id text NOT NULL, observation json NOT NULL,
            PRIMARY KEY (run_id, source_id),
            FOREIGN KEY (input_id, source_id) REFERENCES catalogue_sources(input_id, source_id)
        )"
    )
    .statement()
    .await?;
    query!(
        tx,
        "CREATE TABLE stashes (id uuid PRIMARY KEY DEFAULT uuidv7(), name text NOT NULL)"
    )
    .statement()
    .await?;
    query!(
        tx,
        "CREATE TABLE stash_inputs (
            stash_id uuid NOT NULL REFERENCES stashes(id),
            input_id uuid NOT NULL REFERENCES inputs(id),
            PRIMARY KEY (stash_id, input_id)
        )"
    )
    .statement()
    .await?;
    Ok(())
}
