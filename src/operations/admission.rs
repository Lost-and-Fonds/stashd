use laravel::db::{self, AnyTransaction, IntoExpr, col, excluded, exists};
use laravel::{Error, Result};
use laravel_postgres::{self as pg, Function, Insert, ProjectExt, Update};
use serde::Serialize;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::models::{Assignment, Demand, DemandId, JobType};
use super::{AssignmentId, Priority, TransitionError, WorkKey};

/// Departments may save desired state and its execution intent in the same transaction.
pub async fn admit(
    tx: &mut AnyTransaction<'_>,
    job_type: &str,
    work_key: &WorkKey,
    input: &impl Serialize,
    priority: Priority,
) -> Result<String> {
    admit_saved(
        tx,
        job_type,
        work_key,
        &serde_json::to_string(input)?,
        priority,
        None,
    )
    .await
}

pub(crate) async fn admit_saved(
    tx: &mut AnyTransaction<'_>,
    job_type: &str,
    work_key: &WorkKey,
    input: &str,
    priority: Priority,
    predecessor: Option<&str>,
) -> Result<String> {
    let predecessor = predecessor
        .map(Uuid::parse_str)
        .transpose()?
        .map(AssignmentId);
    let assignment = admit_assignment(tx, job_type, work_key, priority, predecessor).await?;
    save_demand(tx, assignment, input).await?;
    Ok(assignment.to_string())
}

#[derive(db::FromRow)]
struct ObservationState {
    observed_watermark: Option<i64>,
    demand_exists: bool,
    cancelling: bool,
}

/// Coalesce ordered observations without changing a saved Demand.
pub(crate) async fn admit_ordered(
    tx: &mut AnyTransaction<'_>,
    job_type: &str,
    work_key: &WorkKey,
    input: &impl Serialize,
    priority: Priority,
    watermark: Option<u32>,
) -> Result<String> {
    let assignment = admit_assignment(tx, job_type, work_key, priority, None).await?;
    let demands = Demand::query().filter(Demand::assignment_id.expr().eq(Assignment::id));
    let observation = Assignment::query()
        .filter(Assignment::id.eq(assignment))
        .project((
            Assignment::observed_watermark,
            exists(demands).into_expr().alias("demand_exists"),
            Assignment::cancel_requested_at
                .is_not_null()
                .into_expr()
                .alias("cancelling"),
        ));
    let state = pg::compile(&observation)?
        .on(tx)?
        .select_one_as::<ObservationState>()
        .await?
        .ok_or(TransitionError::AssignmentMissing)?;
    if state.cancelling {
        return Err(TransitionError::CancellationInProgress.into());
    }
    let watermark = watermark.map(i64::from);
    if !state.demand_exists {
        save_demand(tx, assignment, &serde_json::to_string(input)?).await?;
    }
    if watermark > state.observed_watermark {
        let follow_up = state
            .demand_exists
            .then(|| serde_json::to_string(input))
            .transpose()?;
        Update::new()
            .set(Assignment::observed_watermark, watermark)
            .expression(Assignment::follow_up, pg::json_text(follow_up.as_deref()))
            .filter(Assignment::id.eq(assignment))
            .statement()?
            .on(tx)?
            .update()
            .await?;
    }
    Ok(assignment.to_string())
}

async fn admit_assignment(
    tx: &mut AnyTransaction<'_>,
    job_type: &str,
    work_key: &WorkKey,
    priority: Priority,
    predecessor: Option<AssignmentId>,
) -> Result<AssignmentId> {
    let promoted = pg::call(
        Function::Greatest,
        (Assignment::priority, excluded("priority")),
    )?;
    Insert::new()
        .value(Assignment::job_type, JobType(job_type.into()))
        .value(Assignment::work_key, work_key)
        .value(Assignment::priority, priority)
        .value(Assignment::predecessor, predecessor)
        .conflict_update(
            &[Assignment::job_type.name(), Assignment::work_key.name()],
            Some(col(Assignment::ended_at.name()).is_null()),
            Update::new().expression(Assignment::priority, promoted),
            [Assignment::id],
        )?
        .on(tx)?
        .scalar()
        .await?
        .ok_or_else(|| Error::msg("Admission did not return an Assignment"))
}

pub(super) async fn save_demand(
    tx: &mut AnyTransaction<'_>,
    assignment: AssignmentId,
    input: &str,
) -> Result<()> {
    let observation = format!("{:x}", Sha256::digest(input.as_bytes()));
    let exact_input =
        pg::cast(Demand::input, pg::Cast::Text)?.eq(pg::cast(excluded("input"), pg::Cast::Text)?);
    let demand = Insert::new()
        .value(Demand::assignment_id, assignment)
        .value(Demand::observation, observation)
        .expression(Demand::input, pg::json_text(Some(input)))
        .conflict_update(
            &[Demand::assignment_id.name(), Demand::observation.name()],
            None,
            Update::new()
                .expression(Demand::observation, excluded("observation"))
                .filter(exact_input),
            [Demand::id],
        )?
        .on(tx)?
        .scalar::<DemandId>()
        .await?;
    if demand.is_none() {
        return Err(TransitionError::ObservationConflict.into());
    }
    Ok(())
}

pub(crate) async fn promote(
    tx: &mut AnyTransaction<'_>,
    assignment: &str,
    priority: Priority,
) -> Result<()> {
    promote_assignment(tx, AssignmentId(Uuid::parse_str(assignment)?), priority).await
}

pub(super) async fn promote_assignment(
    tx: &mut AnyTransaction<'_>,
    assignment: AssignmentId,
    priority: Priority,
) -> Result<()> {
    Update::new()
        .set(Assignment::priority, priority)
        .filter(
            Assignment::id.eq(assignment)
                & Assignment::ended_at.is_null()
                & Assignment::priority.lt(priority),
        )
        .statement()?
        .on(tx)?
        .update()
        .await?;
    Ok(())
}
