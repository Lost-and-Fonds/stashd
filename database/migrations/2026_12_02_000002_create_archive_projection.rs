use laravel::db::{AnyTransaction, query};

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    query!(
        tx,
        "CREATE TABLE archive_items (
            vault_id text NOT NULL, object_id text NOT NULL, version text NOT NULL,
            uri text NOT NULL, metadata json NOT NULL,
            PRIMARY KEY (vault_id, object_id, version)
        )"
    )
    .statement()
    .await?;
    query!(
        tx,
        "CREATE TABLE archive_pins (
            vault_id text NOT NULL, item_id text NOT NULL, item_version text NOT NULL,
            asset_id text NOT NULL, asset_version text NOT NULL,
            PRIMARY KEY (vault_id, item_id, item_version, asset_id),
            FOREIGN KEY (vault_id, item_id, item_version)
                REFERENCES archive_items(vault_id, object_id, version) ON DELETE CASCADE
        )"
    )
    .statement()
    .await?;
    query!(
        tx,
        "CREATE TABLE archive_incidents (
            vault_id text NOT NULL, path text NOT NULL, object_id text,
            item_version text, dependency_id text, dependency_version text, reason text NOT NULL,
            PRIMARY KEY (vault_id, path)
        )"
    )
    .statement()
    .await?;
    Ok(())
}
