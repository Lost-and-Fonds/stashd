use laravel::db::{AnyTransaction, query};

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    query!(tx, "ALTER TABLE external_input_pins ADD COLUMN producer_namespace text")
        .statement()
        .await?;
    Ok(())
}
