use laravel::db::{AnyTransaction, query};

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    query!(
        tx,
        "ALTER TABLE assignments ADD COLUMN cancel_requested_at timestamptz, ADD COLUMN cancelled_at timestamptz,
           ADD CHECK (cancelled_at IS NULL OR (cancel_requested_at IS NOT NULL AND ended_at=cancelled_at))"
    )
    .statement()
    .await?;
    query!(
        tx,
        "ALTER TABLE demands ADD COLUMN cancelled_at timestamptz, DROP CONSTRAINT demands_check,
           ADD CHECK (num_nonnulls(result,error,cancelled_at) = (finished_at IS NOT NULL)::int)"
    )
    .statement()
    .await?;
    query!(
        tx,
        "ALTER TABLE attempts DROP CONSTRAINT attempts_outcome_check,
         ADD CHECK (outcome IN ('succeeded','failed','interrupted','paused','cancelled'))"
    )
    .statement()
    .await?;
    query!(
        tx,
        "ALTER TABLE discovery_runs ADD COLUMN abandoned_at timestamptz,
           ADD CHECK (abandoned_at IS NULL OR coverage IS NULL)"
    )
    .statement()
    .await?;
    query!(tx, "DROP INDEX live_discovery").statement().await?;
    query!(
        tx,
        "CREATE UNIQUE INDEX live_discovery ON discovery_runs(input_id,intent)
         WHERE coverage IS NULL AND abandoned_at IS NULL"
    )
    .statement()
    .await?;
    Ok(())
}
