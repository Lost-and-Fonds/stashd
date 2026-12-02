use std::time::Duration;

use laravel::Error;
use laravel::Result;
use laravel::db::{self, AnyTransaction, query};
use serde::Serialize;
use sha2::{Digest, Sha256};

pub(crate) const ATTEMPT_LEASE: Duration = Duration::from_secs(30);

mod workers;
pub(crate) use workers::{observe_workers, register_worker, stop_worker};

#[derive(Clone, Copy, Debug)]
pub enum Priority {
    Routine = 0,
    Interactive = 1,
}

pub struct WorkKey(String);

impl WorkKey {
    pub fn new(value: String) -> laravel::Result<Self> {
        if value.is_empty() || value.chars().count() > 1024 || value.contains('\0') {
            return Err(Error::msg(
                "Work key must have 1–1024 characters without NUL",
            ));
        }
        Ok(Self(value))
    }
}

/// Departments may save desired state and its execution intent in the same transaction.
pub async fn admit(
    tx: &mut AnyTransaction<'_>,
    job_type: &str,
    work_key: &WorkKey,
    input: &impl Serialize,
    priority: Priority,
) -> laravel::Result<String> {
    let input = serde_json::to_string(input)?;
    admit_saved(tx, job_type, work_key, &input, priority, None).await
}

pub(crate) async fn admit_saved(
    tx: &mut AnyTransaction<'_>,
    job_type: &str,
    work_key: &WorkKey,
    input: &str,
    priority: Priority,
    predecessor: Option<&str>,
) -> laravel::Result<String> {
    let assignment = admit_assignment(tx, job_type, work_key, priority, predecessor).await?;
    save_demand(tx, &assignment, input).await?;
    Ok(assignment)
}

/// Coalesce a department's ordered observation while retaining immutable Demands.
pub(crate) async fn admit_ordered(
    tx: &mut AnyTransaction<'_>,
    job_type: &str,
    work_key: &WorkKey,
    input: &impl Serialize,
    priority: Priority,
    watermark: Option<u32>,
) -> laravel::Result<String> {
    let assignment = admit_assignment(tx, job_type, work_key, priority, None).await?;
    let (observed, existing, cancelling) = query!(
        tx,
        "SELECT observed_watermark, EXISTS (
             SELECT 1 FROM demands WHERE assignment_id=a.id
         ), cancel_requested_at IS NOT NULL FROM assignments a WHERE id={assignment}::text::uuid"
    )
    .select_one_as::<(Option<i64>, bool, bool)>()
    .await?
    .ok_or_else(|| Error::msg("Assignment not found"))?;
    if cancelling {
        return Err(Error::msg("Assignment cancellation is in progress"));
    }
    let watermark = watermark.map(i64::from);
    if !existing {
        save_demand(tx, &assignment, &serde_json::to_string(input)?).await?;
    }
    if watermark > observed {
        let follow_up = existing.then(|| serde_json::to_string(input)).transpose()?;
        query!(
            tx,
            "UPDATE assignments SET observed_watermark={watermark}, follow_up={follow_up}::text::json
             WHERE id={assignment}::text::uuid"
        )
        .update()
        .await?;
    }
    Ok(assignment)
}

async fn admit_assignment(
    tx: &mut AnyTransaction<'_>,
    job_type: &str,
    work_key: &WorkKey,
    priority: Priority,
    predecessor: Option<&str>,
) -> laravel::Result<String> {
    let work_key = &work_key.0;
    let priority = priority as i16;
    query!(
        tx,
        "INSERT INTO assignments (job_type, work_key, priority, predecessor)
         VALUES ({job_type}, {work_key}, {priority}, {predecessor}::text::uuid)
         ON CONFLICT (job_type, work_key) WHERE ended_at IS NULL
         DO UPDATE SET priority = greatest(assignments.priority, excluded.priority)
         RETURNING id::text"
    )
    .scalar::<String>()
    .await?
    .ok_or_else(|| Error::msg("Admission did not return an Assignment"))
}

async fn save_demand(
    tx: &mut AnyTransaction<'_>,
    assignment: &str,
    input: &str,
) -> laravel::Result<()> {
    let observation = format!("{:x}", Sha256::digest(input.as_bytes()));
    let demand = query!(
        tx,
        "INSERT INTO demands (assignment_id, observation, input)
         VALUES ({assignment}::text::uuid, {observation}, {input}::text::json)
         ON CONFLICT (assignment_id, observation) DO UPDATE SET observation = excluded.observation
         WHERE demands.input::text = excluded.input::text
         RETURNING id::text"
    )
    .scalar::<String>()
    .await?;
    if demand.is_none() {
        return Err(Error::msg("Observation already identifies different input"));
    }
    Ok(())
}

pub(crate) async fn promote(
    tx: &mut AnyTransaction<'_>,
    assignment: &str,
    priority: Priority,
) -> laravel::Result<()> {
    let priority = priority as i16;
    query!(
        tx,
        "UPDATE assignments SET priority = {priority}
         WHERE id = {assignment}::text::uuid AND ended_at IS NULL AND priority < {priority}"
    )
    .update()
    .await?;
    Ok(())
}

#[derive(Debug)]
pub struct Attempt {
    assignment: String,
    demand: String,
    id: String,
    job_type: String,
    input: String,
}

impl Attempt {
    pub fn input(&self) -> &str {
        &self.input
    }

    pub fn assignment(&self) -> &str {
        &self.assignment
    }

    pub fn job_type(&self) -> &str {
        &self.job_type
    }
}

pub(crate) async fn claim(worker: &str, lease: Duration) -> Result<Option<Attempt>> {
    let millis = lease_millis(lease)?;
    db::transaction(async |tx| {
        let reserve_routine = query!(tx, "SELECT nextval('operation_claim_turn') % 8 = 0")
            .scalar::<bool>().await? == Some(true);
        let reserved = if reserve_routine {
            candidate(tx, true).await?
        } else {
            None
        };
        let selected = match reserved {
            Some(candidate) => Some(candidate),
            None => candidate(tx, false).await?,
        };
        let Some((assignment, demand, job_type, input)) = selected else {
            return Ok(None);
        };
        // Separate statements use a fresh READ COMMITTED snapshot even if the
        // selection snapshot started just before the previous claimant committed.
        query!(
            tx,
            "UPDATE attempts SET ended_at = clock_timestamp(), outcome = 'interrupted'
             WHERE demand_id = {demand}::text::uuid AND ended_at IS NULL
               AND lease_until <= clock_timestamp()"
        )
        .update()
        .await?;
        let id = query!(
            tx,
            "INSERT INTO attempts (demand_id, lease_until, worker_id)
             SELECT d.id, clock_timestamp() + {millis} * interval '1 millisecond', {worker}::text::uuid
              FROM demands d JOIN assignments a ON a.id = d.assignment_id
              WHERE d.id = {demand}::text::uuid AND d.finished_at IS NULL
                AND a.pause IS NULL
                AND a.cancel_requested_at IS NULL
                AND d.available_at <= clock_timestamp()
                 AND d.retry_failures < operation_retry_limit()
               AND NOT EXISTS (
                   SELECT 1 FROM attempts t WHERE t.demand_id = d.id AND t.ended_at IS NULL
               )
             RETURNING id::text"
        )
        .scalar::<String>()
        .await?;
        Ok(id.map(|id| Attempt {
            assignment,
            demand,
            id,
            job_type,
            input,
        }))
    })
    .await
}

async fn candidate(
    tx: &mut AnyTransaction<'_>,
    routine_only: bool,
) -> Result<Option<(String, String, String, String)>> {
    // The oldest unfinished Demand stays first, including during retry or recovery.
    query!(
        tx,
        "SELECT a.id::text, d.id::text, a.job_type, d.input::text
         FROM assignments a
         CROSS JOIN LATERAL (
             SELECT id, available_at, input, retry_failures FROM demands
             WHERE assignment_id = a.id AND finished_at IS NULL
             ORDER BY id LIMIT 1
         ) d
          WHERE a.ended_at IS NULL
            AND (NOT {routine_only} OR a.priority=0)
            AND a.pause IS NULL
            AND a.cancel_requested_at IS NULL
            AND d.available_at <= clock_timestamp()
            AND d.retry_failures < operation_retry_limit()
            AND NOT EXISTS (
                SELECT 1 FROM assignments p WHERE p.id = a.predecessor AND p.ended_at IS NULL
            )
           AND NOT EXISTS (
               SELECT 1 FROM attempts t WHERE t.demand_id = d.id
                 AND t.ended_at IS NULL AND t.lease_until > clock_timestamp()
           )
         ORDER BY a.priority DESC, a.id
          LIMIT 1 FOR NO KEY UPDATE OF a SKIP LOCKED"
    )
    .select_one_as::<(String, String, String, String)>()
    .await
}

/// Commit a bounded departmental checkpoint under the Attempt's PostgreSQL fence.
pub(crate) async fn checkpoint<T>(
    attempt: &Attempt,
    change: impl AsyncFnOnce(&mut AnyTransaction<'_>) -> laravel::Result<T>,
) -> laravel::Result<T> {
    db::transaction(async |tx| {
        if lock_authority(tx, attempt).await? {
            return Err(Error::msg("Assignment cancellation prohibits publication"));
        }
        let result = change(tx).await?;
        check_authority(tx, attempt).await?;
        Ok(result)
    })
    .await
}

/// Supervise an invocation independently of its callback rate.
pub(crate) async fn wait_for_revocation(attempt: &Attempt) -> laravel::Result<()> {
    let id = &attempt.id;
    let assignment = attempt.assignment();
    loop {
        let active = query!(
            "SELECT a.cancel_requested_at IS NULL AND t.ended_at IS NULL AND t.lease_until>clock_timestamp()
             FROM assignments a JOIN attempts t ON t.id={id}::text::uuid WHERE a.id={assignment}::text::uuid"
        ).scalar::<bool>().await?;
        if active != Some(true) {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// Lock in the same order as claim and admission. Keep the transaction short.
async fn lock_authority(tx: &mut AnyTransaction<'_>, attempt: &Attempt) -> laravel::Result<bool> {
    let (cancelling, _) = lock_assignment(tx, &attempt.assignment).await?;
    check_authority(tx, attempt).await?;
    Ok(cancelling)
}

async fn lock_assignment(
    tx: &mut AnyTransaction<'_>,
    assignment: &str,
) -> laravel::Result<(bool, bool)> {
    query!(
        tx,
        "SELECT cancel_requested_at IS NOT NULL, follow_up IS NOT NULL FROM assignments
         WHERE id = {assignment}::text::uuid FOR NO KEY UPDATE"
    )
    .select_one_as::<(bool, bool)>()
    .await?
    .ok_or_else(|| Error::msg("Assignment not found"))
}

async fn check_authority(tx: &mut AnyTransaction<'_>, attempt: &Attempt) -> laravel::Result<()> {
    let id = &attempt.id;
    let live = query!(
        tx,
        "SELECT EXISTS (
            SELECT 1 FROM attempts WHERE id = {id}::text::uuid AND ended_at IS NULL
              AND lease_until > clock_timestamp()
         )"
    )
    .scalar::<bool>()
    .await?;
    if live != Some(true) {
        return Err(Error::msg("Attempt no longer has publication authority"));
    }
    Ok(())
}

pub async fn renew(attempt: &Attempt, lease: Duration) -> laravel::Result<()> {
    let millis = lease_millis(lease)?;
    let id = &attempt.id;
    db::transaction(async |tx| {
        lock_authority(tx, attempt).await?;
        let changed = query!(
            tx,
            "UPDATE attempts SET lease_until = clock_timestamp() + {millis} * interval '1 millisecond'
             WHERE id = {id}::text::uuid AND lease_until > clock_timestamp()"
        )
        .update()
        .await?;
        if changed != 1 {
            return Err(Error::msg("Attempt lease expired before renewal"));
        }
        Ok(())
    })
    .await
}

pub(crate) async fn blocking<T: Send + 'static>(
    attempt: &Attempt,
    work: impl FnOnce() -> laravel::Result<T> + Send + 'static,
) -> laravel::Result<T> {
    let mut work = laravel::task::spawn_blocking(work);
    loop {
        tokio::select! {
            result = &mut work => return result?,
            _ = tokio::time::sleep(ATTEMPT_LEASE / 3) => {
                if let Err(error) = renew(attempt, ATTEMPT_LEASE).await {
                    // Already-started local I/O cannot be aborted. Wait without
                    // returning any result for the revoked Attempt to accept.
                    let _ = work.await;
                    return Err(error);
                }
            }
        }
    }
}

pub enum Outcome<T> {
    Succeeded(T),
    VerifiedThrough(T, u32),
    Failed(String),
    Retryable(String),
    Deferred,
    ProviderWait(i64),
    Paused,
}

/// Publish the result and the closing fence together. An expired Attempt
/// cannot mark even its own Demand failed, nor can it acknowledge a retry.
pub async fn finish(attempt: &Attempt, outcome: Outcome<impl Serialize>) -> laravel::Result<()> {
    let covered = match &outcome {
        Outcome::VerifiedThrough(_, watermark) => Some(i64::from(*watermark)),
        _ => None,
    };
    let blocked_until = match &outcome {
        Outcome::ProviderWait(until) => Some(*until),
        _ => None,
    };
    let (state, result, failure_kind, failure) = match outcome {
        Outcome::Succeeded(result) | Outcome::VerifiedThrough(result, _) => (
            "succeeded",
            Some(serde_json::to_string(&result)?),
            None,
            None,
        ),
        Outcome::Failed(error) => ("failed", None, Some("permanent"), Some(error)),
        Outcome::Retryable(error) => ("failed", None, Some("retryable"), Some(error)),
        Outcome::Deferred => ("deferred", None, None, None),
        Outcome::ProviderWait(_) => ("provider_wait", None, None, None),
        Outcome::Paused => ("paused", None, None, None),
    };
    let demand = &attempt.demand;
    let assignment = &attempt.assignment;
    let id = &attempt.id;
    db::transaction(async |tx| {
        let (cancelling, has_follow_up) = lock_assignment(tx, assignment).await?;
        if !cancelling {
            check_authority(tx, attempt).await?;
        }
        let state = if cancelling {
            // Cancellation forbids new claims. The same unclosed Attempt may
            // acknowledge its own cleanup even if it took longer than its lease.
            settle_cancellation(tx, assignment).await?;
            "cancelled"
        } else if state == "paused" {
            query!(
                tx, "UPDATE assignments SET pause='paused'
                     WHERE id={assignment}::text::uuid AND pause='requested'"
            ).update().await?;
            state
        } else if matches!(state, "deferred" | "provider_wait") {
            query!(
                tx,
                "UPDATE demands SET available_at=greatest(clock_timestamp() + interval '1 second',
                      to_timestamp({blocked_until}::bigint / 1000.0))
                 WHERE id={demand}::text::uuid"
            ).update().await?;
            state
        } else if failure_kind == Some("retryable") {
            query!(
                tx,
                "UPDATE demands SET retry_failures = retry_failures + 1,
                     available_at = clock_timestamp() + power(2.0::float8, retry_failures + 1)
                                    * (1.0 + random() * 0.25) * interval '1 second'
                 WHERE id = {demand}::text::uuid"
            )
            .update()
            .await?;
            state
        } else {
            query!(
                tx,
                "UPDATE demands SET finished_at = clock_timestamp(), result = {result}::text::json, error = {failure}
                 WHERE id = {demand}::text::uuid"
            )
            .update()
            .await?;
            if has_follow_up {
                let follow_up = query!(
                    tx,
                    "UPDATE assignments SET follow_up=NULL
                     WHERE id={assignment}::text::uuid
                     RETURNING CASE WHEN {covered}::bigint IS NULL OR observed_watermark > {covered}
                                    THEN old.follow_up::text END"
                ).scalar::<Option<String>>().await?.flatten();
                if let Some(follow_up) = follow_up {
                    save_demand(tx, assignment, &follow_up).await?;
                }
            }
            query!(
                tx,
                "WITH remaining AS (
                    SELECT EXISTS (SELECT 1 FROM demands
                        WHERE assignment_id={assignment}::text::uuid AND finished_at IS NULL) AS has_work
                 )
                 UPDATE assignments SET ended_at = CASE WHEN remaining.has_work THEN NULL ELSE clock_timestamp() END,
                     pause = CASE WHEN remaining.has_work THEN 'paused' ELSE NULL END
                 FROM remaining WHERE id={assignment}::text::uuid AND (pause='requested' OR NOT remaining.has_work)"
            )
            .update()
            .await?;
            state
        };
        let (failure_kind, failure) = if state == "cancelled" { (None, None) } else { (failure_kind, failure) };
        let changed = query!(
            tx,
            "UPDATE attempts SET ended_at = clock_timestamp(), outcome = {state},
                 failure_kind = {failure_kind}, failure = {failure}
             WHERE id = {id}::text::uuid AND ended_at IS NULL
               AND ({cancelling} OR lease_until > clock_timestamp())"
        )
        .update()
        .await?;
        if changed != 1 {
            return Err(Error::msg("Attempt lost publication authority before closing"));
        }
        Ok(())
    })
    .await
}

pub(crate) async fn pause(
    assignment: &str,
    supports_active_pause: impl FnOnce(&str) -> bool,
) -> laravel::Result<()> {
    db::transaction(async |tx| {
        lock_assignment(tx, assignment).await?;
        let (kind, active_attempt) = query!(
            tx,
            "SELECT a.job_type, EXISTS(
                SELECT 1 FROM demands d JOIN attempts t ON t.demand_id=d.id
                WHERE d.assignment_id=a.id AND t.ended_at IS NULL
             ) FROM assignments a WHERE a.id={assignment}::text::uuid AND a.ended_at IS NULL
                  AND a.cancel_requested_at IS NULL"
        )
        .select_one_as::<(String, bool)>()
        .await?
        .ok_or_else(|| Error::msg("Assignment has already ended"))?;
        if active_attempt && !supports_active_pause(&kind) {
            return Err(Error::msg(
                "The active Attempt does not support a safe pause",
            ));
        }
        let state = if active_attempt {
            "requested"
        } else {
            "paused"
        };
        query!(
            tx,
            "UPDATE assignments SET pause={state} WHERE id={assignment}::text::uuid"
        )
        .update()
        .await?;
        Ok(())
    })
    .await
}

pub(crate) async fn pause_requested(attempt: &Attempt) -> laravel::Result<bool> {
    let assignment = attempt.assignment();
    Ok(query!(
        "SELECT pause IS NOT DISTINCT FROM 'requested' FROM assignments WHERE id={assignment}::text::uuid"
    ).scalar::<bool>().await? == Some(true))
}

pub(crate) async fn resume(assignment: &str) -> laravel::Result<()> {
    let changed = query!(
        "UPDATE assignments SET pause=NULL
         WHERE id={assignment}::text::uuid AND ended_at IS NULL AND pause IS NOT NULL
           AND cancel_requested_at IS NULL"
    )
    .update()
    .await?;
    if changed != 1 {
        return Err(Error::msg("Assignment has no pending or achieved pause"));
    }
    Ok(())
}

pub(crate) async fn cancel(
    assignment: &str,
    abandon: impl AsyncFnOnce(&mut AnyTransaction<'_>, &str) -> laravel::Result<()>,
) -> laravel::Result<()> {
    db::transaction(async |tx| {
        let (cancelling, _) = lock_assignment(tx, assignment).await?;
        if cancelling {
            return Ok(());
        }
        let (kind, in_flight) = query!(
            tx, "SELECT a.job_type, EXISTS (
                    SELECT 1 FROM demands d JOIN attempts t ON t.demand_id=d.id
                    WHERE d.assignment_id=a.id AND t.ended_at IS NULL
                 ) FROM assignments a WHERE a.id={assignment}::text::uuid AND a.ended_at IS NULL"
        ).select_one_as::<(String, bool)>().await?
            .ok_or_else(|| Error::msg("Assignment has already ended"))?;
        abandon(tx, &kind).await?;
        query!(tx,
            "UPDATE assignments SET cancel_requested_at=clock_timestamp(), pause=NULL WHERE id={assignment}::text::uuid"
        ).update().await?;
        if !in_flight {
            settle_cancellation(tx, assignment).await?;
        }
        Ok(())
    }).await
}

async fn settle_cancellation(tx: &mut AnyTransaction<'_>, assignment: &str) -> laravel::Result<()> {
    query!(
        tx,
        "UPDATE demands SET finished_at=statement_timestamp(), cancelled_at=statement_timestamp()
         WHERE assignment_id={assignment}::text::uuid AND finished_at IS NULL"
    )
    .update()
    .await?;
    query!(
        tx,
            "UPDATE assignments SET ended_at=statement_timestamp(), cancelled_at=statement_timestamp(), follow_up=NULL
         WHERE id={assignment}::text::uuid"
    )
    .update()
    .await?;
    Ok(())
}

pub(crate) async fn retry(assignment: &str) -> laravel::Result<()> {
    db::transaction(async |tx| {
        let (cancelling, _) = lock_assignment(tx, assignment).await?;
        if cancelling {
            return Err(Error::msg("Assignment cancellation is already requested"));
        }
        let changed = query!(
            tx,
            "UPDATE demands SET retry_failures = 0, available_at = clock_timestamp()
             WHERE assignment_id = {assignment}::text::uuid AND finished_at IS NULL
                AND retry_failures >= operation_retry_limit()"
        )
        .update()
        .await?;
        if changed != 1 {
            return Err(Error::msg("Assignment is not awaiting a manual retry"));
        }
        promote(tx, assignment, Priority::Interactive).await
    })
    .await
}

fn lease_millis(duration: Duration) -> laravel::Result<i64> {
    i64::try_from(duration.as_millis())
        .ok()
        .filter(|millis| *millis > 0 && *millis <= 86_400_000)
        .ok_or_else(|| Error::msg("Duration must be between 1 millisecond and 1 day"))
}
