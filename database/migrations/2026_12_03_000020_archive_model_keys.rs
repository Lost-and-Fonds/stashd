use laravel::db::{AnyTransaction, query};

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    // Leave the composite keys and the version-specific cascade in place.
    query!(
        tx,
        "ALTER TABLE archive_items ADD COLUMN model_id uuid NOT NULL DEFAULT uuidv7() UNIQUE"
    )
    .statement()
    .await?;
    query!(
        tx,
        "ALTER TABLE archive_pins ADD COLUMN model_id uuid NOT NULL DEFAULT uuidv7() UNIQUE"
    )
    .statement()
    .await?;
    query!(
        tx,
        "ALTER TABLE archive_incidents ADD COLUMN model_id uuid NOT NULL DEFAULT uuidv7() UNIQUE"
    )
    .statement()
    .await?;
    Ok(())
}
