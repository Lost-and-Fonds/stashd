use laravel::db::{AnyTransaction, query};

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    query!(
        tx,
        "ALTER TABLE demands ADD COLUMN retry_failures integer NOT NULL DEFAULT 0 CHECK (retry_failures >= 0)"
    )
    .statement()
    .await?;
    query!(
        tx,
        "ALTER TABLE attempts ADD COLUMN failure_kind text CHECK (failure_kind IN ('permanent','retryable')),
           ADD COLUMN failure text,
           ADD CHECK ((failure IS NULL) = (failure_kind IS NULL)),
           ADD CHECK (failure_kind IS NULL OR outcome IS NOT DISTINCT FROM 'failed')"
    )
    .statement()
    .await?;
    Ok(())
}
