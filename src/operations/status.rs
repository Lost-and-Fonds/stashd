use std::collections::BTreeMap;

use laravel::db::{self, IntoExpr, Json, col};
use laravel::{Error, Result};
use laravel_postgres::{self as pg, Function, ProjectExt};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use super::models::{
    Assignment, AssignmentId, AttemptId, AttemptRecord, Demand, DemandId, FailureKind, JobType,
    Priority, WorkerId,
};
use super::workers::{ProcessSummary, observe_workers};
use super::{TransitionError, WorkKey};

#[derive(
    Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord, laravel::Enum,
)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Cancelled,
    Cancelling,
    Failed,
    Completed,
    Pausing,
    Paused,
    Blocked,
    Running,
    NeedsAttention,
    WaitingCapacity,
    WaitingProvider,
    RetryDelayed,
    Queued,
}

// These timestamps are projected through PostgreSQL's JSON encoder to retain
// exactly the same formatting at the CLI boundary.
#[derive(Deserialize, Serialize)]
pub(crate) struct AssignmentStatus {
    assignment_id: AssignmentId,
    priority: Priority,
    work_key: WorkKey,
    job_type: JobType,
    state: Phase,
    predecessor: Option<AssignmentId>,
    cancel_requested_at: Option<String>,
    cancelled_at: Option<String>,
    follow_up_watermark: Option<i64>,
    demands: Option<Vec<DemandStatus>>,
}

#[derive(Deserialize, Serialize)]
struct DemandStatus {
    id: DemandId,
    result: Option<Box<RawValue>>,
    error: Option<String>,
    cancelled_at: Option<String>,
    retry_failures: i32,
    available_at: String,
    attempts: i64,
    open_attempt: Option<OpenAttempt>,
    last_failure: Option<LastFailure>,
}

#[derive(Deserialize, Serialize)]
struct OpenAttempt {
    id: AttemptId,
    worker_id: Option<WorkerId>,
    started_at: String,
    lease_until: String,
}

#[derive(Deserialize, Serialize)]
struct LastFailure {
    kind: FailureKind,
    message: String,
    ended_at: String,
}

pub(crate) async fn assignment_status(assignment: AssignmentId) -> Result<AssignmentStatus> {
    let attempts = || AttemptRecord::query().filter(AttemptRecord::demand_id.expr().eq(Demand::id));
    let open_attempt = attempts()
        .filter(AttemptRecord::ended_at.is_null())
        .project([pg::json_object([
            ("id", AttemptRecord::id.expr()),
            ("worker_id", AttemptRecord::worker_id.expr()),
            ("started_at", AttemptRecord::started_at.expr()),
            ("lease_until", AttemptRecord::lease_until.expr()),
        ])?]);
    let last_failure = attempts()
        .filter(AttemptRecord::failure_kind.is_not_null())
        .order_by(AttemptRecord::id.desc())
        .limit(1)
        .project([pg::json_object([
            ("kind", AttemptRecord::failure_kind.expr()),
            ("message", AttemptRecord::failure.expr()),
            ("ended_at", AttemptRecord::ended_at.expr()),
        ])?]);
    let demand = pg::json_object([
        ("id", Demand::id.expr()),
        ("result", Demand::result.expr()),
        ("error", Demand::error.expr()),
        ("cancelled_at", Demand::cancelled_at.expr()),
        ("retry_failures", Demand::retry_failures.expr()),
        ("available_at", Demand::available_at.expr()),
        (
            "attempts",
            attempts().project([col("*").count()]).into_expr(),
        ),
        ("open_attempt", open_attempt.into_expr()),
        ("last_failure", last_failure.into_expr()),
    ])?;
    let demands = Demand::query()
        .filter(Demand::assignment_id.expr().eq(Assignment::id))
        .project([pg::json_agg(demand, "demands.id")?]);
    let watermark = pg::case(
        Assignment::follow_up.is_not_null(),
        Assignment::observed_watermark,
        pg::null(),
    )?;
    let projection = pg::json_object([
        ("assignment_id", Assignment::id.expr()),
        ("priority", Assignment::priority.expr()),
        ("work_key", Assignment::work_key.expr()),
        ("job_type", Assignment::job_type.expr()),
        ("state", col("operation_assignment_states.phase")),
        ("predecessor", Assignment::predecessor.expr()),
        (
            "cancel_requested_at",
            Assignment::cancel_requested_at.expr(),
        ),
        ("cancelled_at", Assignment::cancelled_at.expr()),
        ("follow_up_watermark", watermark),
        ("demands", demands.into_expr()),
    ])?;
    let status = Assignment::query()
        .join(
            "operation_assignment_states",
            col("operation_assignment_states.id").eq(Assignment::id),
        )
        .filter(Assignment::id.eq(assignment))
        .project([projection])
        .into_query()
        .scalar::<Json<AssignmentStatus>>()
        .await?
        .ok_or(TransitionError::AssignmentMissing)?;
    Ok(status.0)
}

#[derive(db::FromRow)]
struct LedgerSummary {
    assignments: Json<BTreeMap<Phase, i64>>,
    leased_attempts: i64,
    expired_attempts: i64,
}

#[derive(Serialize)]
pub(crate) struct Summary {
    assignments: BTreeMap<Phase, i64>,
    leased_attempts: i64,
    expired_attempts: i64,
    processes: ProcessSummary,
}

pub(crate) async fn summary() -> Result<Summary> {
    let grouped = db::table("operation_assignment_states")
        .group_by(["phase"])
        .select((col("phase"), col("*").count().alias("total")));
    let assignments = db::table(db::sub(grouped, "totals")).select([pg::call(
        Function::Coalesce,
        (
            pg::call(Function::Named("json_object_agg"), ("phase", "total"))?,
            pg::function("json_build_object"),
        ),
    )?]);
    let open = AttemptRecord::query()
        .filter(AttemptRecord::ended_at.is_null())
        .project([col("*").count()]);
    let ledger = pg::select((
        assignments.into_expr().alias("assignments"),
        open.clone()
            .filter(AttemptRecord::lease_until.expr().gt(pg::statement_clock()))
            .into_expr()
            .alias("leased_attempts"),
        open.filter(AttemptRecord::lease_until.expr().le(pg::statement_clock()))
            .into_expr()
            .alias("expired_attempts"),
    ))?
    .query()?
    .select_one_as::<LedgerSummary>()
    .await?
    .ok_or_else(|| Error::msg("Operations ledger is unavailable"))?;
    Ok(Summary {
        assignments: ledger.assignments.0,
        leased_attempts: ledger.leased_attempts,
        expired_attempts: ledger.expired_attempts,
        processes: observe_workers().await?,
    })
}
