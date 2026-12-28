mod acquisition;
mod broadcast;
pub(crate) mod external;
mod filesystem;
pub(crate) mod models;

pub use acquisition::{
    ACQUISITION, EXTERNAL_ACQUISITION, acquire, acquire_external, acquisition_status, acquisitions,
    admit_acquisition,
};
pub(crate) use acquisition::{
    custody_backed, custody_failure_kind, reconcile_acquisition, resume_stopped, retry_missing,
};
pub use broadcast::{
    BROADCAST, admit_broadcast, broadcast_status, build, create_broadcast, select_stash,
};
pub(crate) use broadcast::{BroadcastId, SelectionId};
pub(crate) use external::DiscoveryImport;
pub use external::{EXTERNAL_DISCOVERY, configure_external, discover_external};

use std::path::{Path, PathBuf};

use laravel::db::{self, AnyTransaction, IntoExpr, excluded, union_all};
use laravel::model::Model;
use laravel::{Error, Result, task};
use laravel_postgres::{self as pg, Insert, ProjectExt, SelectExt, Update, Wait};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json, value::RawValue};
use uuid::Uuid;

use crate::catalogue;
use crate::event_management::{
    DiscoveryCheckpointCommitted, DiscoveryCoverage, DiscoveryRunCompleted,
};
use crate::operations::models::{Assignment, AssignmentId, Demand, Document, JobType};
use crate::operations::{self, Attempt, Outcome, Priority, WorkKey};
use crate::records_and_archives::custody::progressive::DiscoveryObservation;

use models::{
    CatalogueSource, Component, DiscoveryItem, DiscoveryRun, Input, InputId, RunId, SourceId,
};

pub const DISCOVERY: &str = "integration.filesystem-discovery.v1";

pub async fn create_filesystem_input(
    root: PathBuf,
    vault: PathBuf,
    restore: Option<InputId>,
) -> Result<Value> {
    if let Some(id) = restore
        && Input::query().filter(Input::id.eq(id)).exists().await?
    {
        return Err(Error::msg("This Filesystem Input is already configured"));
    }
    let (root, vault, claims) = task::spawn_blocking(move || {
        let root = filesystem::root_path(root, false)?;
        let vault = filesystem::root_path(vault, true)?;
        separate(&root, &vault)?;
        let claims = restore
            .map(|id| {
                let archive = crate::records_and_archives::Vault::open(&vault)?;
                crate::records_and_archives::custody::Client::finish_filesystem_captures(
                    &archive, id.0,
                )?;
                archive.restore_filesystem_claims(&id.to_string(), filesystem::valid_relative)
            })
            .transpose()?;
        Ok::<_, Error>((root, vault, claims))
    })
    .await??;
    let root_text = root
        .to_str()
        .ok_or_else(|| Error::msg("Input root must have a UTF-8 name"))?;
    let id = db::transaction(async |tx| {
        check_configured_roots(tx, &root, &vault, root_text, RootKind::Input).await?;
        let insert = Insert::new()
            .value(Input::component, Component::Filesystem)
            .value(Input::root, root_text);
        if let Some((id, claims)) = restore.zip(claims.as_ref()) {
            insert
                .value(Input::id, id)
                .statement()?
                .on(tx)?
                .insert()
                .await?;
            catalogue::restore_filesystem(tx, id, claims).await?;
            return Ok(id);
        }
        insert
            .conflict_update(
                &[Input::root.name()],
                None,
                Update::new().expression(Input::root, excluded(Input::root.name())),
                [Input::id],
            )?
            .on(tx)?
            .scalar::<InputId>()
            .await?
            .ok_or_else(|| Error::msg("Input configuration not stored"))
    })
    .await?;
    Ok(
        json!({ "id": id, "kind": "input", "component": "filesystem", "settings": { "root": root_text } }),
    )
}

enum RootKind {
    Input,
    Broadcast,
}

async fn check_configured_roots(
    tx: &mut AnyTransaction<'_>,
    root: &Path,
    vault: &Path,
    text: &str,
    kind: RootKind,
) -> Result<()> {
    use broadcast::Broadcast;

    pg::share_row_exclusive(&[Input::META.table, Broadcast::META.table])?
        .on(tx)?
        .statement()
        .await?;
    let inputs = Input::query().select_column(Input::root);
    let broadcasts = Broadcast::query().select_column(Broadcast::root);
    let roots = match kind {
        RootKind::Input => union_all([inputs.filter(Input::root.ne(text)), broadcasts]),
        RootKind::Broadcast => union_all([
            broadcasts.filter(Broadcast::root.ne(text)),
            inputs.filter(Input::root.is_not_null()),
        ]),
    };
    for other in pg::compile(&roots)?.on(tx)?.select_as::<String>().await? {
        separate(root, Path::new(&other))?;
        separate(vault, Path::new(&other))?;
    }
    Ok(())
}

fn separate(left: &Path, right: &Path) -> Result<()> {
    if left.starts_with(right) || right.starts_with(left) {
        return Err(Error::msg(
            "Input, Vault and other configured roots must be disjoint",
        ));
    }
    Ok(())
}

#[derive(Deserialize, Serialize)]
struct Discovery {
    run: RunId,
    input: InputId,
    root: PathBuf,
    vault: PathBuf,
}

#[derive(db::FromRow)]
struct ExistingDiscovery {
    run: RunId,
    assignment: AssignmentId,
    active: bool,
    job_type: JobType,
    work_key: WorkKey,
    input: Document,
}

pub async fn admit_discovery(
    input: InputId,
    vault: impl FnOnce() -> Result<PathBuf>,
    intent: Intent,
    priority: Priority,
) -> Result<Value> {
    db::transaction(async |tx| {
        let configured = Input::query()
            .filter(Input::id.eq(input))
            .no_key_update_of(Input::META.table, Wait::Block)?
            .on(tx)?
            .select_one_as::<Input>()
            .await?
            .ok_or_else(|| Error::msg("Input not found"))?;
        let active = Assignment::ended_at.is_null();
        let runs = DiscoveryRun::query()
            .join(
                "assignments",
                Assignment::id.eq(DiscoveryRun::assignment_id),
            )
            .filter(DiscoveryRun::input_id.eq(input));
        let existing = runs
            .clone()
            .join("demands", Demand::assignment_id.eq(Assignment::id))
            .filter(DiscoveryRun::intent.eq(intent))
            .filter(
                (DiscoveryRun::coverage.is_null() & DiscoveryRun::abandoned_at.is_null())
                    | active.clone(),
            )
            .project((
                DiscoveryRun::id.expr().alias("run"),
                Assignment::id.expr().alias("assignment"),
                active.clone().into_expr().alias("active"),
                Assignment::job_type,
                Assignment::work_key,
                Demand::input,
            ));
        let existing = pg::compile(&existing)?
            .on(tx)?
            .select_one_as::<ExistingDiscovery>()
            .await?;
        let (run, kind, key, job) = match existing {
            Some(existing) if existing.active => {
                operations::promote_assignment(tx, existing.assignment, priority).await?;
                return Ok(json!({ "run_id": existing.run, "assignment_id": existing.assignment }));
            }
            Some(existing) => (
                existing.run,
                existing.job_type.0,
                existing.work_key,
                existing.input.0,
            ),
            None => {
                let run = RunId(Uuid::new_v4());
                let (kind, job) = match configured.component {
                    Component::Filesystem => {
                        if intent != Intent::Complete {
                            return Err(Error::msg("Filesystem currently supports complete scans"));
                        }
                        let root = configured
                            .root
                            .ok_or_else(|| Error::msg("Missing Filesystem root"))?;
                        (
                            DISCOVERY,
                            serde_json::value::to_raw_value(&Discovery {
                                run,
                                input,
                                vault: vault()?,
                                root: root.into(),
                            })?,
                        )
                    }
                    Component::External => (
                        EXTERNAL_DISCOVERY,
                        serde_json::value::to_raw_value(
                            &external::job(tx, input, run, intent).await?,
                        )?,
                    ),
                };
                (
                    run,
                    kind.into(),
                    WorkKey::new(format!("{input}/{}", intent.as_str()))?,
                    job,
                )
            }
        };
        // Freeze separate mode intent now; serialize execution while both modes
        // share a completed refresh baseline. The Input row serializes admission.
        let predecessor = runs
            .filter(DiscoveryRun::intent.ne(intent))
            .filter(active)
            .select_column(Assignment::id);
        let predecessor = pg::compile(&predecessor)?
            .on(tx)?
            .scalar::<AssignmentId>()
            .await?;
        let assignment =
            operations::admit_saved(tx, &kind, &key, job.get(), priority, predecessor).await?;
        Insert::new()
            .value(DiscoveryRun::id, run)
            .value(DiscoveryRun::input_id, input)
            .value(DiscoveryRun::assignment_id, assignment)
            .value(DiscoveryRun::intent, intent)
            .conflict_update(
                &[DiscoveryRun::id.name()],
                None,
                Update::new().expression(
                    DiscoveryRun::assignment_id,
                    excluded(DiscoveryRun::assignment_id.name()),
                ),
                [] as [db::Selection; 0],
            )?
            .on(tx)?
            .insert()
            .await?;
        Ok(json!({ "run_id": run, "assignment_id": assignment }))
    })
    .await
}

pub(crate) async fn abandon_discovery(
    tx: &mut AnyTransaction<'_>,
    assignment: AssignmentId,
) -> Result<()> {
    let changed = Update::new()
        .expression(DiscoveryRun::abandoned_at, pg::clock())
        .filter(
            DiscoveryRun::assignment_id.eq(assignment)
                & DiscoveryRun::coverage.is_null()
                & DiscoveryRun::abandoned_at.is_null(),
        )
        .statement()?
        .on(tx)?
        .update()
        .await?;
    if changed != 1 {
        return Err(Error::msg(
            "Discovery already committed terminal coverage or has no open Run",
        ));
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, laravel::Enum)]
#[serde(rename_all = "lowercase")]
pub enum Intent {
    Complete,
    Refresh,
}

impl Intent {
    fn as_str(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Refresh => "refresh",
        }
    }
}

impl std::str::FromStr for Intent {
    type Err = Error;
    fn from_str(value: &str) -> Result<Self> {
        match value {
            "complete" => Ok(Self::Complete),
            "refresh" => Ok(Self::Refresh),
            _ => Err(Error::msg("Expected complete or refresh")),
        }
    }
}

pub async fn discover(attempt: &Attempt) -> Result<Outcome<Value>> {
    let job: Discovery = serde_json::from_str(attempt.input())?;
    let run = job.run;
    let saved = current_run(run, attempt.assignment())
        .await?
        .ok_or_else(|| Error::msg("Discovery Run no longer belongs to this Assignment"))?;
    if let Some(coverage) = saved.coverage {
        return Ok(Outcome::Succeeded(
            json!({"run_id": run, "coverage": serde_json::from_str::<Value>(coverage.0.get())? }),
        ));
    }
    let mut expected = saved.continuation;
    let saved = expected
        .as_ref()
        .map(|json| serde_json::from_str(json))
        .transpose()?;
    let root = job.root.clone();
    let vault = job.vault.clone();
    let mut scanner = task::spawn_blocking(move || {
        let vault = filesystem::root_path(vault, true)?;
        separate(&root, &vault)?;
        filesystem::Scan::resume(root, saved)
    })
    .await??;
    loop {
        let (cursor, observations, progress) = task::spawn_blocking(move || {
            let (observations, progress) = scanner.next_batch()?;
            Ok::<_, Error>((scanner, observations, progress))
        })
        .await??;
        scanner = cursor;
        let (continuation, cover) = match &progress {
            filesystem::Progress::More(cursor) => (Some(serde_json::to_string(cursor)?), None),
            filesystem::Progress::Finished(coverage) => {
                (None, Some(serde_json::value::to_raw_value(coverage)?))
            }
        };
        let observations = observations
            .into_iter()
            .map(|item| Observation::new(SourceId(item.id.clone()), &item))
            .collect::<Result<Vec<_>>>()?;
        operations::renew(attempt, operations::ATTEMPT_LEASE).await?;
        save_batch(
            attempt,
            Batch {
                run,
                input: job.input,
                expected: &expected,
                observations: &observations,
                continuation: &continuation,
                coverage: cover.as_deref(),
                refresh: None,
                expectations: &[],
                progressive: false,
            },
        )
        .await?;
        expected = continuation;
        if let filesystem::Progress::Finished(coverage) = progress {
            return Ok(Outcome::Succeeded(
                json!({"run_id": run, "coverage": coverage}),
            ));
        }
        crate::records_and_archives::publication_boundary("discovery-checkpoint-accepted");
        if operations::pause_requested(attempt).await? {
            return Ok(Outcome::Paused);
        }
    }
}

async fn current_run(run: RunId, assignment: AssignmentId) -> Result<Option<DiscoveryRun>> {
    DiscoveryRun::query()
        .filter(DiscoveryRun::id.eq(run) & DiscoveryRun::assignment_id.eq(assignment))
        .first()
        .await
}

struct Batch<'a> {
    run: RunId,
    input: InputId,
    expected: &'a Option<String>,
    observations: &'a [Observation],
    continuation: &'a Option<String>,
    coverage: Option<&'a RawValue>,
    refresh: Option<&'a Option<external::EncodedToken>>,
    expectations: &'a [(String, DiscoveryObservation)],
    progressive: bool,
}

#[derive(Debug)]
pub(crate) struct DiscoveryRejected(pub String);

impl std::fmt::Display for DiscoveryRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DiscoveryRejected {}

struct Observation {
    source: SourceId,
    wire: Box<RawValue>,
}

impl Observation {
    fn new(source: SourceId, wire: &impl Serialize) -> Result<Self> {
        Ok(Self {
            source,
            wire: serde_json::value::to_raw_value(wire)?,
        })
    }
}

async fn save_batch(attempt: &Attempt, update: Batch<'_>) -> Result<()> {
    let Batch {
        run,
        input,
        expected,
        observations,
        continuation,
        coverage,
        refresh,
        expectations,
        progressive,
    } = update;
    #[derive(Deserialize)]
    struct Coverage {
        kind: DiscoveryCoverage,
    }
    let coverage = coverage.map(RawValue::get);
    let terminal = coverage.map(serde_json::from_str::<Coverage>).transpose()?;
    let checkpoint = operations::checkpoint(attempt, async |tx| {
        let checkpoint = Update::new()
            .set(DiscoveryRun::continuation, continuation)
            .expression(DiscoveryRun::coverage, pg::json_text(coverage))
            .expression(DiscoveryRun::batches, DiscoveryRun::batches.expr() + 1_i32)
            .filter(
                DiscoveryRun::id.eq(run)
                    & DiscoveryRun::assignment_id.eq(attempt.assignment())
                    & DiscoveryRun::coverage.is_null()
                    & DiscoveryRun::abandoned_at.is_null()
                    & !DiscoveryRun::continuation.is_distinct_from(expected),
            )
            .returning([DiscoveryRun::batches])?
            .on(tx)?
            .scalar::<i32>()
            .await?
            .ok_or_else(|| {
                Error::msg("Discovery batch no longer belongs to the active checkpoint")
            })?;
        catalogue::observe(tx, input, observations.iter().map(|item| &item.source)).await?;
        let rows = observations.iter().map(|item| {
            Insert::new()
                .value(DiscoveryItem::run_id, run)
                .value(DiscoveryItem::input_id, input)
                .value(DiscoveryItem::source_id, &item.source)
                .expression(
                    DiscoveryItem::observation,
                    pg::json_text(Some(item.wire.get())),
                )
                .expression(
                    DiscoveryItem::first_observation,
                    pg::json_text(progressive.then_some(item.wire.get())),
                )
        });
        if let Some(batch) = Insert::batch(rows)? {
            batch
                .conflict_update(
                    &[
                        DiscoveryItem::run_id.name(),
                        DiscoveryItem::source_id.name(),
                    ],
                    None,
                    Update::new().expression(
                        DiscoveryItem::observation,
                        excluded(DiscoveryItem::observation.name()),
                    ),
                    [] as [db::Selection; 0],
                )?
                .on(tx)?
                .insert()
                .await?;
        }
        if !expectations.is_empty() {
            external::save_expectations(tx, run, expectations).await?;
        }
        if let Some(refresh) = refresh {
            external::save_refresh(tx, input, refresh).await?;
        }
        Ok(checkpoint)
    })
    .await?;

    // Listener failures must not turn an accepted batch into a failed RPC acknowledgement.
    let dispatched = match terminal {
        Some(Coverage { kind }) => {
            laravel::event::dispatch(DiscoveryRunCompleted {
                run_id: run.to_string(),
                coverage: kind,
            })
            .await
        }
        None => {
            laravel::event::dispatch(DiscoveryCheckpointCommitted {
                run_id: run.to_string(),
                checkpoint,
            })
            .await
        }
    };
    if dispatched.is_err() {
        tracing::warn!(
            %run,
            "Accepted discovery event could not be delivered to its listener"
        );
    }
    Ok(())
}

pub async fn discovery_status(run: RunId) -> Result<String> {
    #[derive(db::FromRow, Serialize)]
    struct Status {
        id: RunId,
        input_id: InputId,
        assignment_id: AssignmentId,
        #[serde(skip)]
        cancelled: bool,
        #[serde(skip)]
        abandoned: bool,
        coverage: Option<Document>,
        batches: i32,
        continuation: Option<String>,
        items: i64,
    }
    let count = DiscoveryItem::query()
        .filter(DiscoveryItem::run_id.eq(DiscoveryRun::id))
        .select_column(db::col("*").count());
    let query = DiscoveryRun::query()
        .join(
            "assignments",
            Assignment::id.eq(DiscoveryRun::assignment_id),
        )
        .filter(DiscoveryRun::id.eq(run))
        .project((
            DiscoveryRun::id,
            DiscoveryRun::input_id,
            DiscoveryRun::assignment_id,
            Assignment::cancelled_at
                .is_not_null()
                .into_expr()
                .alias("cancelled"),
            DiscoveryRun::abandoned_at
                .is_not_null()
                .into_expr()
                .alias("abandoned"),
            DiscoveryRun::coverage,
            DiscoveryRun::batches,
            DiscoveryRun::continuation,
            count.alias("items"),
        ));
    let saved = pg::compile(&query)?
        .query()?
        .select_one_as::<Status>()
        .await?
        .ok_or_else(|| Error::msg("Discovery Run not found"))?;
    let status = match &saved {
        Status {
            cancelled: true, ..
        } => "cancelled",
        Status {
            abandoned: true, ..
        } => "cancelling",
        Status {
            coverage: Some(_), ..
        } => "finished",
        _ => "running",
    };
    #[derive(Serialize)]
    struct Reply {
        #[serde(flatten)]
        saved: Status,
        status: &'static str,
    }
    Ok(serde_json::to_string(&Reply { saved, status })?)
}

pub async fn discoveries(run: RunId, after: &str) -> Result<Value> {
    #[derive(db::FromRow)]
    struct Discovered {
        source_id: SourceId,
        observation: Document,
        item_uri: String,
    }
    let query = DiscoveryItem::query()
        .join(
            "catalogue_sources",
            CatalogueSource::input_id.eq(DiscoveryItem::input_id)
                & CatalogueSource::source_id.eq(DiscoveryItem::source_id),
        )
        .filter(DiscoveryItem::run_id.eq(run))
        .filter(DiscoveryItem::source_id.expr().gt(after))
        .order_by(DiscoveryItem::source_id.asc())
        .limit(101)
        .project((
            DiscoveryItem::source_id,
            DiscoveryItem::observation,
            CatalogueSource::item_uri,
        ));
    let rows = pg::compile(&query)?
        .query()?
        .select_as::<Discovered>()
        .await?;
    let next = (rows.len() > 100).then(|| rows[99].source_id.clone());
    let items = rows
        .into_iter()
        .take(100)
        .map(|row| {
            let observation: Value = serde_json::from_str(row.observation.0.get())?;
            Ok(json!({"source_id": row.source_id, "item_uri": row.item_uri, "observation": observation}))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(json!({"items": items, "next": next }))
}
