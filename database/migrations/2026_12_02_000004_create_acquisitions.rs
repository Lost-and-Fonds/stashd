use laravel::db::{AnyTransaction, query};

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    query!(
        tx,
        "CREATE TABLE acquisitions (
            run_id uuid NOT NULL, source_id text NOT NULL,
            transaction_id uuid NOT NULL UNIQUE,
            assignment_id uuid NOT NULL REFERENCES assignments(id),
            PRIMARY KEY (run_id, source_id),
            FOREIGN KEY (run_id, source_id) REFERENCES discovery_items(run_id, source_id)
        )"
    )
    .statement()
    .await?;
    Ok(())
}
