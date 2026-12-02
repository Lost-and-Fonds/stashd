use laravel::db::{AnyTransaction, query};

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    // Laravel Rust 0.1.4 requires a scalar model key. Keep the original
    // composite constraints and joins as the domain identities.
    query!(
        tx,
        "ALTER TABLE catalogue_sources ADD COLUMN model_id uuid NOT NULL DEFAULT uuidv7() UNIQUE"
    )
    .statement()
    .await?;
    query!(
        tx,
        "ALTER TABLE discovery_items ADD COLUMN model_id uuid NOT NULL DEFAULT uuidv7() UNIQUE"
    )
    .statement()
    .await?;
    Ok(())
}
