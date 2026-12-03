use laravel::db::{AnyTransaction, query};

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    // The pair remains the membership identity; Laravel uses a scalar key.
    query!(
        tx,
        "ALTER TABLE stash_inputs ADD COLUMN model_id uuid NOT NULL DEFAULT uuidv7() UNIQUE"
    )
    .statement()
    .await?;
    Ok(())
}
