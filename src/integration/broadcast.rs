mod destination;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use laravel::db::{self, IntoExpr, Json, excluded, exists, expr};
use laravel::model::{BelongsTo, HasMany, model};
use laravel::{Error, Result, task};
use laravel_postgres::{self as pg, Insert, ProjectExt, Update};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::catalogue::{Stash, StashId, StashInput};
use crate::identifiers::uuid_ids;
use crate::operations::models::{Assignment, AssignmentId, Demand};
use crate::operations::{self, Attempt, Priority, WorkKey};
use crate::records_and_archives::{AssetObjectId, ItemObjectId, Pin, Vault, VaultId, Version};

use super::models::{
    AcquisitionRow, CatalogueSource, Component, DiscoveryItem, DiscoveryRun, Input,
};
use super::{RootKind, check_configured_roots, filesystem, separate};
use destination::{Destination, Publication, fold};

pub const BROADCAST: &str = "integration.filesystem-broadcast.v1";

uuid_ids!(pub(crate) BroadcastId, SelectionId);
uuid_ids!(BroadcastEntryId, BroadcastNameId);

#[model(table = "broadcasts")]
pub(super) struct Broadcast {
    pub id: BroadcastId,
    pub root: String,
    #[has_many]
    pub selections: HasMany<BroadcastSelection>,
}

#[model(table = "broadcast_selections")]
pub(super) struct BroadcastSelection {
    pub id: SelectionId,
    pub broadcast_id: BroadcastId,
    pub vault_id: VaultId,
    pub assignment_id: Option<AssignmentId>,
    #[belongs_to]
    pub broadcast: BelongsTo<Broadcast>,
    #[belongs_to]
    pub assignment: BelongsTo<Option<Assignment>>,
    #[has_many(foreign_key = "selection_id")]
    entries: HasMany<BroadcastEntry>,
    #[has_many(foreign_key = "selection_id")]
    names: HasMany<BroadcastName>,
}

#[model(table = "broadcast_entries")]
struct BroadcastEntry {
    #[key]
    model_id: BroadcastEntryId,
    selection_id: SelectionId,
    item_id: ItemObjectId,
    item_version: Version,
    asset_id: Option<AssetObjectId>,
    asset_version: Option<Version>,
    path: Option<String>,
    report: Option<Json<Report>>,
    #[belongs_to(foreign_key = "selection_id")]
    selection: BelongsTo<BroadcastSelection>,
}

#[model(table = "broadcast_names")]
struct BroadcastName {
    #[key]
    model_id: BroadcastNameId,
    selection_id: SelectionId,
    folded: String,
    path: String,
    directory: bool,
    #[belongs_to(foreign_key = "selection_id")]
    selection: BelongsTo<BroadcastSelection>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Report {
    path: String,
    sha512: String,
    size: u64,
    status: Publication,
}

pub async fn create_broadcast(root: PathBuf, vault: PathBuf) -> Result<Value> {
    let (root, vault) = task::spawn_blocking(move || {
        let root = filesystem::root_path(root, true)?;
        let vault = filesystem::root_path(vault, true)?;
        separate(&root, &vault)?;
        Ok::<_, Error>((root, vault))
    })
    .await??;
    let root_text = root
        .to_str()
        .ok_or_else(|| Error::msg("Broadcast root must have a UTF-8 name"))?;
    let id = db::transaction(async |tx| {
        check_configured_roots(tx, &root, &vault, root_text, RootKind::Broadcast).await?;
        Insert::new()
            .value(Broadcast::root, root_text)
            .conflict_update(
                &[Broadcast::root.name()],
                None,
                Update::new().expression(Broadcast::root, excluded(Broadcast::root.name())),
                [Broadcast::id],
            )?
            .on(tx)?
            .scalar::<BroadcastId>()
            .await?
            .ok_or_else(|| Error::msg("Broadcast configuration not stored"))
    })
    .await?;
    Ok(
        json!({ "id": id, "kind": "broadcast", "component": "filesystem", "settings": { "root": root_text } }),
    )
}

pub async fn select_stash(
    stash: StashId,
    broadcast: BroadcastId,
    vault_root: PathBuf,
) -> Result<Value> {
    let vault = task::spawn_blocking(move || {
        Ok::<_, Error>(VaultId(
            Vault::open(&vault_root)?.identity().urn().to_owned(),
        ))
    })
    .await??;
    db::transaction(async |tx| {
        if !Stash::query().filter(Stash::id.eq(stash)).exists().await? {
            return Err(Error::msg("Stash not found"));
        }
        let belongs = StashInput::query().filter(StashInput::stash_id.eq(stash));
        let results = Demand::result.is_not_null() & pg::json_field(Demand::input, "vault")?.eq(&vault);
        let external = Input::query().filter(Input::id.eq(StashInput::input_id) & Input::component.eq(Component::External));
        if belongs.clone()
            .join("discovery_runs", DiscoveryRun::input_id.eq(StashInput::input_id))
            .join("acquisitions", AcquisitionRow::run_id.eq(DiscoveryRun::id))
            .join("demands", Demand::assignment_id.eq(AcquisitionRow::assignment_id))
            .filter(results.clone() & exists(external))
            .filter(pg::json_field(Demand::result, "status")?.is_in(["preserved", "partial"]))
            .exists().await?
        {
            return Err(Error::msg("Filesystem Broadcast requires explicit destination paths for external acquisitions"));
        }
        let selection = Insert::new().value(BroadcastSelection::broadcast_id, broadcast)
            .value(BroadcastSelection::vault_id, &vault)
            .returning([BroadcastSelection::id])?.on(tx)?.scalar::<SelectionId>().await?
            .ok_or_else(|| Error::msg("Selection was not saved"))?;
        let item = pg::json_value(Demand::result, "item")?;
        let latest = belongs
            .join("catalogue_sources", CatalogueSource::input_id.eq(StashInput::input_id))
            .join("discovery_items", DiscoveryItem::input_id.eq(CatalogueSource::input_id)
                & DiscoveryItem::source_id.eq(CatalogueSource::source_id))
            .join("acquisitions", AcquisitionRow::run_id.eq(DiscoveryItem::run_id)
                & AcquisitionRow::source_id.eq(DiscoveryItem::source_id))
            .join("demands", Demand::assignment_id.eq(AcquisitionRow::assignment_id))
            .filter(results)
            .order_by(CatalogueSource::item_uri.asc())
            .order_by(Demand::finished_at.desc())
            .order_by(Demand::id.desc())
            .project((expr(selection), pg::json_field(item.clone(), "object_id")?, pg::json_field(item, "version")?));
        let items = Insert::<BroadcastEntry>::from_query(
            &[BroadcastEntry::selection_id.name(), BroadcastEntry::item_id.name(), BroadcastEntry::item_version.name()],
            pg::distinct_on(&latest, [CatalogueSource::item_uri])?,
            [] as [db::Selection; 0],
        )?.on(tx)?.insert().await?.rows_affected();
        Ok(json!({ "id": selection, "items": items }))
    }).await
}

#[derive(Deserialize, Serialize)]
struct Build {
    selection: SelectionId,
}

pub async fn admit_broadcast(selection: SelectionId, priority: Priority) -> Result<Value> {
    let key = WorkKey::new(selection.to_string())?;
    let job = Build { selection };
    db::transaction(async |tx| {
        let current = BroadcastSelection::query()
            .filter(BroadcastSelection::id.eq(selection))
            .lock_for_update()
            .select_column(BroadcastSelection::assignment_id);
        let current = pg::compile(&current)?
            .on(tx)?
            .scalar::<Option<AssignmentId>>()
            .await?
            .ok_or_else(|| Error::msg("Frozen selection not found"))?;
        if let Some(assignment) = current
            && Demand::query()
                .filter(Demand::assignment_id.eq(assignment) & Demand::result.is_not_null())
                .exists()
                .await?
        {
            return Ok(json!({"selection_id":selection,"assignment_id":assignment}));
        }
        let assignment = operations::admit_saved(
            tx,
            BROADCAST,
            &key,
            &serde_json::to_string(&job)?,
            priority,
            None,
        )
        .await?;
        Update::new()
            .set(BroadcastSelection::assignment_id, assignment)
            .filter(BroadcastSelection::id.eq(selection))
            .statement()?
            .on(tx)?
            .update()
            .await?;
        Ok(json!({"selection_id":selection,"assignment_id":assignment}))
    })
    .await
}

#[derive(db::FromRow)]
struct BuildTarget {
    vault_id: VaultId,
    root: String,
}

pub async fn build(attempt: &Attempt, vault_root: PathBuf) -> Result<Value> {
    let job: Build = serde_json::from_str(attempt.input())?;
    let selection = job.selection;
    let target = BroadcastSelection::query()
        .join(
            "broadcasts",
            Broadcast::id.eq(BroadcastSelection::broadcast_id),
        )
        .filter(
            BroadcastSelection::id.eq(selection)
                & BroadcastSelection::assignment_id.eq(attempt.assignment()),
        )
        .project((BroadcastSelection::vault_id, Broadcast::root));
    let BuildTarget { vault_id, root } = pg::compile(&target)?
        .query()?
        .select_one_as()
        .await?
        .ok_or_else(|| Error::msg("Broadcast does not belong to this Assignment"))?;
    let (vault, output) = supervised(attempt, move || {
        let output = filesystem::root_path(PathBuf::from(root), true)?;
        let vault_root = filesystem::root_path(vault_root, false)?;
        separate(&output, &vault_root)?;
        let vault = Vault::open(&vault_root)?;
        if vault.identity().urn() != vault_id.0 {
            return Err(Error::msg(
                "Configured Vault changed since the selection was frozen",
            ));
        }
        Ok((Arc::new(vault), Arc::new(Destination::open(output)?)))
    })
    .await?;
    let mut renew = tokio::time::interval(operations::ATTEMPT_LEASE / 3);
    let deadline = tokio::time::Instant::now() + operations::ATTEMPT_LEASE;
    while !output.try_lock()? {
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(100)) => {},
            _ = renew.tick() => operations::renew(attempt, operations::ATTEMPT_LEASE).await?,
            _ = tokio::time::sleep_until(deadline) => {
                return Err(Error::msg("Broadcast destination remained busy"));
            }
        }
    }
    operations::checkpoint(attempt, async |tx| {
        BroadcastName::query()
            .filter(BroadcastName::selection_id.eq(selection))
            .delete()
            .await?;
        Update::new()
            .expression(BroadcastEntry::report, pg::null())
            .filter(BroadcastEntry::selection_id.eq(selection))
            .statement()?
            .on(tx)?
            .update()
            .await?;
        Ok(())
    })
    .await?;
    plan(attempt, selection, &vault, &output).await?;
    let files = publish(attempt, selection, &vault, &output).await?;
    Ok(json!({"selection_id":selection,"files":files,"status":"complete"}))
}

async fn plan(
    attempt: &Attempt,
    selection: SelectionId,
    vault: &Arc<Vault>,
    output: &Arc<Destination>,
) -> Result<()> {
    #[derive(db::FromRow)]
    struct FrozenItem {
        item_id: ItemObjectId,
        item_version: Version,
    }
    let mut after = String::new();
    loop {
        let query = entry_page(selection, &after, 100)
            .project((BroadcastEntry::item_id, BroadcastEntry::item_version));
        let rows = pg::compile(&query)?
            .query()?
            .select_as::<FrozenItem>()
            .await?;
        let Some(last) = rows.last() else {
            return Ok(());
        };
        after.clone_from(&last.item_id.0);
        let archive = vault.clone();
        let destination = output.clone();
        let plan = supervised(attempt, move || {
            rows.into_iter()
                .map(|row| plan_entry(&archive, &destination, row.item_id, row.item_version))
                .collect::<Result<Vec<_>>>()
        })
        .await?;
        operations::checkpoint(attempt, async |tx| {
            for row in plan {
                let names = names(&row.path).map(|name| {
                    Insert::new()
                        .value(BroadcastName::selection_id, selection)
                        .value(BroadcastName::folded, name.folded)
                        .value(BroadcastName::path, name.path)
                        .value(BroadcastName::directory, name.directory)
                });
                let names = Insert::batch(names)?
                    .ok_or_else(|| Error::msg("Broadcast path has no name"))?;
                let incoming_path = excluded(BroadcastName::path.name());
                let accepted = names
                    .conflict_update(
                        &[
                            BroadcastName::selection_id.name(),
                            BroadcastName::folded.name(),
                        ],
                        None,
                        Update::new()
                            .expression(BroadcastName::path, incoming_path.clone())
                            .filter(
                                db::Condition::from(BroadcastName::directory.expr())
                                    & db::Condition::from(excluded(
                                        BroadcastName::directory.name(),
                                    ))
                                    & BroadcastName::path.expr().eq(incoming_path),
                            ),
                        [] as [db::Selection; 0],
                    )?
                    .on(tx)?
                    .insert()
                    .await?
                    .rows_affected();
                if accepted != row.path.split('/').count() as u64 {
                    return Err(Error::msg(
                        "Duplicate, case-folding or file/directory destination collision",
                    ));
                }
                Update::new()
                    .set(BroadcastEntry::asset_id, AssetObjectId(row.pin.object_id))
                    .set(BroadcastEntry::asset_version, row.pin.version)
                    .set(BroadcastEntry::path, row.path)
                    .filter(
                        BroadcastEntry::selection_id.eq(selection)
                            & BroadcastEntry::item_id.eq(&row.item),
                    )
                    .statement()?
                    .on(tx)?
                    .update()
                    .await?;
            }
            Ok(())
        })
        .await?;
    }
}

fn entry_page(selection: SelectionId, after: &str, limit: u64) -> db::Builder<BroadcastEntry> {
    BroadcastEntry::query()
        .filter(
            BroadcastEntry::selection_id.eq(selection) & BroadcastEntry::item_id.expr().gt(after),
        )
        .order_by(BroadcastEntry::item_id.asc())
        .limit(limit)
}

async fn publish(
    attempt: &Attempt,
    selection: SelectionId,
    vault: &Arc<Vault>,
    output: &Arc<Destination>,
) -> Result<u64> {
    #[derive(db::FromRow)]
    struct PlannedFile {
        item_id: ItemObjectId,
        asset_id: AssetObjectId,
        asset_version: Version,
        path: String,
    }
    let mut after = String::new();
    let mut files = 0_u64;
    loop {
        let query = entry_page(selection, &after, 100).project((
            BroadcastEntry::item_id,
            BroadcastEntry::asset_id,
            BroadcastEntry::asset_version,
            BroadcastEntry::path,
        ));
        let rows = pg::compile(&query)?
            .query()?
            .select_as::<PlannedFile>()
            .await?;
        if rows.is_empty() {
            return Ok(files);
        }
        for PlannedFile {
            item_id,
            asset_id,
            asset_version,
            path,
        } in rows
        {
            let archive = vault.clone();
            let destination = output.clone();
            let path_for_copy = path.clone();
            let staged = supervised(attempt, move || {
                let (stream, evidence) =
                    archive.read_asset_file(&asset_id.0, asset_version, "data.bin")?;
                destination.stage(&path_for_copy, stream, evidence)
            })
            .await?;
            operations::checkpoint(attempt, async |tx| {
                let status = staged.publish(output, &path)?;
                let report = serde_json::to_string(&Report {
                    path,
                    status,
                    size: staged.evidence.size,
                    sha512: staged.evidence.digest,
                })?;
                Update::new()
                    .expression(BroadcastEntry::report, pg::json_text(Some(&report)))
                    .filter(
                        BroadcastEntry::selection_id.eq(selection)
                            & BroadcastEntry::item_id.eq(&item_id),
                    )
                    .statement()?
                    .on(tx)?
                    .update()
                    .await?;
                Ok(())
            })
            .await?;
            after = item_id.0;
            files += 1;
        }
    }
}

async fn supervised<T: Send + 'static>(
    attempt: &Attempt,
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    operations::renew(attempt, operations::ATTEMPT_LEASE).await?;
    let mut work = task::spawn_blocking(work);
    loop {
        tokio::select! {
            result = &mut work => return result?,
            _ = tokio::time::sleep(operations::ATTEMPT_LEASE / 3) => {
                if let Err(error) = operations::renew(attempt, operations::ATTEMPT_LEASE).await {
                    let _ = work.await;
                    return Err(error);
                }
            }
        }
    }
}

#[derive(Deserialize)]
struct Provenance {
    version: u32,
    path: String,
    outcome: String,
    input_id: String,
    root: String,
}

struct Entry {
    item: ItemObjectId,
    path: String,
    pin: Pin,
}

fn plan_entry(
    vault: &Vault,
    output: &Destination,
    item: ItemObjectId,
    version: Version,
) -> Result<Entry> {
    let (_, record) = vault.read_item(&item.0, Some(version))?;
    let provenance: Provenance = serde_json::from_value(
        record
            .metadata
            .get("stashd.filesystem.source")
            .cloned()
            .ok_or_else(|| Error::msg("Missing archived Filesystem source provenance"))?,
    )?;
    if provenance.version != 1
        || provenance.outcome != "complete"
        || !filesystem::valid_relative(&provenance.path)
        || uuid::Uuid::parse_str(&provenance.input_id).is_err()
        || !Path::new(&provenance.root).is_absolute()
    {
        return Err(Error::msg("Invalid archived Filesystem source provenance"));
    }
    let [pin] = record.pins.as_slice() else {
        return Err(Error::msg(
            "Filesystem publication requires one exact Asset pin",
        ));
    };
    let asset = vault.read_asset(&pin.object_id, pin.version)?;
    if asset.item_object_id != item.0
        || asset.files.len() != 1
        || !asset.files.contains_key("data.bin")
    {
        return Err(Error::msg(
            "Filesystem publication requires one verified local representation",
        ));
    }
    output.preflight(&provenance.path)?;
    Ok(Entry {
        item,
        path: provenance.path,
        pin: pin.clone(),
    })
}

struct Name<'a> {
    folded: String,
    path: &'a str,
    directory: bool,
}

fn names(path: &str) -> impl Iterator<Item = Name<'_>> {
    path.match_indices('/')
        .map(|(end, _)| Name {
            folded: fold(&path[..end]),
            path: &path[..end],
            directory: true,
        })
        .chain([Name {
            folded: fold(path),
            path,
            directory: false,
        }])
}

pub async fn broadcast_status(selection: SelectionId, after: &str) -> Result<Value> {
    #[derive(db::FromRow)]
    struct SelectionStatus {
        complete: bool,
        failed: bool,
    }
    #[derive(db::FromRow)]
    struct SavedReport {
        item_id: ItemObjectId,
        report: Json<Report>,
    }
    let demands = Demand::query().filter(
        Demand::assignment_id
            .expr()
            .eq(BroadcastSelection::assignment_id),
    );
    let query = BroadcastSelection::query()
        .filter(BroadcastSelection::id.eq(selection))
        .project((
            exists(demands.clone().filter(Demand::result.is_not_null()))
                .into_expr()
                .alias("complete"),
            exists(demands.filter(Demand::error.is_not_null()))
                .into_expr()
                .alias("failed"),
        ));
    let saved = pg::compile(&query)?
        .query()?
        .select_one_as::<SelectionStatus>()
        .await?
        .ok_or_else(|| Error::msg("Frozen selection not found"))?;
    let status = match saved {
        SelectionStatus { complete: true, .. } => "complete",
        SelectionStatus { failed: true, .. } => "failed",
        _ => "pending",
    };
    let mut rows = Vec::new();
    if saved.complete {
        let query = entry_page(selection, after, 101)
            .project((BroadcastEntry::item_id, BroadcastEntry::report));
        rows = pg::compile(&query)?
            .query()?
            .select_as::<SavedReport>()
            .await?;
    }
    let next = (rows.len() > 100).then(|| rows[99].item_id.clone());
    let reports: Vec<_> = rows.into_iter().take(100).map(|row| row.report.0).collect();
    Ok(json!({"selection_id":selection,"status":status,"items":reports,"next":next}))
}
