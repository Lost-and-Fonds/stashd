use laravel::db::{AnyTransaction, query};

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    query!(
        tx,
        "ALTER TABLE discovery_items ADD COLUMN first_observation json,
         ADD COLUMN expectation_observations json"
    )
    .statement()
    .await?;
    Ok(())
}
