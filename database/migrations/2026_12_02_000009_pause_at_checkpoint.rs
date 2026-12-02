use laravel::db::{AnyTransaction, query};

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    query!(
        tx,
        "ALTER TABLE assignments ADD COLUMN pause text CHECK (pause IN ('requested','paused'))"
    )
    .statement()
    .await?;
    query!(
        tx,
        "ALTER TABLE attempts DROP CONSTRAINT attempts_outcome_check,
         ADD CHECK (outcome IN ('succeeded','failed','interrupted','paused'))"
    )
    .statement()
    .await?;
    Ok(())
}
