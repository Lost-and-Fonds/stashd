use laravel::db::{AnyTransaction, query};

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    query!(tx, "ALTER TABLE inputs ALTER COLUMN root DROP NOT NULL")
        .statement()
        .await?;
    query!(tx,
        "ALTER TABLE inputs ADD CHECK (
            (component = 'filesystem' AND root IS NOT NULL) OR (component = 'external' AND root IS NULL)
        )"
    ).statement().await?;
    query!(
        tx,
        "CREATE TABLE external_input_pins (
            input_id uuid PRIMARY KEY REFERENCES inputs(id),
            plugin text NOT NULL, revision text NOT NULL, component text NOT NULL,
            resolved text NOT NULL, resolved_key bytea NOT NULL, refresh_state text,
            UNIQUE (plugin, revision, component, resolved_key)
        )"
    )
    .statement()
    .await?;
    Ok(())
}
