use laravel::db::{AnyTransaction, query};

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    query!(
        tx,
        "CREATE TABLE broadcasts (
            id uuid PRIMARY KEY DEFAULT uuidv7(), root text NOT NULL UNIQUE
        )"
    )
    .statement()
    .await?;
    query!(tx,
        "CREATE TABLE broadcast_selections (
            id uuid PRIMARY KEY DEFAULT uuidv7(), broadcast_id uuid NOT NULL REFERENCES broadcasts(id),
            vault_id text NOT NULL, assignment_id uuid REFERENCES assignments(id)
        )"
    ).statement().await?;
    query!(
        tx,
        "CREATE TABLE broadcast_entries (
            selection_id uuid NOT NULL REFERENCES broadcast_selections(id),
            item_id text NOT NULL, item_version text NOT NULL,
            PRIMARY KEY(selection_id,item_id),
            asset_id text, asset_version text, path text,
            report json
        )"
    )
    .statement()
    .await?;
    query!(
        tx,
        "CREATE TABLE broadcast_names (
            selection_id uuid NOT NULL REFERENCES broadcast_selections(id),
            folded text NOT NULL, path text NOT NULL, directory boolean NOT NULL,
            PRIMARY KEY(selection_id,folded)
        )"
    )
    .statement()
    .await?;
    Ok(())
}
