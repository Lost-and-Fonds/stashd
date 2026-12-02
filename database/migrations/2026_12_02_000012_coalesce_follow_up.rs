use laravel::db::{AnyTransaction, query};

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    query!(
        tx,
        "ALTER TABLE assignments ADD COLUMN observed_watermark bigint CHECK (observed_watermark > 0),
           ADD COLUMN follow_up json, ADD CHECK (follow_up IS NULL OR observed_watermark IS NOT NULL)"
    )
    .statement()
    .await?;
    Ok(())
}
