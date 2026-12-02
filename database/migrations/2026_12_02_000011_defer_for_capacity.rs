use laravel::db::{AnyTransaction, query};

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    query!(
        tx,
        "ALTER TABLE attempts DROP CONSTRAINT attempts_outcome_check,
         ADD CHECK (outcome IN ('succeeded','failed','interrupted','paused','cancelled','deferred'))"
    )
    .statement()
    .await?;
    Ok(())
}
