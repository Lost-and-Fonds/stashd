use laravel::db::{self, AnyTransaction, IntoExpr, col, excluded, exists, union_all};
use laravel::{Error, Result};
use laravel_postgres::{self as pg, Insert, ProjectExt, SelectExt, Update, Wait};
use serde::Serialize;

use crate::integration::external::ExternalInputPin;
use crate::integration::models::{
    AcquisitionRow, CatalogueSource, Component, DiscoveryItem, DiscoveryRun, Input, InputId, RunId,
    SourceId, TransactionId,
};
use crate::operations::models::{Assignment, AssignmentId, Demand, Document};

#[derive(db::FromRow)]
pub(super) struct Admission {
    pub input_id: InputId,
    pub component: Component,
}

pub(super) async fn admission(
    tx: &mut AnyTransaction<'_>,
    run: RunId,
    vault: &str,
    selected: Option<&SourceId>,
) -> Result<(Admission, Vec<Candidate>)> {
    let input: Admission = Input::query()
        .join("discovery_runs", DiscoveryRun::input_id.eq(Input::id))
        .left_join(
            "external_input_pins",
            ExternalInputPin::input_id.eq(Input::id),
        )
        .filter(DiscoveryRun::id.eq(run))
        .filter(
            DiscoveryRun::coverage.is_not_null()
                | (ExternalInputPin::producer_namespace.is_not_null()
                    & DiscoveryRun::abandoned_at.is_null()),
        )
        .project((Input::id.expr().alias("input_id"), Input::component))
        .no_key_update_of("inputs", Wait::Block)?
        .on(tx)?
        .select_one_as()
        .await?
        .ok_or_else(|| Error::msg("Finish discovery before admitting acquisition"))?;
    let active = AcquisitionRow::query().join(
        "demands",
        Demand::assignment_id.eq(AcquisitionRow::assignment_id),
    );
    if pg::select([exists(
        active
            .clone()
            .filter(AcquisitionRow::run_id.eq(run))
            .filter(pg::json_field(Demand::input, "vault")?.is_distinct_from(vault)),
    )
    .into_expr()])?
    .on(tx)?
    .scalar::<bool>()
    .await?
        == Some(true)
    {
        return Err(Error::msg(
            "Configured Vault differs from the Run's admitted acquisitions",
        ));
    }
    if pg::select([exists(
        active
            .clone()
            .join(
                "discovery_runs",
                DiscoveryRun::id.eq(AcquisitionRow::run_id),
            )
            .filter(DiscoveryRun::input_id.eq(input.input_id))
            .filter(AcquisitionRow::run_id.ne(run))
            .filter(Demand::result.is_null())
            .filter(Demand::cancelled_at.is_null()),
    )
    .into_expr()])?
    .on(tx)?
    .scalar::<bool>()
    .await?
        == Some(true)
    {
        return Err(Error::msg(
            "Resolve the other unfinished acquisition run for this Input first",
        ));
    }
    let count = active
        .filter(AcquisitionRow::run_id.eq(run))
        .filter(Demand::result.is_null())
        .filter(Demand::cancelled_at.is_null())
        .project([col("*").count()]);
    let outstanding = pg::compile(&count)?
        .on(tx)?
        .scalar::<i64>()
        .await?
        .unwrap_or(0);
    let fresh = (super::MAX_OUTSTANDING - outstanding).max(0) as u64;
    // Scope both new work and retries, not the run-wide capacity or conflict checks.
    let mut observations = DiscoveryItem::query().filter(DiscoveryItem::run_id.eq(run));
    if let Some(source) = selected {
        observations = observations.filter(DiscoveryItem::source_id.eq(source));
    }
    let rows = with_catalogue(observations).left_join("acquisitions", observation_join());
    let retries = rows
        .clone()
        .left_join(
            "assignments",
            Assignment::id.eq(AcquisitionRow::assignment_id),
        )
        .left_join("demands", Demand::assignment_id.eq(Assignment::id))
        .filter(Assignment::ended_at.is_not_null())
        .filter(Assignment::cancel_requested_at.is_null())
        .filter(Demand::error.is_not_null())
        .project((
            CatalogueSource::source_id,
            CatalogueSource::item_uri,
            AcquisitionRow::transaction_id,
            AcquisitionRow::assignment_id,
            Demand::input.expr().alias("previous_input"),
        ));
    let unadmitted = rows
        .filter(AcquisitionRow::assignment_id.expr().is_null())
        .order_by(CatalogueSource::source_id.asc())
        .limit(fresh)
        .project((
            CatalogueSource::source_id,
            CatalogueSource::item_uri,
            pg::null().alias("transaction_id"),
            pg::null().alias("assignment_id"),
            pg::null().alias("previous_input"),
        ));
    Ok((
        input,
        pg::compile(&union_all([retries, unadmitted]))?
            .on(tx)?
            .select_as()
            .await?,
    ))
}

#[derive(db::FromRow)]
pub(super) struct Candidate {
    pub source_id: SourceId,
    pub item_uri: String,
    pub transaction_id: Option<TransactionId>,
    pub assignment_id: Option<AssignmentId>,
    pub previous_input: Option<Document>,
}

fn observation_join() -> db::Condition {
    AcquisitionRow::run_id.eq(DiscoveryItem::run_id)
        & AcquisitionRow::source_id.eq(DiscoveryItem::source_id)
}

fn with_catalogue<M>(query: db::Builder<M>) -> db::Builder<M> {
    query.join(
        "catalogue_sources",
        CatalogueSource::input_id.eq(DiscoveryItem::input_id)
            & CatalogueSource::source_id.eq(DiscoveryItem::source_id),
    )
}

pub(super) async fn save(
    tx: &mut AnyTransaction<'_>,
    job: &super::Acquisition,
    assignment: AssignmentId,
) -> Result<()> {
    Insert::new()
        .value(AcquisitionRow::run_id, job.run)
        .value(AcquisitionRow::source_id, &job.source)
        .value(AcquisitionRow::transaction_id, job.transaction)
        .value(AcquisitionRow::assignment_id, assignment)
        .conflict_update(
            &["run_id", "source_id"],
            None,
            Update::new().expression(AcquisitionRow::assignment_id, excluded("assignment_id")),
            [AcquisitionRow::transaction_id],
        )?
        .on(tx)?
        .scalar::<TransactionId>()
        .await?;
    Ok(())
}

pub(super) async fn first(
    tx: &mut AnyTransaction<'_>,
    run: RunId,
    selected: Option<&SourceId>,
) -> Result<Option<AssignmentId>> {
    let mut rows = AcquisitionRow::query().filter(AcquisitionRow::run_id.eq(run));
    if let Some(source) = selected {
        rows = rows.filter(AcquisitionRow::source_id.eq(source));
    }
    let query = rows
        .order_by(AcquisitionRow::source_id.asc())
        .limit(1)
        .select_column(AcquisitionRow::assignment_id);
    pg::compile(&query)?.on(tx)?.scalar().await
}

pub(super) async fn for_assignment(
    assignment: AssignmentId,
    kind: &str,
) -> Result<Option<super::Acquisition>> {
    let row = AcquisitionRow::query()
        .join(
            "assignments",
            Assignment::id.eq(AcquisitionRow::assignment_id),
        )
        .join("demands", Demand::assignment_id.eq(Assignment::id))
        .filter(AcquisitionRow::assignment_id.eq(assignment))
        .filter(Assignment::job_type.eq(crate::operations::models::JobType(kind.into())))
        .select_column(Demand::input)
        .value::<Document>(Demand::input)
        .await?;
    row.map(|doc| serde_json::from_str(doc.0.get()).map_err(Into::into))
        .transpose()
}

pub(super) async fn successor(prior: AssignmentId) -> Result<Option<AssignmentId>> {
    AcquisitionRow::query()
        .join(
            "assignments",
            Assignment::id.eq(AcquisitionRow::assignment_id),
        )
        .filter(Assignment::predecessor.eq(prior))
        .select_column(AcquisitionRow::assignment_id)
        .value::<AssignmentId>(AcquisitionRow::assignment_id)
        .await
}

pub(super) async fn follow_up(
    prior: AssignmentId,
    job: &super::Acquisition,
    item: &str,
    resume: bool,
) -> Result<AssignmentId> {
    db::transaction(async |tx| {
        let row = AcquisitionRow::query()
            .filter(AcquisitionRow::run_id.eq(job.run) & AcquisitionRow::source_id.eq(&job.source))
            .no_key_update_of("acquisitions", Wait::Block)?
            .on(tx)?
            .select_one_as::<AcquisitionRow>()
            .await?
            .ok_or_else(|| Error::msg("Acquisition schedule is missing"))?;
        if row.assignment_id != prior {
            let successor = Assignment::query()
                .filter(Assignment::id.eq(row.assignment_id) & Assignment::predecessor.eq(prior));
            if pg::compile(&successor)?
                .on(tx)?
                .select_one_as::<Assignment>()
                .await?
                .is_some()
            {
                return Ok(row.assignment_id);
            }
            return Err(Error::msg(
                "Acquisition Assignment has already been replaced",
            ));
        }
        let stopped = Assignment::query()
            .filter(Assignment::id.eq(prior) & Assignment::ended_at.is_not_null())
            .filter(if resume {
                Assignment::cancelled_at.is_not_null()
            } else {
                Assignment::cancelled_at.is_null()
            });
        if pg::compile(&stopped)?
            .on(tx)?
            .select_one_as::<Assignment>()
            .await?
            .is_none()
        {
            return Err(Error::msg(
                "Reconcile the prior acquisition before requesting follow-up work",
            ));
        }
        let key = crate::operations::WorkKey::new(format!("{}/{}", job.run, item))?;
        let assignment = crate::operations::admit_saved(
            tx,
            super::EXTERNAL_ACQUISITION,
            &key,
            &serde_json::to_string(job)?,
            crate::operations::Priority::Interactive,
            Some(prior),
        )
        .await?;
        Update::new()
            .set(AcquisitionRow::transaction_id, job.transaction)
            .set(AcquisitionRow::assignment_id, assignment)
            .filter(AcquisitionRow::transaction_id.eq(row.transaction_id))
            .statement()?
            .on(tx)?
            .update()
            .await?;
        Ok(assignment)
    })
    .await
}

fn saved(job: &super::Acquisition, assignment: AssignmentId) -> db::Builder<DiscoveryItem> {
    with_catalogue(
        DiscoveryItem::query()
            .join("acquisitions", observation_join())
            .join(
                "discovery_runs",
                DiscoveryRun::id.eq(AcquisitionRow::run_id),
            ),
    )
    .filter(AcquisitionRow::run_id.eq(job.run))
    .filter(AcquisitionRow::source_id.eq(&job.source))
    .filter(AcquisitionRow::transaction_id.eq(job.transaction))
    .filter(AcquisitionRow::assignment_id.eq(assignment))
}

#[derive(db::FromRow)]
pub(super) struct Filesystem {
    pub input_id: InputId,
    pub root: String,
    pub item_uri: String,
    pub relative_path: String,
}

pub(super) async fn filesystem(
    job: &super::Acquisition,
    assignment: AssignmentId,
) -> Result<Filesystem> {
    saved(job, assignment)
        .join("inputs", Input::id.eq(DiscoveryRun::input_id))
        .filter(Input::component.eq(Component::Filesystem))
        .filter(DiscoveryRun::coverage.is_not_null())
        .project((
            DiscoveryRun::input_id,
            Input::root,
            CatalogueSource::item_uri,
            pg::json_field(DiscoveryItem::observation, "relative_path")?.alias("relative_path"),
        ))
        .into_query()
        .select_one_as()
        .await?
        .ok_or_else(|| Error::msg("Acquisition does not belong to the saved Demand"))
}

#[derive(db::FromRow)]
pub(super) struct External {
    pub discovery: Document,
    pub observation: Document,
    pub item_uri: String,
}

pub(super) async fn external(
    job: &super::Acquisition,
    assignment: AssignmentId,
) -> Result<External> {
    saved(job, assignment)
        .join(
            "external_input_pins",
            ExternalInputPin::input_id.eq(DiscoveryRun::input_id),
        )
        .filter(
            DiscoveryRun::coverage.is_not_null()
                | ExternalInputPin::producer_namespace.is_not_null(),
        )
        .join(
            "demands",
            Demand::assignment_id.eq(DiscoveryRun::assignment_id),
        )
        .project((
            Demand::input.expr().alias("discovery"),
            pg::call(
                pg::Function::Coalesce,
                (DiscoveryItem::first_observation, DiscoveryItem::observation),
            )?
            .alias("observation"),
            CatalogueSource::item_uri,
        ))
        .into_query()
        .select_one_as()
        .await?
        .ok_or_else(|| Error::msg("External acquisition does not belong to the saved Demand"))
}

#[derive(db::FromRow, Serialize)]
struct Totals {
    run_id: RunId,
    total: i64,
    admitted: i64,
    settled: i64,
    failed: i64,
    partial: i64,
    cancelled: i64,
    discovering: bool,
}

pub(super) async fn status(run: RunId) -> Result<String> {
    let partial = pg::case(
        pg::json_field(Demand::result, "status")?.eq(pg::text_literal("partial")?),
        pg::integer(1),
        pg::null(),
    )?;
    let row: Totals = DiscoveryRun::query()
        .left_join(
            "discovery_items",
            DiscoveryItem::run_id.eq(DiscoveryRun::id),
        )
        .left_join("acquisitions", observation_join())
        .left_join(
            "demands",
            Demand::assignment_id.eq(AcquisitionRow::assignment_id),
        )
        .filter(DiscoveryRun::id.eq(run))
        .group_by([DiscoveryRun::id])
        .project((
            DiscoveryRun::id.expr().alias("run_id"),
            DiscoveryItem::source_id.count().alias("total"),
            AcquisitionRow::source_id.count().alias("admitted"),
            Demand::result.count().alias("settled"),
            Demand::error.count().alias("failed"),
            partial.count().alias("partial"),
            Demand::cancelled_at.count().alias("cancelled"),
            DiscoveryRun::coverage
                .is_null()
                .into_expr()
                .alias("discovering"),
        ))
        .into_query()
        .select_one_as()
        .await?
        .ok_or_else(|| Error::msg("Discovery Run not found"))?;
    let status = if row.discovering {
        "discovering"
    } else if row.failed > 0 {
        "failed"
    } else if row.total != row.settled + row.cancelled {
        "pending"
    } else if row.cancelled > 0 {
        "cancelled"
    } else if row.partial > 0 {
        "partial"
    } else {
        "complete"
    };
    Ok(
        serde_json::json!({"run_id":row.run_id,"total":row.total,"admitted":row.admitted,
        "settled":row.settled,"outstanding":row.admitted-row.settled-row.cancelled,"failed":row.failed,
        "cancelled":row.cancelled,
        "partial":row.partial,"status":status})
        .to_string(),
    )
}

#[derive(db::FromRow)]
struct AcquisitionReceipt {
    source_id: SourceId,
    id: TransactionId,
    assignment_id: AssignmentId,
    result: Option<Document>,
    error: Option<String>,
    cancelled_at: Option<laravel::time::Timestamp>,
}

pub(super) async fn acquisitions(run: RunId, after: &str) -> Result<serde_json::Value> {
    let rows: Vec<AcquisitionReceipt> = AcquisitionRow::query()
        .join(
            "demands",
            Demand::assignment_id.eq(AcquisitionRow::assignment_id),
        )
        .filter(AcquisitionRow::run_id.eq(run))
        .filter(AcquisitionRow::source_id.expr().gt(after))
        .order_by(AcquisitionRow::source_id.asc())
        .limit(101)
        .project((
            AcquisitionRow::source_id,
            AcquisitionRow::transaction_id.expr().alias("id"),
            AcquisitionRow::assignment_id,
            Demand::result,
            Demand::error,
            Demand::cancelled_at,
        ))
        .into_query()
        .select_as()
        .await?;
    let next = (rows.len() > 100).then(|| rows[99].source_id.clone());
    let items = rows
        .into_iter()
        .take(100)
        .map(|row| {
            let result = row
                .result
                .map(|doc| serde_json::from_str::<serde_json::Value>(doc.0.get()))
                .transpose()?;
            let status = match (row.cancelled_at, &row.error, &result) {
                (Some(_), _, _) => Some("cancelled"),
                (_, Some(_), _) => Some("failed"),
                (_, _, None) => Some("pending"),
                (_, _, Some(result)) => result["status"].as_str(),
            };
            Ok::<_, Error>(serde_json::json!({"source_id":row.source_id,"id":row.id,
            "assignment_id":row.assignment_id,"status":status,"result":result,"error":row.error}))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(serde_json::json!({"items":items,"next":next}))
}
