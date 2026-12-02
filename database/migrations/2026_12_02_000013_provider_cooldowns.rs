use laravel::db::{AnyTransaction, query};

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    query!(
        tx, "CREATE TABLE provider_cooldowns (origin text PRIMARY KEY, blocked_until timestamptz NOT NULL)"
    ).statement().await?;
    query!(
        tx,
        "ALTER TABLE attempts DROP CONSTRAINT attempts_outcome_check,
         ADD CHECK (outcome IN ('succeeded','failed','interrupted','paused','cancelled','deferred','provider_wait'))"
    ).statement().await?;
    Ok(())
}
