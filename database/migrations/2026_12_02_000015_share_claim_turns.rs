use laravel::db::{AnyTransaction, query};

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    query!(tx, "CREATE SEQUENCE operation_claim_turn")
        .statement().await?;
    Ok(())
}
