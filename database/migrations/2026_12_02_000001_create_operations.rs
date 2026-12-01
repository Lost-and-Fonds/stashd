use laravel::db::{AnyTransaction, query};

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    query!(
        tx,
        "CREATE TABLE assignments (
            id uuid PRIMARY KEY DEFAULT uuidv7(),
            job_type text NOT NULL,
            work_key text NOT NULL,
            priority smallint NOT NULL CHECK (priority IN (0, 1)),
            admitted_at timestamptz NOT NULL DEFAULT clock_timestamp(),
            ended_at timestamptz
        )"
    )
    .statement()
    .await?;
    query!(
        tx,
        "CREATE UNIQUE INDEX active_work ON assignments (job_type, work_key) WHERE ended_at IS NULL"
    )
    .statement()
    .await?;
    query!(tx, "CREATE INDEX runnable_work ON assignments (job_type, priority DESC, id) WHERE ended_at IS NULL")
        .statement().await?;
    query!(
        tx,
        "CREATE TABLE demands (
            id uuid PRIMARY KEY DEFAULT uuidv7(),
            assignment_id uuid NOT NULL REFERENCES assignments (id),
            observation text NOT NULL,
            input json NOT NULL,
            available_at timestamptz NOT NULL DEFAULT clock_timestamp(),
            finished_at timestamptz,
            result json,
            error text,
            CHECK (
                (finished_at IS NULL AND result IS NULL AND error IS NULL)
                OR (finished_at IS NOT NULL AND ((result IS NOT NULL) <> (error IS NOT NULL)))
            ),
            UNIQUE (assignment_id, observation)
        )"
    )
    .statement()
    .await?;
    query!(
        tx,
        "CREATE INDEX pending_demands ON demands (assignment_id, id) WHERE finished_at IS NULL"
    )
    .statement()
    .await?;
    query!(
        tx,
        "CREATE TABLE attempts (
            id uuid PRIMARY KEY DEFAULT uuidv7(),
            demand_id uuid NOT NULL REFERENCES demands (id),
            started_at timestamptz NOT NULL DEFAULT clock_timestamp(),
            lease_until timestamptz NOT NULL,
            ended_at timestamptz,
            outcome text CHECK (outcome IN ('succeeded', 'interrupted', 'failed')),
            CHECK ((ended_at IS NULL) = (outcome IS NULL))
        )"
    )
    .statement()
    .await?;
    query!(
        tx,
        "CREATE UNIQUE INDEX live_attempt ON attempts (demand_id) WHERE ended_at IS NULL"
    )
    .statement()
    .await?;
    Ok(())
}
