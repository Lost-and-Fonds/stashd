//! No Vault handle or worker authority is available to these queries. A verified
//! snapshot is a point-in-time observation, not a statement of current fixity.
use super::error;
use crate::catalogue::{Stash, StashId, StashInput};
use crate::integration::{
    Intent,
    external::ExternalInputPin,
    models::{
        CatalogueSource, Component, DiscoveryItem, DiscoveryRun, Input, InputId, RunId, SourceId,
    },
};
use crate::operations::{
    AssignmentId,
    models::{Assignment, Document},
};
use crate::records_and_archives::{
    ItemObjectId, VaultId, Version, item_id,
    projection::{ArchiveItem, ArchivePin, ArchiveSnapshot},
};
use laravel::config::Section;
use laravel::db::{self, IntoExpr, col};
use laravel::http::{Json, Request, Response};
use laravel::routing::Router;
use laravel::{Error, Result};
use laravel_postgres::{self as pg, ProjectExt};
use serde::Serialize;
use serde_json::{Value, json};
use uuid::Uuid;
mod evidence;

const LIMIT: u64 = 25;
#[derive(Clone, Section)]
struct BrowserConfig {
    #[env("STASHD_BROWSER_VAULT")]
    vault: Option<String>,
}

pub(super) fn routes(r: &mut Router) {
    r.get("/api/v1/stashes", stashes);
    r.get("/api/v1/stashes/{id}", catalogue);
    r.get("/api/v1/vault", vault);
    r.get("/api/v1/items/{id}", detail);
}

#[derive(Serialize)]
struct Snapshot {
    vault: VaultId,
    indexed_at: Option<String>,
    incidents: Option<i64>,
    state: &'static str,
}
impl Snapshot {
    async fn load(config: &BrowserConfig) -> Result<Self> {
        let vault = VaultId(
            config
                .vault
                .clone()
                .ok_or_else(|| Error::msg("Browser Vault not configured"))?,
        );
        let mut result = Self {
            vault,
            indexed_at: None,
            incidents: None,
            state: "missing",
        };
        if let Some(s) = ArchiveSnapshot::query()
            .filter(ArchiveSnapshot::vault_id.eq(&result.vault))
            .first()
            .await?
        {
            result.indexed_at = Some(s.indexed_at.to_string());
            result.incidents = Some(s.incidents);
            result.state = if s.incidents > 0 {
                "partial"
            } else if laravel::now().timestamp().as_second() - s.indexed_at.as_second() > 86400 {
                "stale"
            } else {
                "snapshot"
            };
        }
        Ok(result)
    }
}

// Only canonical positive decimal page/version parameters are accepted. No
// browser-supplied paths, provider identifiers, sort expressions or limits.
pub(super) fn params(req: &Request, versions: bool) -> Option<(u64, Option<Version>)> {
    let mut page = None;
    let mut version = None;
    if let Some(q) = req.uri().query() {
        for p in q.split('&') {
            let (k, v) = p.split_once('=')?;
            match k {
                "page" if page.is_none() => {
                    let n: u64 = v.parse().ok()?;
                    if !(1..=100000).contains(&n) || n.to_string() != v {
                        return None;
                    }
                    page = Some(n);
                }
                "version" if versions && version.is_none() => version = Some(v.parse().ok()?),
                _ => return None,
            }
        }
    }
    Some((page.unwrap_or(1), version))
}
fn ok(data: Value) -> Response {
    Response::new(Json(data))
}

#[derive(db::FromRow, Serialize)]
struct Summary {
    id: StashId,
    name: String,
    inputs: i64,
    known: i64,
    preserved: i64,
}
async fn summaries(vault: &VaultId, id: Option<StashId>, page: u64) -> Result<Vec<Summary>> {
    let inputs = StashInput::query()
        .filter(StashInput::stash_id.eq(Stash::id))
        .select_column(col("*").count());
    let members = CatalogueSource::query()
        .join(
            "stash_inputs",
            StashInput::input_id.eq(CatalogueSource::input_id),
        )
        .filter(StashInput::stash_id.eq(Stash::id));
    let known = members.clone().select_column(col("*").count());
    let preserved = members
        .join(
            "archive_items",
            ArchiveItem::uri.eq(CatalogueSource::item_uri),
        )
        .filter(ArchiveItem::vault_id.eq(vault))
        .filter(ArchiveItem::head.eq(true))
        .select_column(col("*").count());
    let mut stashes = Stash::query();
    if let Some(id) = id {
        stashes = stashes.filter(Stash::id.eq(id));
    }
    let q = stashes
        .order_by(Stash::id.asc())
        .limit(LIMIT + 1)
        .offset((page - 1) * LIMIT)
        .project((
            Stash::id,
            Stash::name,
            inputs.alias("inputs"),
            known.alias("known"),
            preserved.alias("preserved"),
        ));
    pg::compile(&q)?.query()?.select_as().await
}
async fn stashes(config: Section<BrowserConfig>, req: Request) -> Result<Response> {
    let Some((page, _)) = params(&req, false) else {
        return Ok(error(400));
    };
    let snapshot = Snapshot::load(&config).await?;
    let mut rows = summaries(&snapshot.vault, None, page).await?;
    let more = rows.len() > LIMIT as usize;
    rows.truncate(LIMIT as usize);
    Ok(ok(json!({"snapshot":snapshot,"stashes":rows,"more":more})))
}

#[derive(db::FromRow, Serialize)]
struct InputSummary {
    id: InputId,
    component: Component,
    plugin: Option<String>,
    revision: Option<String>,
    entry: Option<String>,
}
#[derive(db::FromRow)]
struct Run {
    id: RunId,
    assignment_id: AssignmentId,
    intent: Intent,
    batches: i32,
    coverage: Option<String>,
    state: crate::operations::Phase,
    admitted_at: laravel::time::Timestamp,
    items: i64,
}
async fn inputs(stash: StashId) -> Result<Vec<Value>> {
    let q = Input::query()
        .join("stash_inputs", StashInput::input_id.eq(Input::id))
        .filter(StashInput::stash_id.eq(stash))
        .left_join(
            "external_input_pins",
            ExternalInputPin::input_id.eq(Input::id),
        )
        .order_by(Input::id.asc())
        .limit(10)
        .project((
            Input::id,
            Input::component,
            ExternalInputPin::plugin,
            ExternalInputPin::revision,
            ExternalInputPin::component.expr().alias("entry"),
        ));
    let rows = pg::compile(&q)?
        .query()?
        .select_as::<InputSummary>()
        .await?;
    let mut result = Vec::new();
    for input in rows {
        let count = DiscoveryItem::query()
            .filter(DiscoveryItem::run_id.eq(DiscoveryRun::id))
            .select_column(col("*").count());
        let q = DiscoveryRun::query()
            .join(
                "assignments",
                Assignment::id.eq(DiscoveryRun::assignment_id),
            )
            .join(
                "operation_assignment_states",
                col("operation_assignment_states.id").eq(Assignment::id),
            )
            .filter(DiscoveryRun::input_id.eq(input.id))
            .order_by(DiscoveryRun::assignment_id.desc())
            .limit(10)
            .project((
                DiscoveryRun::id,
                DiscoveryRun::assignment_id,
                DiscoveryRun::intent,
                DiscoveryRun::batches,
                pg::json_field(DiscoveryRun::coverage, "kind")?.alias("coverage"),
                col("operation_assignment_states.phase").alias("state"),
                Assignment::admitted_at,
                count.alias("items"),
            ));
        let runs = pg::compile(&q)?.query()?.select_as::<Run>().await?;
        let runs = runs
            .into_iter()
            .map(|r| {
                let coverage = r.coverage.filter(|kind| {
                    matches!(kind.as_str(), "indeterminate" | "exhaustive" | "partial")
                });
                json!({
                    "id": r.id, "assignment": r.assignment_id, "intent": r.intent,
                    "state": r.state, "admitted_at": r.admitted_at.to_string(),
                    "coverage": coverage, "items": r.items, "batches": r.batches
                })
            })
            .collect::<Vec<_>>();
        result.push(json!({"input":input,"runs":runs}));
    }
    Ok(result)
}

#[derive(db::FromRow)]
struct Row {
    uri: String,
    source_id: Option<SourceId>,
    input_id: Option<InputId>,
    version: Option<Version>,
    incomplete: Option<bool>,
    observation: Option<Document>,
    selection: Option<Document>,
}
fn incomplete() -> Result<db::Expr> {
    let capture = pg::json_value(ArchiveItem::metadata, "stashd.custody.capture")?;
    let terminal = pg::json_value(capture.clone(), "terminal")?;
    Ok(
        (pg::json_field(capture, "contract")?.eq(pg::text_literal("stashd:plugin@0.20.0")?)
            & pg::json_field(terminal, "outcome")?.is_distinct_from(pg::text_literal("complete")?))
        .into_expr(),
    )
}
fn selection() -> Result<db::Expr> {
    use crate::integration::models::AcquisitionRow;
    Ok(DiscoveryItem::query()
        .join("discovery_runs", DiscoveryRun::id.eq(DiscoveryItem::run_id))
        .left_join(
            "acquisitions",
            AcquisitionRow::run_id.eq(DiscoveryItem::run_id)
                & AcquisitionRow::source_id.eq(DiscoveryItem::source_id),
        )
        .filter(
            DiscoveryItem::input_id.eq(CatalogueSource::input_id)
                & DiscoveryItem::source_id.eq(CatalogueSource::source_id),
        )
        .filter(DiscoveryRun::abandoned_at.is_null() & DiscoveryRun::coverage.is_not_null())
        .order_by(DiscoveryItem::model_id.desc())
        .limit(1)
        .select_column(pg::json_object([
            ("observation", DiscoveryItem::model_id.expr()),
            ("assignment", AcquisitionRow::assignment_id.expr()),
            ("run", DiscoveryItem::run_id.expr()),
        ])?)
        .into_expr())
}
fn observation() -> db::Expr {
    DiscoveryItem::query()
        .filter(
            DiscoveryItem::input_id.eq(CatalogueSource::input_id)
                & DiscoveryItem::source_id.eq(CatalogueSource::source_id),
        )
        .order_by(DiscoveryItem::model_id.desc())
        .limit(1)
        .select_column(DiscoveryItem::observation)
        .into_expr()
}
impl Row {
    fn present(&self) -> Result<Value> {
        let object = item_id(&self.uri)?;
        let id = canonical_uuid(&self.uri).unwrap_or(&object);
        Ok(
            json!({"id":id,"input_id":self.input_id,"source_id":self.source_id,"incomplete":self.incomplete.unwrap_or(false),"selection":self.selection.as_ref().map(|d|&d.0),"observation":evidence::observation(self.observation.as_ref()),"version":self.version}),
        )
    }
}
fn canonical_uuid(uri: &str) -> Option<&str> {
    let id = uri.strip_prefix("urn:uuid:")?;
    (Uuid::parse_str(id).ok()?.to_string() == id).then_some(id)
}
fn list(
    rows: Vec<Row>,
    snapshot: Snapshot,
    stash: Option<Summary>,
    inputs: Vec<Value>,
) -> Result<Response> {
    let more = rows.len() > LIMIT as usize;
    let items = rows
        .iter()
        .take(LIMIT as usize)
        .map(Row::present)
        .collect::<Result<Vec<_>>>()?;
    Ok(ok(
        json!({"snapshot":snapshot,"stash":stash,"inputs":inputs,"items":items,"more":more}),
    ))
}
async fn catalogue(config: Section<BrowserConfig>, req: Request) -> Result<Response> {
    let Some((page, _)) = params(&req, false) else {
        return Ok(error(400));
    };
    let Some(id) = req
        .route("id")
        .and_then(|v| v.parse::<StashId>().ok().filter(|s| s.to_string() == v))
    else {
        return Ok(error(400));
    };
    let snapshot = Snapshot::load(&config).await?;
    let Some(summary) = summaries(&snapshot.vault, Some(id), 1).await?.pop() else {
        return Ok(error(404));
    };
    let q = CatalogueSource::query()
        .join(
            "stash_inputs",
            StashInput::input_id.eq(CatalogueSource::input_id),
        )
        .filter(StashInput::stash_id.eq(id))
        .left_join(
            "archive_items",
            ArchiveItem::uri.eq(CatalogueSource::item_uri)
                & ArchiveItem::vault_id.eq(&snapshot.vault)
                & ArchiveItem::head.eq(true),
        )
        .order_by(CatalogueSource::item_uri.asc())
        .limit(LIMIT + 1)
        .offset((page - 1) * LIMIT)
        .project((
            CatalogueSource::item_uri.expr().alias("uri"),
            CatalogueSource::source_id,
            CatalogueSource::input_id,
            ArchiveItem::version,
            incomplete()?.alias("incomplete"),
            observation().alias("observation"),
            selection()?.alias("selection"),
        ));
    list(
        pg::compile(&q)?.query()?.select_as().await?,
        snapshot,
        Some(summary),
        inputs(id).await?,
    )
}
async fn vault(config: Section<BrowserConfig>, req: Request) -> Result<Response> {
    let Some((page, _)) = params(&req, false) else {
        return Ok(error(400));
    };
    let snapshot = Snapshot::load(&config).await?;
    let q = ArchiveItem::query()
        .filter(ArchiveItem::vault_id.eq(&snapshot.vault) & ArchiveItem::head.eq(true))
        .left_join(
            "catalogue_sources",
            CatalogueSource::item_uri.eq(ArchiveItem::uri),
        )
        .order_by(ArchiveItem::uri.asc())
        .limit(LIMIT + 1)
        .offset((page - 1) * LIMIT)
        .project((
            ArchiveItem::uri,
            CatalogueSource::source_id,
            CatalogueSource::input_id,
            ArchiveItem::version,
            incomplete()?.alias("incomplete"),
            observation().alias("observation"),
            selection()?.alias("selection"),
        ));
    list(
        pg::compile(&q)?.query()?.select_as().await?,
        snapshot,
        None,
        vec![],
    )
}
async fn detail(config: Section<BrowserConfig>, req: Request) -> Result<Response> {
    let Some((page, requested)) = params(&req, true) else {
        return Ok(error(400));
    };
    let id = req.route("id").unwrap_or_default();
    let snapshot = Snapshot::load(&config).await?;
    let scope = ArchiveItem::query().filter(ArchiveItem::vault_id.eq(&snapshot.vault));
    let uri = if let Some(uuid) = id.strip_prefix("urn:stashd:item:") {
        if !Uuid::parse_str(uuid).is_ok_and(|u| u.to_string() == uuid) {
            return Ok(error(400));
        }
        let Some(row) = scope
            .clone()
            .filter(ArchiveItem::object_id.eq(ItemObjectId(id.into())))
            .first()
            .await?
        else {
            return Ok(error(404));
        };
        row.uri
    } else if Uuid::parse_str(id).is_ok_and(|v| v.to_string() == id) {
        format!("urn:uuid:{id}")
    } else {
        return Ok(error(400));
    };
    let history = scope.filter(ArchiveItem::uri.eq(&uri));
    let head = history
        .clone()
        .filter(ArchiveItem::head.eq(true))
        .first()
        .await?;
    let q = CatalogueSource::query()
        .filter(CatalogueSource::item_uri.eq(&uri))
        .limit(1)
        .project((
            CatalogueSource::item_uri.expr().alias("uri"),
            CatalogueSource::source_id,
            CatalogueSource::input_id,
            pg::null().alias("version"),
            pg::null().alias("incomplete"),
            observation().alias("observation"),
            selection()?.alias("selection"),
        ));
    let source = pg::compile(&q)?.query()?.select_as::<Row>().await?.pop();
    if source.is_none() && head.is_none() {
        return Ok(error(404));
    }
    let mut row = source.unwrap_or(Row {
        uri,
        source_id: None,
        input_id: None,
        version: None,
        incomplete: None,
        observation: None,
        selection: None,
    });
    row.version = head.as_ref().map(|h| h.version);
    if let Some(head) = &head {
        let metadata: Value = serde_json::from_str(head.metadata.0.get())?;
        let capture = &metadata["stashd.custody.capture"];
        row.incomplete = Some(
            capture["contract"] == "stashd:plugin@0.20.0"
                && capture["terminal"]["outcome"] != "complete",
        );
    }
    let q = history
        .clone()
        .order_by(ArchiveItem::ordinal.desc())
        .limit(LIMIT + 1)
        .offset((page - 1) * LIMIT)
        .select_column(ArchiveItem::version);
    let mut versions = pg::compile(&q)?.query()?.select_as::<Version>().await?;
    let more = versions.len() > LIMIT as usize;
    versions.truncate(LIMIT as usize);
    let selected = if let Some(v) = requested {
        let Some(record) = history.filter(ArchiveItem::version.eq(v)).first().await? else {
            return Ok(error(404));
        };
        Some(record)
    } else {
        head
    };
    let record = match selected {
        Some(item) => Some(evidence::record(item).await?),
        None => None,
    };
    Ok(ok(
        json!({"item":row.present()?,"snapshot":snapshot,"versions":versions,"more":more,"record":record}),
    ))
}
