use super::{
    error,
    reads::params,
    worker::{self, Action, Command, Query},
};
use crate::{
    integration::{
        self,
        models::{AcquisitionRow, DiscoveryItem, DiscoveryRun},
    },
    operations::{
        self, AssignmentId, Phase,
        models::{
            Assignment, AttemptId, AttemptOutcome, AttemptRecord, Demand, DemandId, FailureKind,
            JobType,
        },
    },
    records_and_archives::custody::ScopeId,
};
use laravel::{
    Result,
    db::{self, IntoExpr, col},
    http::{
        Json, Request, Response,
        middleware::{LimitBody, Throttle},
        sse::EventStream,
    },
    routing::Router,
    time::Timestamp,
};
use laravel_postgres::{self as pg, ProjectExt};
use serde::Serialize;
use serde_json::{Value, json};
use std::{sync::LazyLock, time::Duration};
use tokio::sync::watch;
use uuid::Uuid;

pub(super) fn routes(r: &mut Router) {
    r.get("/api/v1/status", status);
    r.get("/api/v1/operations/{id}", detail);
    r.post("/api/v1/work", submit)
        .middleware(LimitBody::bytes(2048))
        .middleware(Throttle::per_minute(60));
    r.get("/api/v1/events", events)
        .middleware(Throttle::per_minute(40));
}
async fn submit(Json(command): Json<Command>) -> Response {
    if !command.valid() {
        return error(400);
    }
    match worker::ask(Query::Submit(command)).await {
        Some(Value::Null) => error(409),
        None => error(503),
        Some(receipt) => Response::new(Json(receipt)).with_status(202),
    }
}
// Single owner: logout closes every feed. A stream carries no records. Reopening
// reauthenticates and invalidates every view, including after a worker restart.
static CLOSE: LazyLock<watch::Sender<()>> = LazyLock::new(|| watch::channel(()).0);
pub(super) fn disconnect() {
    CLOSE.send_replace(());
}
async fn events() -> EventStream {
    let mut closed = CLOSE.subscribe();
    EventStream::channel(async move |sender| {
        let mut previous = None;
        let mut transferred = Value::Null;
        for tick in 0..180 {
            let mut pulse = worker::ask(Query::Pulse).await;
            let bytes = pulse
                .as_mut()
                .map(|p| p["bytes"].take())
                .unwrap_or_default();
            if closed.has_changed().unwrap_or(true) {
                break;
            }
            if tick == 0 || previous != pulse {
                sender.send("reconcile").await?;
                previous = pulse;
            } else if tick % 10 == 0 || bytes != transferred {
                sender.send("resources").await?;
            }
            transferred = bytes;
            tokio::select! {
                _ = closed.changed() => break,
                _ = tokio::time::sleep(Duration::from_secs(1)) => {},
            }
        }
        Ok(())
    })
    .without_end_event()
}
#[derive(db::FromRow, Serialize)]
struct Job {
    id: AssignmentId,
    job_type: JobType,
    phase: Phase,
    admitted_at: Timestamp,
    ended_at: Option<Timestamp>,
    predecessor: Option<AssignmentId>,
    total: i64,
    processed: i64,
    discovered: Option<i64>,
    batches: Option<i32>,
    intent: Option<integration::Intent>,
    coverage: Option<String>,
    #[serde(skip)]
    transaction: Option<String>,
    #[serde(skip)]
    current: bool,
    publication: Option<String>,
    #[serde(skip)]
    key: String,
    input: Option<integration::models::InputId>,
}
async fn jobs(id: Option<AssignmentId>, page: u64) -> Result<(Vec<Value>, bool)> {
    let demands = || Demand::query().filter(Demand::assignment_id.eq(Assignment::id));
    let first = || demands().order_by(Demand::id.asc()).limit(1);
    let mut q = Assignment::query()
        .join(
            "operation_assignment_states",
            col("operation_assignment_states.id").eq(Assignment::id),
        )
        .left_join(
            "discovery_runs",
            DiscoveryRun::assignment_id.eq(Assignment::id),
        );
    if let Some(id) = id {
        q = q.filter(Assignment::id.eq(id));
    }
    let counts = DiscoveryItem::query()
        .filter(DiscoveryItem::run_id.eq(DiscoveryRun::id))
        .select_column(col("*").count());
    let query = q
        .order_by(Assignment::ended_at.is_null().into_expr().desc())
        .order_by(Assignment::id.desc())
        .limit(26)
        .offset(25 * (page - 1))
        .project([
            Assignment::id.expr().alias("id"),
            Assignment::job_type.expr().alias("job_type"),
            col("operation_assignment_states.phase").alias("phase"),
            Assignment::admitted_at.expr().alias("admitted_at"),
            Assignment::ended_at.expr().alias("ended_at"),
            Assignment::predecessor.expr().alias("predecessor"),
            Assignment::work_key.expr().alias("key"),
            DiscoveryRun::input_id.expr().alias("input"),
            demands()
                .select_column(col("*").count())
                .into_expr()
                .alias("total"),
            demands()
                .filter(Demand::finished_at.is_not_null())
                .select_column(col("*").count())
                .into_expr()
                .alias("processed"),
            pg::case(
                DiscoveryRun::id.expr().is_not_null(),
                counts.into_expr(),
                pg::null(),
            )?
            .alias("discovered"),
            DiscoveryRun::batches.expr().alias("batches"),
            DiscoveryRun::intent.expr().alias("intent"),
            pg::json_field(DiscoveryRun::coverage, "kind")?.alias("coverage"),
            first()
                .select_column(pg::json_field(Demand::input, "transaction")?)
                .into_expr()
                .alias("transaction"),
            db::exists(
                AcquisitionRow::query().filter(AcquisitionRow::assignment_id.eq(Assignment::id)),
            )
            .into_expr()
            .alias("current"),
            first()
                .select_column(pg::json_field(Demand::result, "status")?)
                .into_expr()
                .alias("publication"),
        ]);
    let mut rows = pg::compile(&query)?.query()?.select_as::<Job>().await?;
    let more = rows.len() > 25;
    rows.truncate(25);
    let ids = rows
        .iter()
        .map(|row| {
            (
                row.id,
                row.transaction
                    .as_deref()
                    .and_then(|id| id.parse().ok())
                    .map(ScopeId),
            )
        })
        .collect();
    let progress = worker::ask(Query::Progress(ids)).await;
    let mut jobs = Vec::new();
    for (i, mut row) in rows.into_iter().enumerate() {
        row.publication = row
            .publication
            .filter(|s| matches!(s.as_str(), "preserved" | "partial" | "unchanged"));
        row.coverage = row
            .coverage
            .filter(|s| matches!(s.as_str(), "indeterminate" | "partial" | "exhaustive"));
        let live = progress
            .as_ref()
            .and_then(|v| v.get(i))
            .cloned()
            .unwrap_or_default();
        let mut actions = vec![];
        let kind = &row.job_type.0;
        if progress.is_some() && worker::supported(kind) {
            let facts = &live["custody"];
            if row.ended_at.is_none() && row.phase != Phase::Cancelling {
                if matches!(row.phase, Phase::Paused | Phase::Pausing) {
                    actions.push(Action::Resume);
                } else if row.phase != Phase::Running || kind == integration::DISCOVERY {
                    actions.push(Action::Pause);
                }
                if row.phase == Phase::NeedsAttention {
                    actions.push(Action::Retry);
                }
                actions.push(Action::Cancel);
            }
            if row.phase == Phase::Failed
                && (row.current || row.intent.is_some())
                && facts["terminal"] != true
            {
                actions.push(Action::Retry);
            }
            if row.current {
                if row.phase == Phase::Cancelling
                    || (facts["terminal"] == true && row.publication.is_none())
                {
                    actions.push(Action::Reconcile);
                }
                if row.phase == Phase::Cancelled && facts["resumable"] == true {
                    actions.push(Action::ResumeCapture);
                }
                if row.phase == Phase::Completed && facts["retry_missing"] == true {
                    actions.push(Action::RetryMissing);
                }
            }
        }
        let item = integration::custody_backed(kind)
            .then_some(row.key.as_str())
            .and_then(|key| key.split_once("/urn:uuid:")?.1.parse::<Uuid>().ok());
        jobs.push(json!({"job":row,"progress":live,"actions":actions,"item":item}));
    }
    Ok((jobs, more))
}
async fn status(req: Request) -> Result<Response> {
    let Some((page, _)) = params(&req, false) else {
        return Ok(error(400));
    };
    let (jobs, more) = jobs(None, page).await?;
    Ok(Response::new(Json(
        json!({"ledger":operations::ledger().await?,"worker":worker::ask(Query::Health).await,"operations":jobs,"more":more}),
    )))
}
#[derive(db::FromRow, Serialize)]
struct Work {
    id: DemandId,
    available_at: Timestamp,
    finished_at: Option<Timestamp>,
    retry_failures: i32,
    cancelled_at: Option<Timestamp>,
    failed: bool,
    attempts: i64,
}
#[derive(db::FromRow, Serialize)]
struct Execution {
    id: AttemptId,
    demand_id: DemandId,
    started_at: Timestamp,
    lease_until: Timestamp,
    ended_at: Option<Timestamp>,
    failure_kind: Option<FailureKind>,
    #[serde(serialize_with = "safe_reason")]
    failure: Option<String>,
    outcome: Option<AttemptOutcome>,
    expired: bool,
}
// Only expose stable Integration reason codes, never raw plugin or host errors.
fn safe_reason<S: serde::Serializer>(
    message: &Option<String>,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    let code = message
        .as_deref()
        .and_then(|text| {
            text.strip_prefix("External discovery returned ")
                .or_else(|| text.strip_prefix("External acquisition returned "))
        })
        .filter(|code| {
            matches!(
                *code,
                "unsupported"
                    | "not-found"
                    | "credential-denied"
                    | "credential-unavailable"
                    | "authentication"
                    | "rate-limited"
                    | "unavailable"
                    | "invalid-data"
                    | "failed"
            )
        });
    code.serialize(serializer)
}

async fn detail(req: Request) -> Result<Response> {
    let Some((page, _)) = params(&req, false) else {
        return Ok(error(400));
    };
    let Some(id) = req
        .route("id")
        .and_then(|s| Uuid::parse_str(s).ok().filter(|v| v.to_string() == s))
        .map(AssignmentId::from)
    else {
        return Ok(error(400));
    };
    let Some(job) = jobs(Some(id), 1).await?.0.pop() else {
        return Ok(error(404));
    };
    let counts = AttemptRecord::query()
        .filter(AttemptRecord::demand_id.eq(Demand::id))
        .select_column(col("*").count());
    let q = Demand::query()
        .filter(Demand::assignment_id.eq(id))
        .order_by(Demand::id.desc())
        .limit(25)
        .project((
            Demand::id,
            Demand::available_at,
            Demand::finished_at,
            Demand::retry_failures,
            Demand::cancelled_at,
            Demand::error.is_not_null().into_expr().alias("failed"),
            counts.alias("attempts"),
        ));
    let demands = pg::compile(&q)?.query()?.select_as::<Work>().await?;
    let q = AttemptRecord::query()
        .join("demands", Demand::id.eq(AttemptRecord::demand_id))
        .filter(Demand::assignment_id.eq(id))
        .order_by(AttemptRecord::id.desc())
        .limit(26)
        .offset(25 * (page - 1))
        .project((
            AttemptRecord::id,
            AttemptRecord::demand_id,
            AttemptRecord::started_at,
            AttemptRecord::lease_until,
            AttemptRecord::ended_at,
            AttemptRecord::failure_kind,
            AttemptRecord::failure,
            AttemptRecord::outcome,
            (AttemptRecord::ended_at.is_null()
                & AttemptRecord::lease_until.expr().le(pg::statement_clock()))
            .into_expr()
            .alias("expired"),
        ));
    let mut attempts = pg::compile(&q)?.query()?.select_as::<Execution>().await?;
    let more = attempts.len() > 25;
    attempts.truncate(25);
    Ok(Response::new(Json(
        json!({"operation":job,"demands":demands,"attempts":attempts,"more":more}),
    )))
}
