//! The isolated acquisition proof uses real Operations offers and projects
//! custody facts. Production acquisition still uses the legacy handlers.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use laravel::db::{self, Json, excluded, values};
use laravel::model::{BelongsTo, model};
use laravel::{Error, Result, task};
use laravel_postgres::{self as pg, Insert, Update};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::execution::{ClaimLane, claim_lane};
use super::models::{
    Assignment, AttemptId, AttemptOutcome, AttemptRecord, Demand, JobType, Worker,
};
use super::{
    AssignmentId, Attempt, Priority, WorkKey, lock_assignment, register_worker, stop_worker,
};
use crate::records_and_archives::custody::{
    AttemptKey, Binding, Client, Component, Continuation, Failure, FailureKind, Grant, Outcome,
    Preparation, Receipt, Request, ScopeFacts, ScopeId, Settlement,
};
use crate::records_and_archives::{Vault, publication_boundary};

pub(super) const JOB: &str = "operations.custody-proof.v1";
const GRANT_MS: u64 = 30_000;
const PROOF_BYTES: u64 = 1024 * 1024 * 1024;

#[derive(Deserialize, Serialize)]
struct Job {
    vault: String,
    binding: Binding,
}

#[model(table = "custody_projections")]
struct Projection {
    #[key]
    pub assignment_id: AssignmentId,
    pub sequence: i64,
    pub epoch: i64,
    pub latest_attempt: Option<AttemptId>,
    pub accepted_components: i64,
    pub watermark: i64,
    pub stopped: bool,
    pub settlement: Option<Json<Settlement>>,
    #[belongs_to]
    pub assignment: BelongsTo<Assignment>,
    #[belongs_to(foreign_key = "latest_attempt")]
    pub granting_attempt: BelongsTo<Option<AttemptRecord>>,
}

pub(crate) async fn schedule(root: PathBuf, item: String, source: String) -> Result<AssignmentId> {
    let vault = task::spawn_blocking(move || {
        Ok::<_, Error>(Vault::open(&root)?.identity().urn().to_owned())
    })
    .await??;
    let binding = Binding {
        item,
        producer: JOB.into(),
        source,
    };
    binding.validate()?;
    let key = WorkKey::new(format!(
        "{vault}/{:x}",
        Sha256::digest(serde_json::to_vec(&binding)?)
    ))?;
    let job = Job { vault, binding };
    let saved =
        db::transaction(async |tx| super::admit(tx, JOB, &key, &job, Priority::Routine).await)
            .await?;
    Ok(AssignmentId(uuid::Uuid::parse_str(&saved)?))
}

#[derive(Serialize)]
pub(crate) struct Execution {
    assignment_id: AssignmentId,
    attempt_id: AttemptId,
}

pub(crate) async fn work(root: PathBuf, source: PathBuf) -> Result<Option<Execution>> {
    let configured = root.clone();
    let vault = task::spawn_blocking(move || {
        Ok::<_, Error>(Vault::open(&configured)?.identity().urn().to_owned())
    })
    .await??;
    let worker = register_worker().await?;
    let result: Result<Option<Execution>> = async {
        let Some(attempt) =
            claim_lane(worker, super::ATTEMPT_LEASE, ClaimLane::Custody(&vault)).await?
        else {
            return Ok(None);
        };
        let assignment = attempt.assignment;
        let job: Job = serde_json::from_str(attempt.input())?;
        let key = AttemptKey(attempt.id.0);
        let id = attempt.id;
        publication_boundary("custody-work-offered");
        let effect = execute(root.clone(), source, &attempt, key, job).await;
        // Attempt history is best-effort after durable custody and can never
        // undo it. A later offer may already have marked this Attempt interrupted.
        let recorded = finish_execution(&attempt, &effect).await;
        let projected = reconcile(root, assignment, false).await;
        effect?;
        recorded?;
        projected?;
        Ok(Some(Execution {
            assignment_id: assignment,
            attempt_id: id,
        }))
    }
    .await;
    let stopped = stop_worker(worker).await;
    let result = result?;
    stopped?;
    Ok(result)
}

async fn execute(
    root: PathBuf,
    source: PathBuf,
    attempt: &Attempt,
    key: AttemptKey,
    job: Job,
) -> Result<()> {
    let scope = ScopeId(attempt.assignment.0);
    let (client, epoch, binding) = task::spawn_blocking(move || {
        let client = Client::open(&root, Some(&job.vault))?;
        let epoch = inspect(&client, scope)?.map_or(0, |facts| facts.epoch);
        Ok::<_, Error>((client, epoch, job.binding))
    })
    .await??;
    // Only a current scheduling offer goes to activation. Once granted,
    // all preservation operations below depend exclusively on custody.
    if !AttemptRecord::query()
        .filter(AttemptRecord::id.eq(attempt.id))
        .filter(AttemptRecord::ended_at.is_null())
        .filter(AttemptRecord::lease_until.expr().gt(pg::clock()))
        .exists()
        .await?
    {
        return Err(Error::msg(
            "Scheduling offer no longer eligible for custody activation",
        ));
    }
    run_authorized(client, source, scope, key, epoch, binding).await
}

async fn run_authorized(
    client: Client,
    source: PathBuf,
    scope: ScopeId,
    key: AttemptKey,
    epoch: u64,
    binding: Binding,
) -> Result<()> {
    let lease_ms = if cfg!(feature = "custody-fault-injection") {
        std::env::var("STASHD_CUSTODY_TEST_LEASE_MS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|value| (300..=GRANT_MS).contains(value))
            .unwrap_or(GRANT_MS)
    } else {
        GRANT_MS
    };
    let (client, grant) = task::spawn_blocking(move || {
        let grant: Grant = client.call(Request::Activate {
            scope,
            binding,
            attempt: key,
            expected_epoch: epoch,
            lease_ms,
            maximum_bytes: PROOF_BYTES,
            progressive: None,
            restart: None,
        })?;
        Ok::<_, Error>((Arc::new(client), grant))
    })
    .await??;
    publication_boundary("custody-work-granted");
    let workload = client.clone();
    let mut preserving =
        task::spawn_blocking(move || preserve(&workload, &source, scope, grant, lease_ms));
    let result = loop {
        tokio::select! {
            done = &mut preserving => break done?,
            _ = tokio::time::sleep(Duration::from_millis(lease_ms / 3)) => {
                let control = client.clone();
                let renewed = task::spawn_blocking(move || control.call::<()>(
                    Request::Renew { scope, grant, lease_ms }
                )).await?;
                if renewed.is_err() {
                    // The existing call may already have settled or may be in
                    // flight. Use its authority result rather than guessing.
                    break preserving.await?;
                }
            }
        }
    };
    if let Err(error) = &result
        && !error
            .downcast_ref::<Failure>()
            .is_some_and(|fault| fault.kind == FailureKind::Uncertain)
    {
        // This is a custody revocation, never a SQL lease revocation.
        let _ =
            task::spawn_blocking(move || client.call::<()>(Request::Revoke { scope, grant })).await;
    }
    result
}

fn preserve(
    client: &Client,
    source: &Path,
    scope: ScopeId,
    grant: Grant,
    lease_ms: u64,
) -> Result<()> {
    let component = Component {
        asset: "proof".into(),
        component: "data".into(),
    };
    let previous: Option<Receipt> = client.call(Request::Receipt {
        scope,
        key: component.clone(),
    })?;
    let receipt = if let Some(receipt) = previous {
        receipt
    } else {
        let prepared = client.prepare(
            Preparation {
                scope,
                grant,
                key: component,
            },
            source,
        )?;
        client.call::<()>(Request::Renew {
            scope,
            grant,
            lease_ms,
        })?;
        client.call(Request::Accept {
            scope,
            grant,
            prepared: prepared.id,
            continuation: Continuation::Keep,
        })?
    };
    publication_boundary("custody-work-accepted");
    client.call::<Settlement>(Request::Settle {
        scope,
        grant,
        watermark: receipt.sequence,
        outcome: Outcome::Complete,
    })?;
    publication_boundary("custody-work-settled");
    if cfg!(feature = "custody-fault-injection")
        && std::env::var_os("STASHD_CUSTODY_EXECUTION_FAIL").is_some()
    {
        return Err(Error::msg(
            "Injected execution failure after custody settlement",
        ));
    }
    Ok(())
}

async fn finish_execution(attempt: &Attempt, result: &Result<()>) -> Result<()> {
    let (outcome, detail) = match result {
        Ok(()) => (AttemptOutcome::Succeeded, None),
        Err(error) => match error.downcast_ref::<Failure>().map(|failure| failure.kind) {
            Some(FailureKind::Cancelled) => (AttemptOutcome::Cancelled, None),
            Some(
                FailureKind::Busy
                | FailureKind::Unavailable
                | FailureKind::Uncertain
                | FailureKind::StaleAuthority
                | FailureKind::Settled,
            ) => (AttemptOutcome::Interrupted, None),
            _ => (AttemptOutcome::Failed, Some(error.to_string())),
        },
    };
    AttemptRecord::query()
        .filter(AttemptRecord::id.eq(attempt.id))
        .filter(AttemptRecord::ended_at.is_null())
        .update_values(values! {
            ended_at: pg::clock(), outcome: outcome,
            failure_kind: detail.as_ref().map(|_| super::models::FailureKind::Permanent),
            failure: detail,
        })
        .await?;
    Ok(())
}

fn inspect(client: &Client, scope: ScopeId) -> Result<Option<ScopeFacts>> {
    match client.call(Request::Inspect { scope }) {
        Ok(facts) => Ok(Some(facts)),
        Err(error)
            if error
                .downcast_ref::<Failure>()
                .is_some_and(|failure| failure.kind == FailureKind::UnknownScope) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

pub(crate) async fn reconcile(
    root: PathBuf,
    assignment: AssignmentId,
    cancel: bool,
) -> Result<Option<ScopeFacts>> {
    let (job, stop) = db::transaction(async |tx| {
        lock_assignment(tx, assignment).await?;
        let row = Assignment::query()
            .filter(Assignment::id.eq(assignment))
            .filter(Assignment::job_type.eq(JobType(JOB.into())))
            .first()
            .await?
            .ok_or_else(|| Error::msg("Unknown custody proof Assignment"))?;
        let demand = row
            .demands()
            .order_by(Demand::id.asc())
            .first()
            .await?
            .ok_or_else(|| Error::msg("Missing custody proof Demand"))?;
        let job: Job = serde_json::from_str(demand.input.0.get())?;
        // This is scheduling intent, not effective cancellation.
        if cancel && row.cancel_requested_at.is_none() && row.ended_at.is_none() {
            Assignment::query()
                .filter(Assignment::id.eq(assignment))
                .update_values(values! { cancel_requested_at: pg::clock() })
                .await?;
        }
        Ok((
            job,
            row.cancel_requested_at.is_some() || (cancel && row.ended_at.is_none()),
        ))
    })
    .await?;
    let scope = ScopeId(assignment.0);
    let facts = task::spawn_blocking(move || {
        let client = Client::open(&root, Some(&job.vault))?;
        let facts: Option<ScopeFacts> = if stop {
            Some(client.call(Request::Stop {
                scope,
                binding: job.binding.clone(),
                restart: None,
            })?)
        } else {
            inspect(&client, scope)?
        };
        if facts
            .as_ref()
            .and_then(|facts| facts.binding.as_ref())
            .is_some_and(|binding| *binding != job.binding)
        {
            return Err(Error::msg(
                "Custody projection binding differs from scheduled work",
            ));
        }
        Ok::<_, Error>(facts)
    })
    .await??;
    publication_boundary("custody-projection-read");
    if let Some(facts) = &facts
        && facts.sequence > 0
    {
        project(assignment, facts).await?;
        if facts.stopped || facts.settlement.is_some() {
            observe_teardown(assignment, facts.stopped).await?;
        }
    }
    Ok(facts)
}

pub(super) async fn observe_teardown(assignment: AssignmentId, cancelled: bool) -> Result<()> {
    let demand_ids = Demand::query()
        .filter(Demand::assignment_id.eq(assignment))
        .select_column(Demand::id);
    let open = AttemptRecord::query()
        .filter(AttemptRecord::demand_id.is_in(demand_ids))
        .filter(AttemptRecord::ended_at.is_null())
        .get()
        .await?;
    for record in open {
        let Some(worker) = record.worker_id else {
            continue;
        };
        let Some(worker) = Worker::query().find(worker).await? else {
            continue;
        };
        if super::workers::worker_gone(worker).await? {
            let outcome = if cancelled {
                AttemptOutcome::Cancelled
            } else {
                AttemptOutcome::Interrupted
            };
            AttemptRecord::query()
                .filter(AttemptRecord::id.eq(record.id))
                .filter(AttemptRecord::ended_at.is_null())
                .update_values(values! { ended_at: pg::clock(), outcome: outcome })
                .await?;
        }
    }
    Ok(())
}

async fn project(assignment: AssignmentId, facts: &ScopeFacts) -> Result<()> {
    let sequence = i64::try_from(facts.sequence)?;
    let epoch = i64::try_from(facts.epoch)?;
    let accepted = i64::try_from(facts.accepted)?;
    let watermark = i64::try_from(facts.watermark)?;
    let attempt = facts.latest_attempt.map(|attempt| AttemptId(attempt.0));
    let settlement = facts
        .settlement
        .as_ref()
        .map(serde_json::to_string)
        .transpose()?;
    db::transaction(async |tx| {
        lock_assignment(tx, assignment).await?;
        if let Some(attempt) = attempt {
            let owned_demands = Demand::query()
                .filter(Demand::assignment_id.eq(assignment))
                .select_column(Demand::id);
            if !AttemptRecord::query().filter(AttemptRecord::id.eq(attempt))
                .filter(AttemptRecord::demand_id.is_in(owned_demands)).exists().await? {
                return Err(Error::msg("Custody grant refers to an Attempt outside its Assignment"));
            }
        }
        let changed = Insert::new()
            .value(Projection::assignment_id, assignment)
            .value(Projection::sequence, sequence)
            .value(Projection::epoch, epoch)
            .value(Projection::latest_attempt, attempt)
            .value(Projection::accepted_components, accepted)
            .value(Projection::watermark, watermark)
            .value(Projection::stopped, facts.stopped)
            .expression(Projection::settlement, pg::json_text(settlement.as_deref()))
            .conflict_update(&[Projection::assignment_id.name()], None, Update::new()
                .expression(Projection::sequence, excluded("sequence"))
                .expression(Projection::epoch, excluded("epoch"))
                .expression(Projection::latest_attempt, excluded("latest_attempt"))
                .expression(Projection::accepted_components, excluded("accepted_components"))
                .expression(Projection::watermark, excluded("watermark"))
                .expression(Projection::stopped, excluded("stopped"))
                .expression(Projection::settlement, excluded("settlement"))
                .filter(Projection::sequence.lt(sequence)), [Projection::assignment_id])?
            .on(tx)?.scalar::<AssignmentId>().await?;
        if changed.is_none() { return Ok(()); }
        if let Some(settlement) = &settlement {
            Demand::query().filter(Demand::assignment_id.eq(assignment))
                .filter(Demand::finished_at.is_null())
                .update_values(values! { finished_at: pg::statement_clock(), result: pg::json_text(Some(settlement)) })
                .await?;
            Assignment::query().filter(Assignment::id.eq(assignment)).filter(Assignment::ended_at.is_null())
                .update_values(values! { ended_at: pg::statement_clock(), cancel_requested_at: pg::null() })
                .await?;
        } else if facts.stopped {
            // Effective cancellation and process liveness are separate facts.
            // Do not close or rewrite an Attempt here.
            super::settle_cancellation(assignment).await?;
        }
        Ok(())
    }).await
}
