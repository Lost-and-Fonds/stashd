use std::fmt;
use std::time::Duration;

use laravel::db::{self, AnyTransaction, IntoExpr, exists, values};
use laravel::{Error, Result};
use laravel_postgres::{self as pg, ProjectExt, SelectExt, Wait};
use serde::{Deserialize, Serialize};

mod admission;
pub(crate) mod capacity;
pub(crate) mod custody;
mod execution;
pub(crate) mod host;
pub(crate) mod models;
mod operating_points;
mod status;
pub(crate) mod supervisor;
pub mod telemetry;
mod workers;

pub use admission::admit;
pub(crate) use admission::{admit_ordered, admit_saved, promote_assignment};
pub(crate) use execution::finish_recorded;
pub use execution::{Attempt, Outcome, finish, renew};
pub(crate) use execution::{blocking, checkpoint, claim, wait_for_revocation};
pub(crate) use execution::{custody_offer, finish_published};
pub(crate) use models::WorkerId;
use models::{Assignment, AttemptRecord, Demand, JobType, Pause};
pub use models::{AssignmentId, Priority};
pub(crate) use status::{Phase, assignment_status, ledger, summary};
pub(crate) use workers::{register_worker, stop_worker};

pub(crate) const ATTEMPT_LEASE: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, Serialize, Deserialize, laravel::Newtype)]
#[serde(transparent)]
pub struct WorkKey(String);

impl WorkKey {
    pub fn new(value: String) -> Result<Self> {
        if value.is_empty() || value.chars().count() > 1024 || value.contains('\0') {
            return Err(Error::msg(
                "Work key must have 1–1024 characters without NUL",
            ));
        }
        Ok(Self(value))
    }
}

#[derive(Clone, Copy, Debug)]
enum TransitionError {
    AssignmentMissing,
    AssignmentEnded,
    CancellationInProgress,
    CancellationRequested,
    CancellationPreventsPublication,
    UnsupportedActivePause,
    NoPause,
    NotAwaitingRetry,
    AuthorityLost,
    LeaseExpired,
    CloseFenceLost,
    ObservationConflict,
}

impl fmt::Display for TransitionError {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output.write_str(match self {
            Self::AssignmentMissing => "Assignment not found",
            Self::AssignmentEnded => "Assignment has already ended",
            Self::CancellationInProgress => "Assignment cancellation is in progress",
            Self::CancellationRequested => "Assignment cancellation is already requested",
            Self::CancellationPreventsPublication => {
                "Assignment cancellation prohibits publication"
            }
            Self::UnsupportedActivePause => "The active Attempt does not support a safe pause",
            Self::NoPause => "Assignment has no pending or achieved pause",
            Self::NotAwaitingRetry => "Assignment is not awaiting a manual retry",
            Self::AuthorityLost => "Attempt no longer has publication authority",
            Self::LeaseExpired => "Attempt lease expired before renewal",
            Self::CloseFenceLost => "Attempt lost publication authority before closing",
            Self::ObservationConflict => "Observation already identifies different input",
        })
    }
}

impl std::error::Error for TransitionError {}

#[derive(db::FromRow)]
struct LockedAssignment {
    cancelling: bool,
    has_follow_up: bool,
}

async fn lock_assignment(
    tx: &mut AnyTransaction<'_>,
    assignment: AssignmentId,
) -> Result<LockedAssignment> {
    Assignment::query()
        .project((
            Assignment::cancel_requested_at
                .is_not_null()
                .into_expr()
                .alias("cancelling"),
            Assignment::follow_up
                .is_not_null()
                .into_expr()
                .alias("has_follow_up"),
        ))
        .filter(Assignment::id.eq(assignment))
        .no_key_update_of("assignments", Wait::Block)?
        .on(tx)?
        .select_one_as()
        .await?
        .ok_or_else(|| TransitionError::AssignmentMissing.into())
}

#[derive(db::FromRow)]
struct ActiveAssignment {
    job_type: JobType,
    in_flight: bool,
}

async fn active_assignment(
    assignment: AssignmentId,
    require_not_cancelling: bool,
) -> Result<ActiveAssignment> {
    let in_flight = Demand::query()
        .project([Demand::id])
        .join("attempts", AttemptRecord::demand_id.expr().eq(Demand::id))
        .filter(Demand::assignment_id.expr().eq(Assignment::id))
        .filter(AttemptRecord::ended_at.is_null());
    Assignment::query()
        .filter(Assignment::id.eq(assignment))
        .filter(Assignment::ended_at.is_null())
        .when(require_not_cancelling, |q| {
            q.filter(Assignment::cancel_requested_at.is_null())
        })
        .project((
            Assignment::job_type,
            exists(in_flight).into_expr().alias("in_flight"),
        ))
        .into_query()
        .select_one_as()
        .await?
        .ok_or_else(|| TransitionError::AssignmentEnded.into())
}

pub(crate) async fn pause(
    assignment: AssignmentId,
    supports_active_pause: impl FnOnce(&str) -> bool,
) -> Result<()> {
    db::transaction(async |tx| {
        lock_assignment(tx, assignment).await?;
        let active = active_assignment(assignment, true).await?;
        if active.in_flight && !supports_active_pause(&active.job_type.0) {
            return Err(TransitionError::UnsupportedActivePause.into());
        }
        let pause = if active.in_flight {
            Pause::Requested
        } else {
            Pause::Paused
        };
        Assignment::query()
            .filter(Assignment::id.eq(assignment))
            .update_values(values! { pause: pause })
            .await?;
        Ok(())
    })
    .await
}

pub(crate) async fn pause_requested(attempt: &Attempt) -> Result<bool> {
    let pause = Assignment::query()
        .filter(Assignment::id.eq(attempt.assignment))
        .project([Assignment::pause])
        .into_query()
        .scalar::<Option<Pause>>()
        .await?;
    Ok(pause == Some(Some(Pause::Requested)))
}

pub(crate) async fn resume(assignment: AssignmentId) -> Result<()> {
    let changed = Assignment::query()
        .filter(Assignment::id.eq(assignment))
        .filter(Assignment::ended_at.is_null())
        .filter(Assignment::pause.is_not_null())
        .filter(Assignment::cancel_requested_at.is_null())
        .update_values(values! { pause: Option::<Pause>::None })
        .await?;
    if changed != 1 {
        return Err(TransitionError::NoPause.into());
    }
    Ok(())
}

pub(crate) async fn cancel(
    assignment: AssignmentId,
    abandon: impl AsyncFnOnce(&mut AnyTransaction<'_>, &str) -> Result<()>,
) -> Result<()> {
    db::transaction(async |tx| {
        if lock_assignment(tx, assignment).await?.cancelling {
            return Ok(());
        }
        let active = active_assignment(assignment, false).await?;
        abandon(tx, &active.job_type.0).await?;
        Assignment::query()
            .filter(Assignment::id.eq(assignment))
            .update_values(values! {
                cancel_requested_at: pg::clock(), pause: Option::<Pause>::None,
            })
            .await?;
        if !active.in_flight {
            settle_cancellation(assignment).await?;
        }
        Ok(())
    })
    .await
}

async fn settle_cancellation(assignment: AssignmentId) -> Result<()> {
    Demand::query()
        .filter(Demand::assignment_id.eq(assignment))
        .filter(Demand::finished_at.is_null())
        .update_values(
            values! { finished_at: pg::statement_clock(), cancelled_at: pg::statement_clock() },
        )
        .await?;
    Assignment::query().filter(Assignment::id.eq(assignment))
        .update_values(values! { ended_at: pg::statement_clock(), cancelled_at: pg::statement_clock(), follow_up: pg::null() })
        .await?;
    Ok(())
}

pub(crate) async fn request_custody_stop(assignment: AssignmentId) -> Result<()> {
    db::transaction(async |tx| {
        lock_assignment(tx, assignment).await?;
        Assignment::query()
            .filter(Assignment::id.eq(assignment))
            .filter(Assignment::cancel_requested_at.is_null())
            .filter(!laravel::db::exists(
                Demand::query()
                    .filter(Demand::assignment_id.eq(assignment))
                    .filter(Demand::result.is_not_null()),
            ))
            .update_values(
                values! { cancel_requested_at: pg::clock(), pause: Option::<Pause>::None },
            )
            .await?;
        Ok(())
    })
    .await
}

pub(crate) async fn custody_stop_requested(assignment: AssignmentId) -> Result<bool> {
    Assignment::query()
        .filter(Assignment::id.eq(assignment))
        .filter(Assignment::cancel_requested_at.is_not_null())
        .exists()
        .await
}

pub(crate) async fn record_custody_stop(assignment: AssignmentId) -> Result<()> {
    db::transaction(async |tx| {
        lock_assignment(tx, assignment).await?;
        if Assignment::query()
            .filter(Assignment::id.eq(assignment))
            .filter(Assignment::cancelled_at.is_not_null())
            .exists()
            .await?
        {
            return Ok(());
        }
        // Stop is authoritative; any still-running Attempt closes separately.
        Assignment::query().filter(Assignment::id.eq(assignment))
            .filter(Assignment::cancel_requested_at.is_null())
            .update_values(values! { cancel_requested_at: pg::clock(), pause: Option::<Pause>::None })
            .await?;
        Demand::query().filter(Demand::assignment_id.eq(assignment))
            .filter(Demand::error.is_not_null())
            .update_values(values! {
                finished_at: pg::statement_clock(), cancelled_at: pg::statement_clock(), error: pg::null(),
            }).await?;
        settle_cancellation(assignment).await
    })
    .await?;
    custody::observe_teardown(assignment, true).await
}

pub(crate) async fn reconcile_publication(
    assignment: AssignmentId,
    result: &impl Serialize,
) -> Result<()> {
    let result = serde_json::to_string(result)?;
    db::transaction(async |tx| {
        lock_assignment(tx, assignment).await?;
        execution::save_publication(assignment, &result)
            .await
            .map(|_| ())
    })
    .await?;
    custody::observe_teardown(assignment, false).await
}

pub(crate) async fn retry(assignment: AssignmentId) -> Result<()> {
    db::transaction(async |tx| {
        if lock_assignment(tx, assignment).await?.cancelling {
            return Err(TransitionError::CancellationRequested.into());
        }
        let changed = Demand::query()
            .filter(Demand::assignment_id.eq(assignment))
            .filter(Demand::finished_at.is_null())
            .filter(Demand::retry_failures.expr().ge(retry_limit()))
            .update_values(values! { retry_failures: 0_i32, available_at: pg::clock() })
            .await?;
        if changed != 1 {
            return Err(TransitionError::NotAwaitingRetry.into());
        }
        admission::promote_assignment(tx, assignment, Priority::Interactive).await
    })
    .await
}

fn retry_limit() -> db::Expr {
    pg::function("operation_retry_limit")
}
