use laravel::db::{AnyTransaction, query};

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    query!(
        tx,
        "CREATE TABLE workers (
            id uuid PRIMARY KEY DEFAULT uuidv7(),
            pid_namespace text NOT NULL, pid int NOT NULL CHECK (pid > 0),
            start_ticks bigint NOT NULL CHECK (start_ticks >= 0),
            started_at timestamptz NOT NULL DEFAULT clock_timestamp(),
            stopped_at timestamptz
        )"
    ).statement().await?;
    query!(tx, "CREATE INDEX unclosed_workers ON workers (id) WHERE stopped_at IS NULL")
        .statement().await?;
    query!(tx, "ALTER TABLE attempts ADD COLUMN worker_id uuid REFERENCES workers(id)")
        .statement().await?;
    query!(tx, "CREATE INDEX attempts_by_demand ON attempts (demand_id,id DESC)")
        .statement().await?;
    query!(tx, "CREATE FUNCTION operation_retry_limit() RETURNS integer IMMUTABLE LANGUAGE sql AS 'SELECT 4'")
        .statement().await?;
    query!(
        tx,
        "CREATE VIEW operation_assignment_states AS
         SELECT a.id, CASE
             WHEN a.cancelled_at IS NOT NULL THEN 'cancelled'
             WHEN a.cancel_requested_at IS NOT NULL THEN 'cancelling'
             WHEN a.ended_at IS NOT NULL AND EXISTS (
                 SELECT 1 FROM demands WHERE assignment_id=a.id AND error IS NOT NULL
             ) THEN 'failed'
             WHEN a.ended_at IS NOT NULL THEN 'completed'
             WHEN a.pause='requested' THEN 'pausing'
             WHEN a.pause='paused' THEN 'paused'
             WHEN EXISTS (
                 SELECT 1 FROM assignments p WHERE p.id=a.predecessor AND p.ended_at IS NULL
             ) THEN 'blocked'
             WHEN EXISTS (
                 SELECT 1 FROM attempts t WHERE t.demand_id=pending.id AND t.ended_at IS NULL
                   AND t.lease_until>statement_timestamp()
             ) THEN 'running'
             WHEN pending.retry_failures>=operation_retry_limit() THEN 'needs_attention'
             WHEN pending.available_at>statement_timestamp() AND pending.last_outcome='deferred' THEN 'waiting_capacity'
             WHEN pending.available_at>statement_timestamp() AND pending.last_outcome='provider_wait' THEN 'waiting_provider'
             WHEN pending.available_at>statement_timestamp() THEN 'retry_delayed'
             ELSE 'queued' END AS phase
         FROM assignments a LEFT JOIN LATERAL (
             SELECT d.id, d.retry_failures, d.available_at, (
                 SELECT outcome FROM attempts t WHERE t.demand_id=d.id ORDER BY id DESC LIMIT 1
             ) last_outcome FROM demands d WHERE d.assignment_id=a.id AND d.finished_at IS NULL
             ORDER BY d.id LIMIT 1
         ) pending ON true"
    ).statement().await?;
    Ok(())
}
