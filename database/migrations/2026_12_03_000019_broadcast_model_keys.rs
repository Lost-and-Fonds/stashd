use laravel::db::{AnyTransaction, query};

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    // Keep the selection-scoped constraints used by the publication protocol.
    query!(
        tx,
        "ALTER TABLE broadcast_entries ADD COLUMN model_id uuid NOT NULL DEFAULT uuidv7() UNIQUE"
    )
    .statement()
    .await?;
    query!(
        tx,
        "ALTER TABLE broadcast_names ADD COLUMN model_id uuid NOT NULL DEFAULT uuidv7() UNIQUE"
    )
    .statement()
    .await?;
    Ok(())
}
