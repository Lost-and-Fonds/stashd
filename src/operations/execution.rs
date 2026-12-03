use std::time::Duration;

use laravel::db::{self, AnyTransaction, IntoExpr, col, exists, expr, values};
use laravel::{Error, Result};
use laravel_postgres::{self as pg, Function, Insert, ProjectExt, SelectExt, Update, Wait};
use serde::Serialize;

use super::admission::save_demand;
use super::capacity::CapacityReason;
use super::models::{
    Assignment, AssignmentId, AttemptId, AttemptOutcome, AttemptRecord, Demand, DemandId, Document,
    FailureKind, JobType, Pause, Priority, WorkerId,
};
use super::telemetry::{self, Activity, Disposition};
use super::{ATTEMPT_LEASE, TransitionError, lock_assignment, retry_limit, settle_cancellation};

#[derive(Debug)]
pub struct Attempt {
    pub(super) assignment: AssignmentId,
    demand: DemandId,
    pub(super) id: AttemptId,
    job_type: JobType,
    input: Document,
}

pub(crate) async fn custody_offer(
    attempt: &Attempt,
) -> Result<crate::records_and_archives::custody::AttemptKey> {
    let open = Assignment::query()
        .filter(Assignment::id.eq(attempt.assignment))
        .filter(Assignment::ended_at.is_null())
        .filter(Assignment::cancel_requested_at.is_null());
    let leased = AttemptRecord::query()
        .filter(AttemptRecord::id.eq(attempt.id))
        .filter(live_attempt());
    if pg::select([(exists(open) & exists(leased)).into_expr()])?
        .query()?
        .scalar::<bool>()
        .await?
        != Some(true)
    {
        return Err(TransitionError::AuthorityLost.into());
    }
    Ok(crate::records_and_archives::custody::AttemptKey(
        attempt.id.0,
    ))
}

pub(crate) async fn finish_published<T: Serialize>(attempt: &Attempt, result: &T) -> Result<bool> {
    let result = serde_json::to_string(result)?;
    db::transaction(async |tx| {
        lock_assignment(tx, attempt.assignment).await?;
        // A published receipt is independently authoritative. The Attempt's
        // conditional history update is not a second preservation fence.
        let projected = save_publication(attempt.assignment, &result).await?;
        AttemptRecord::query()
            .filter(AttemptRecord::id.eq(attempt.id))
            .filter(AttemptRecord::ended_at.is_null())
            .update_values(values! { ended_at: pg::clock(), outcome: AttemptOutcome::Succeeded })
            .await?;
        Ok(projected)
    })
    .await
}

pub(super) async fn save_publication(assignment: AssignmentId, result: &str) -> Result<bool> {
    let changed = Demand::query().filter(Demand::assignment_id.eq(assignment))
        .filter(Demand::result.is_null()).filter(Demand::cancelled_at.is_null())
        .update_values(values! { finished_at: pg::clock(), result: pg::json_text(Some(result)), error: pg::null() }).await?;
    if changed > 0 {
        Assignment::query()
            .filter(Assignment::id.eq(assignment))
            .update_values(values! {
                ended_at: pg::case(Assignment::ended_at.is_null(), pg::clock(), Assignment::ended_at)?,
                cancel_requested_at: pg::null(),
            })
            .await?;
    }
    Ok(changed > 0)
}

impl Attempt {
    pub fn input(&self) -> &str {
        self.input.0.get()
    }
    pub fn assignment(&self) -> AssignmentId {
        self.assignment
    }
    pub fn job_type(&self) -> &str {
        &self.job_type.0
    }
}

#[derive(db::FromRow)]
struct Candidate {
    assignment: AssignmentId,
    demand: DemandId,
    job_type: JobType,
    input: Document,
}

pub(crate) async fn claim(worker: WorkerId, lease: Duration) -> Result<Option<Attempt>> {
    claim_lane(worker, lease, ClaimLane::Ordinary(&[])).await
}

#[derive(Clone, Copy)]
pub(super) enum ClaimLane<'a> {
    Ordinary(&'a [JobType]),
    Custody(&'a str),
}

pub(super) async fn claim_lane(
    worker: WorkerId,
    lease: Duration,
    lane: ClaimLane<'_>,
) -> Result<Option<Attempt>> {
    match claim_reserved(worker, lease, lane, None, Vec::new, |_| Ok(())).await? {
        Claim::Leased(attempt, (), None) => Ok(Some(attempt)),
        Claim::Leased(..) => unreachable!("unrestricted worker cannot bypass capacity"),
        Claim::Empty => Ok(None),
        Claim::Blocked { .. } => unreachable!("unrestricted worker has no capacity filter"),
    }
}

pub(super) enum Claim<T> {
    Leased(Attempt, T, Option<bool>),
    Empty,
    Blocked {
        routine_turn: bool,
        reason: CapacityReason,
    },
}

pub(super) async fn claim_reserved<T>(
    worker: WorkerId,
    lease: Duration,
    lane: ClaimLane<'_>,
    held_turn: Option<bool>,
    fitting: impl FnOnce() -> Vec<JobType>,
    mut reserve: impl FnMut(&str) -> std::result::Result<T, CapacityReason>,
) -> Result<Claim<T>> {
    let millis = lease_millis(lease)?;
    let claim = db::transaction(async |tx| {
        let reserve_routine = match (lane, held_turn) {
            (ClaimLane::Ordinary(_), Some(turn)) => turn,
            (ClaimLane::Ordinary(_), None) => {
                pg::select([(pg::next_value("operation_claim_turn") % pg::integer(8))
                    .eq(pg::integer(0))
                    .into_expr()])?
                .on(tx)?
                .scalar::<bool>()
                .await?
                    == Some(true)
            }
            // Proof offers are all routine and must not consume an ordinary turn.
            (ClaimLane::Custody(_), _) => false,
        };
        let reserved = if reserve_routine {
            candidate(tx, true, lane, None).await?
        } else {
            None
        };
        let routine_only = reserved.is_some();
        let selected = match reserved {
            Some(selected) => Some(selected),
            None => candidate(tx, false, lane, None).await?,
        };
        let Some(selected) = selected else {
            return Ok(Claim::Empty);
        };
        let (selected, permit, bypass) = match reserve(&selected.job_type.0) {
            Ok(permit) => (selected, permit, None),
            Err(reason) => {
                let blocked = Claim::Blocked {
                    routine_turn: reserve_routine,
                    reason,
                };
                if reason == CapacityReason::ExternalReconciliation {
                    return Ok(blocked);
                }
                let fitting = fitting();
                if fitting.is_empty() {
                    return Ok(blocked);
                }
                // Lock at most one complementary Assignment, using SQL's original ordering.
                let Some(other) = candidate(tx, routine_only, lane, Some(&fitting)).await? else {
                    return Ok(blocked);
                };
                let Ok(permit) = reserve(&other.job_type.0) else {
                    return Ok(blocked);
                };
                let bypassed = other.assignment != selected.assignment;
                (other, permit, bypassed.then_some(reserve_routine))
            }
        };

        // The fresh READ COMMITTED snapshots after selection are intentional.
        AttemptRecord::query()
            .filter(AttemptRecord::demand_id.eq(selected.demand))
            .filter(AttemptRecord::ended_at.is_null())
            .filter(AttemptRecord::lease_until.expr().le(pg::clock()))
            .update_values(values! { ended_at: pg::clock(), outcome: AttemptOutcome::Interrupted })
            .await?;
        let pending_attempt = AttemptRecord::query()
            .filter(AttemptRecord::demand_id.expr().eq(Demand::id))
            .filter(AttemptRecord::ended_at.is_null());
        let source = Demand::query()
            .project((
                Demand::id,
                pg::clock_after_milliseconds(millis),
                expr(worker),
            ))
            .join(
                "assignments",
                Assignment::id.expr().eq(Demand::assignment_id),
            )
            .filter(Demand::id.eq(selected.demand))
            .filter(Demand::finished_at.is_null())
            .filter(Assignment::pause.is_null())
            .filter(Assignment::cancel_requested_at.is_null())
            .filter(Demand::available_at.expr().le(pg::clock()))
            .filter(Demand::retry_failures.expr().lt(retry_limit()))
            .filter(!exists(pending_attempt));
        let id = Insert::<AttemptRecord>::from_select(
            &[
                AttemptRecord::demand_id.name(),
                AttemptRecord::lease_until.name(),
                AttemptRecord::worker_id.name(),
            ],
            &source,
            [AttemptRecord::id],
        )?
        .on(tx)?
        .scalar()
        .await?;
        Ok(match id {
            Some(id) => Claim::Leased(
                Attempt {
                    assignment: selected.assignment,
                    demand: selected.demand,
                    id,
                    job_type: selected.job_type,
                    input: selected.input,
                },
                permit,
                bypass,
            ),
            None => Claim::Empty,
        })
    });
    telemetry::measure(Activity::Claim, claim, |result| match result {
        Ok(Claim::Leased(..)) => Disposition::Accepted,
        Ok(Claim::Empty) => Disposition::NoWork,
        Ok(Claim::Blocked { .. }) => Disposition::Capacity,
        Err(_) => Disposition::Failed,
    })
    .await
}

async fn candidate(
    tx: &mut AnyTransaction<'_>,
    routine_only: bool,
    lane: ClaimLane<'_>,
    fitting: Option<&[JobType]>,
) -> Result<Option<Candidate>> {
    candidates(routine_only, lane, fitting)?
        .no_key_update_of("assignments", Wait::SkipLocked)?
        .on(tx)?
        .select_one_as()
        .await
}

pub(super) async fn next_workload(
    lane: ClaimLane<'_>,
    fitting: Option<&[JobType]>,
) -> Result<Option<telemetry::Workload>> {
    let next = candidates(false, lane, fitting)?.select([Assignment::job_type.expr()]);
    Ok(pg::compile(&next)?
        .query()?
        // Idle wakeups and claim readiness must agree even with a lagging read replica.
        .use_write_connection()
        .scalar::<JobType>()
        .await?
        .map(|job| telemetry::Workload::for_job(&job.0)))
}

fn candidates(
    routine_only: bool,
    lane: ClaimLane<'_>,
    fitting: Option<&[JobType]>,
) -> Result<db::Builder> {
    // Test readiness only after locating the oldest unfinished Demand.
    let oldest = Demand::query()
        .project((
            Demand::id,
            Demand::available_at,
            Demand::input,
            Demand::retry_failures,
        ))
        .filter(Demand::assignment_id.expr().eq(Assignment::id))
        .filter(Demand::finished_at.is_null())
        .order_by(Demand::id.asc())
        .limit(1);
    let predecessor = db::table("assignments as predecessor")
        .filter(col("predecessor.id").eq(Assignment::predecessor))
        .filter(col("predecessor.ended_at").is_null());
    let active = AttemptRecord::query()
        .filter(AttemptRecord::demand_id.expr().eq(col("pending.id")))
        .filter(AttemptRecord::ended_at.is_null())
        .filter(AttemptRecord::lease_until.expr().gt(pg::clock()));
    let candidates = Assignment::query()
        .project((
            Assignment::id.expr().alias("assignment"),
            col("pending.id").alias("demand"),
            Assignment::job_type,
            col("pending.input"),
        ))
        .cross_join(pg::lateral(&oldest, "pending")?)
        .filter(Assignment::ended_at.is_null())
        .filter(match lane {
            ClaimLane::Ordinary(excluded) => {
                let ordinary = Assignment::job_type.ne(JobType(super::custody::JOB.into()));
                if excluded.is_empty() {
                    ordinary
                } else {
                    ordinary & !Assignment::job_type.is_in(excluded.to_vec())
                }
            }
            ClaimLane::Custody(vault) => {
                Assignment::job_type.eq(JobType(super::custody::JOB.into()))
                    & Assignment::work_key.expr().starts_with(format!("{vault}/"))
            }
        })
        .filter(
            !db::Condition::from(expr(routine_only)) | Assignment::priority.eq(Priority::Routine),
        )
        .filter(Assignment::pause.is_null())
        .filter(Assignment::cancel_requested_at.is_null())
        .filter(col("pending.available_at").le(pg::clock()))
        .filter(col("pending.retry_failures").lt(retry_limit()))
        .filter(!exists(predecessor))
        .filter(!exists(active))
        .order_by(Assignment::priority.desc())
        .order_by(Assignment::id.asc())
        .limit(1);
    Ok(if let Some(fitting) = fitting {
        candidates.filter(Assignment::job_type.is_in(fitting.to_vec()))
    } else {
        candidates
    })
}

/// Commit a bounded departmental checkpoint under the Attempt's PostgreSQL fence.
pub(crate) async fn checkpoint<T>(
    attempt: &Attempt,
    change: impl AsyncFnOnce(&mut AnyTransaction<'_>) -> Result<T>,
) -> Result<T> {
    db::transaction(async |tx| {
        if lock_authority(tx, attempt).await? {
            return Err(TransitionError::CancellationPreventsPublication.into());
        }
        let result = change(tx).await?;
        check_authority(tx, attempt).await?;
        Ok(result)
    })
    .await
}

/// Supervise an invocation independently of its callback rate.
pub(crate) async fn wait_for_revocation(attempt: &Attempt) -> Result<()> {
    loop {
        let active = Assignment::query()
            .join("attempts", AttemptRecord::id.expr().eq(attempt.id))
            .filter(Assignment::id.eq(attempt.assignment))
            .project([(Assignment::cancel_requested_at.is_null() & live_attempt()).into_expr()])
            .into_query()
            .scalar::<bool>()
            .await?;
        if active != Some(true) {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

fn live_attempt() -> db::Condition {
    AttemptRecord::ended_at.is_null() & AttemptRecord::lease_until.expr().gt(pg::clock())
}

async fn lock_authority(tx: &mut AnyTransaction<'_>, attempt: &Attempt) -> Result<bool> {
    let locked = lock_assignment(tx, attempt.assignment).await?;
    check_authority(tx, attempt).await?;
    Ok(locked.cancelling)
}

async fn check_authority(tx: &mut AnyTransaction<'_>, attempt: &Attempt) -> Result<()> {
    let active = AttemptRecord::query()
        .filter(AttemptRecord::id.eq(attempt.id))
        .filter(live_attempt());
    let live = pg::select([exists(active).into_expr()])?
        .on(tx)?
        .scalar::<bool>()
        .await?;
    if live != Some(true) {
        return Err(TransitionError::AuthorityLost.into());
    }
    Ok(())
}

pub async fn renew(attempt: &Attempt, lease: Duration) -> Result<()> {
    let millis = lease_millis(lease)?;
    let renewal = db::transaction(async |tx| {
        lock_authority(tx, attempt).await?;
        let changed = AttemptRecord::query()
            .filter(AttemptRecord::id.eq(attempt.id))
            .filter(AttemptRecord::lease_until.expr().gt(pg::clock()))
            .update_values(values! { lease_until: pg::clock_after_milliseconds(millis) })
            .await?;
        if changed != 1 {
            return Err(TransitionError::LeaseExpired.into());
        }
        Ok(())
    });
    telemetry::measure(Activity::Renew, renewal, telemetry::classify).await
}

pub(crate) async fn blocking<T: Send + 'static>(
    attempt: &Attempt,
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    let mut work = laravel::task::spawn_blocking(work);
    loop {
        tokio::select! {
            result = &mut work => return result?,
            _ = tokio::time::sleep(ATTEMPT_LEASE / 3) => {
                if let Err(error) = renew(attempt, ATTEMPT_LEASE).await {
                    // Already-started local I/O cannot be aborted.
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

struct Completion {
    state: AttemptOutcome,
    failure: Option<Failure>,
}

struct Failure {
    kind: FailureKind,
    detail: String,
}

enum TerminalDemand {
    Succeeded { json: String, covered: Option<i64> },
    Failed(String),
}

enum Effect {
    Terminal(TerminalDemand),
    Retry(String),
    Deferred,
    ProviderWait(i64),
    Paused,
}

impl Effect {
    fn from_outcome(outcome: Outcome<impl Serialize>) -> Result<Self> {
        Ok(match outcome {
            Outcome::Succeeded(value) => Self::Terminal(TerminalDemand::Succeeded {
                json: serde_json::to_string(&value)?,
                covered: None,
            }),
            Outcome::VerifiedThrough(value, watermark) => {
                Self::Terminal(TerminalDemand::Succeeded {
                    json: serde_json::to_string(&value)?,
                    covered: Some(i64::from(watermark)),
                })
            }
            Outcome::Failed(detail) => Self::Terminal(TerminalDemand::Failed(detail)),
            Outcome::Retryable(detail) => Self::Retry(detail),
            Outcome::Deferred => Self::Deferred,
            Outcome::ProviderWait(until) => Self::ProviderWait(until),
            Outcome::Paused => Self::Paused,
        })
    }
}

/// Publish the result and the closing fence together.
pub async fn finish(attempt: &Attempt, outcome: Outcome<impl Serialize>) -> Result<()> {
    finish_recorded(attempt, outcome).await.map(|_| ())
}

pub(crate) async fn finish_recorded(
    attempt: &Attempt,
    outcome: Outcome<impl Serialize>,
) -> Result<AttemptOutcome> {
    let effect = Effect::from_outcome(outcome)?;
    db::transaction(async |tx| {
        let assignment = attempt.assignment;
        let locked = lock_assignment(tx, assignment).await?;
        let completion = if locked.cancelling {
            // The unclosed Attempt may acknowledge cleanup after its lease expires.
            if !crate::integration::custody_backed(attempt.job_type()) {
                settle_cancellation(assignment).await?;
            }
            Completion {
                state: AttemptOutcome::Cancelled,
                failure: None,
            }
        } else {
            check_authority(tx, attempt).await?;
            apply_completion(tx, attempt, effect, locked.has_follow_up).await?
        };
        let changed = AttemptRecord::query()
            .filter(AttemptRecord::id.eq(attempt.id))
            .filter(AttemptRecord::ended_at.is_null())
            .filter(
                db::Condition::from(expr(locked.cancelling))
                    | AttemptRecord::lease_until.expr().gt(pg::clock()),
            )
            .update_values(values! {
                ended_at: pg::clock(), outcome: completion.state,
                failure_kind: completion.failure.as_ref().map(|failure| failure.kind),
                failure: completion.failure.as_ref().map(|failure| failure.detail.as_str()),
            })
            .await?;
        if changed != 1 {
            return Err(TransitionError::CloseFenceLost.into());
        }
        Ok(completion.state)
    })
    .await
}

async fn apply_completion(
    tx: &mut AnyTransaction<'_>,
    attempt: &Attempt,
    effect: Effect,
    has_follow_up: bool,
) -> Result<Completion> {
    let demand = || Demand::query().filter(Demand::id.eq(attempt.demand));
    let completion = match effect {
        Effect::Paused => {
            Assignment::query()
                .filter(Assignment::id.eq(attempt.assignment))
                .filter(Assignment::pause.eq(Some(Pause::Requested)))
                .update_values(values! { pause: Pause::Paused })
                .await?;
            Completion {
                state: AttemptOutcome::Paused,
                failure: None,
            }
        }
        Effect::Deferred | Effect::ProviderWait(_) => {
            let (state, blocked_until) = match effect {
                Effect::ProviderWait(until) => (AttemptOutcome::ProviderWait, Some(until)),
                _ => (AttemptOutcome::Deferred, None),
            };
            demand().update_values(values! { available_at: pg::latest_clock_or_unix_milliseconds(1, blocked_until) }).await?;
            Completion {
                state,
                failure: None,
            }
        }
        Effect::Retry(detail) => {
            let exponent = Demand::retry_failures.expr() + pg::integer(1);
            let power = pg::call(
                Function::Named("power"),
                (
                    pg::cast(pg::integer(2), pg::Cast::Double)?,
                    exponent.clone(),
                ),
            )?;
            let delay = power * (expr(1.0_f64) + db::random() * 0.25_f64) * pg::second();
            demand()
                .update_values(
                    values! { retry_failures: exponent, available_at: pg::clock() + delay },
                )
                .await?;
            Completion {
                state: AttemptOutcome::Failed,
                failure: Some(Failure {
                    kind: FailureKind::Retryable,
                    detail,
                }),
            }
        }
        Effect::Terminal(terminal) => {
            let (result, failure, covered) = match terminal {
                TerminalDemand::Succeeded { json, covered } => (Some(json), None, covered),
                TerminalDemand::Failed(error) => (None, Some(error), None),
            };
            demand().update_values(values! {
                finished_at: pg::clock(), result: pg::json_text(result.as_deref()), error: failure.as_deref(),
            }).await?;
            if has_follow_up {
                consume_follow_up(tx, attempt.assignment, covered).await?;
            }
            settle_assignment(tx, attempt.assignment).await?;
            match failure {
                Some(detail) => Completion {
                    state: AttemptOutcome::Failed,
                    failure: Some(Failure {
                        kind: FailureKind::Permanent,
                        detail,
                    }),
                },
                None => Completion {
                    state: AttemptOutcome::Succeeded,
                    failure: None,
                },
            }
        }
    };
    Ok(completion)
}

async fn consume_follow_up(
    tx: &mut AnyTransaction<'_>,
    assignment: AssignmentId,
    covered: Option<i64>,
) -> Result<()> {
    let saved = Update::new()
        .expression(Assignment::follow_up, pg::null())
        .filter(Assignment::id.eq(assignment))
        .returning_case(
            expr(covered).is_null() | Assignment::observed_watermark.expr().gt(covered),
            pg::cast(col("old.follow_up"), pg::Cast::Text)?,
            pg::null(),
        )?
        .on(tx)?
        .scalar::<Option<String>>()
        .await?
        .flatten();
    if let Some(saved) = saved {
        save_demand(tx, assignment, &saved).await?;
    }
    Ok(())
}

async fn settle_assignment(tx: &mut AnyTransaction<'_>, assignment: AssignmentId) -> Result<()> {
    let pending = Demand::query()
        .filter(Demand::assignment_id.eq(assignment))
        .filter(Demand::finished_at.is_null());
    // Table-less SELECT is used as the one-row CTE source.
    let has_work = col("remaining.has_work");
    Update::new()
        .expression(
            Assignment::ended_at,
            pg::case(has_work.clone().into(), pg::null(), pg::clock())?,
        )
        .expression(
            Assignment::pause,
            pg::case(
                has_work.clone().into(),
                pg::text_literal("paused")?,
                pg::null(),
            )?,
        )
        .filter(
            Assignment::id.eq(assignment)
                & (Assignment::pause.eq(Some(Pause::Requested)) | !db::Condition::from(has_work)),
        )
        .from_cte_projection("remaining", [exists(pending).into_expr().alias("has_work")])?
        .on(tx)?
        .update()
        .await?;
    Ok(())
}

fn lease_millis(duration: Duration) -> Result<i64> {
    i64::try_from(duration.as_millis())
        .ok()
        .filter(|millis| *millis > 0 && *millis <= 86_400_000)
        .ok_or_else(|| Error::msg("Duration must be between 1 millisecond and 1 day"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::operations::workers::register_worker;
    use crate::operations::{WorkKey, admit_saved};

    #[tokio::test]
    #[ignore = "requires a disposable migrated PostgreSQL database; use tests/persistence_acceptance.py"]
    async fn conditional_transitions_and_rollback() -> Result<()> {
        let url = std::env::var("DATABASE_URL").expect("disposable PostgreSQL URL");
        crate::configure()
            .with_env("DB_CONNECTION", "postgres")
            .with_env("DATABASE_URL", url)
            .create()
            .scope(async || {
                let key = WorkKey::new("typed-claim-fixture".into())?;
                let input = r#"{"z":1.00,"a":[0,1]}"#;
                let assignment = db::transaction(async |tx| {
                    admit_saved(tx, "fixture.v1", &key, input, Priority::Routine, None).await
                })
                .await?;
                let worker = register_worker().await?;
                let first = claim(worker, Duration::from_secs(30)).await?.unwrap();
                assert_eq!(first.assignment, assignment);
                assert_eq!(first.input(), input);
                assert!(claim(worker, Duration::from_secs(30)).await?.is_none());

                let before = AttemptRecord::query().find(first.id).await?.unwrap();
                renew(&first, Duration::from_secs(60)).await?;
                let renewed = AttemptRecord::query().find(first.id).await?.unwrap();
                assert!(renewed.lease_until > before.lease_until);
                let demand = || Demand::query().filter(Demand::id.eq(first.demand));
                let rolled_back = checkpoint(&first, async |_tx| {
                    demand()
                        .update_values(values! { retry_failures: 3_i32 })
                        .await?;
                    Err::<(), _>(Error::msg("checkpoint fixture rollback"))
                })
                .await
                .unwrap_err();
                assert_eq!(rolled_back.to_string(), "checkpoint fixture rollback");
                assert_eq!(demand().first().await?.unwrap().retry_failures, 0);

                AttemptRecord::query()
                    .filter(AttemptRecord::id.eq(first.id))
                    .update_values(values! { lease_until: pg::clock_after_milliseconds(-1) })
                    .await?;
                let expired = renew(&first, Duration::from_secs(60)).await.unwrap_err();
                assert!(matches!(
                    expired.downcast_ref::<TransitionError>(),
                    Some(TransitionError::AuthorityLost)
                ));
                let second = claim(worker, Duration::from_secs(60)).await?.unwrap();
                assert_ne!(first.id, second.id);
                assert_eq!(first.demand, second.demand);
                assert_eq!(
                    AttemptRecord::query()
                        .find(first.id)
                        .await?
                        .unwrap()
                        .outcome,
                    Some(AttemptOutcome::Interrupted)
                );
                assert!(finish(&first, Outcome::Succeeded("stale")).await.is_err());
                assert!(demand().first().await?.unwrap().finished_at.is_none());
                finish(&second, Outcome::Succeeded("accepted")).await?;
                assert!(
                    finish(&second, Outcome::Succeeded("duplicate"))
                        .await
                        .is_err()
                );
                let finished = demand().first().await?.unwrap();
                assert_eq!(finished.result.unwrap().0.get(), r#""accepted""#);
                let parent = Assignment::query().find(first.assignment).await?.unwrap();
                assert_eq!(parent.demands().get().await?[0].id, first.demand);
                Ok(())
            })
            .await
    }
}
