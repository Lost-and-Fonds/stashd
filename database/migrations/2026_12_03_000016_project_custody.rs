use laravel::db::{AnyTransaction, query};

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    query!(
        tx,
        "CREATE TABLE custody_projections (
            assignment_id uuid PRIMARY KEY REFERENCES assignments(id),
            sequence bigint NOT NULL CHECK (sequence > 0),
            epoch bigint NOT NULL CHECK (epoch >= 0 AND epoch <= sequence),
            latest_attempt uuid REFERENCES attempts(id),
            accepted_components bigint NOT NULL CHECK (accepted_components >= 0),
            watermark bigint NOT NULL CHECK (watermark >= 0 AND watermark <= sequence),
            stopped boolean NOT NULL,
            settlement json,
            CHECK ((latest_attempt IS NULL) = (epoch = 0)),
            CHECK (NOT stopped OR settlement IS NULL)
        )"
    )
    .statement()
    .await?;
    Ok(())
}
