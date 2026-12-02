use laravel::db::{AnyTransaction, query};

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    query!(
        tx,
        "ALTER TABLE assignments ADD COLUMN predecessor uuid REFERENCES assignments(id)"
    )
    .statement()
    .await?;
    query!(tx, "ALTER TABLE discovery_runs ADD COLUMN intent text")
        .statement()
        .await?;
    query!(
        tx,
        "UPDATE discovery_runs r SET intent = CASE WHEN a.work_key=r.input_id::text || '/refresh'
            THEN 'refresh' ELSE 'complete' END
         FROM assignments a WHERE r.assignment_id=a.id"
    )
    .update()
    .await?;
    query!(
        tx,
        "ALTER TABLE discovery_runs ALTER COLUMN intent SET NOT NULL,
           ADD CHECK (intent IN ('complete','refresh'))"
    )
    .statement()
    .await?;
    query!(tx, "DROP INDEX live_discovery").statement().await?;
    query!(
        tx,
        "CREATE UNIQUE INDEX live_discovery ON discovery_runs(input_id,intent) WHERE coverage IS NULL"
    )
    .statement()
    .await?;
    Ok(())
}
