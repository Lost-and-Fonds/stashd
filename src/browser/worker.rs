//! Private request/reply boundary of the existing supervised Operations worker.
//! No queue, credentials, paths, plugin parameters or raw custody calls cross it.
use crate::{
    catalogue::StashInput,
    integration::{
        self, Intent,
        models::{AcquisitionRow, DiscoveryItem, DiscoveryRun, InputId, ObservationId},
    },
    operations::{
        self, AssignmentId, Priority,
        models::{Assignment, Demand},
        telemetry,
    },
    records_and_archives::{
        ItemObjectId, Pin, VaultId,
        custody::{Client, IncarnationId, Request, ScopeId},
        projection::{self, ArchiveItem},
    },
};
use laravel::{Error, Result, config::Section, task};
use laravel_postgres::ProjectExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    time::{sleep, timeout},
};
use uuid::Uuid;

#[derive(Clone, Section)]
struct Config {
    #[env("STASHD_BROWSER_SOCKET")]
    socket: Option<PathBuf>,
    #[env("STASHD_BROWSER_VAULT")]
    vault: Option<String>,
}
#[derive(Clone, Copy, Serialize, Deserialize, laravel::Enum)]
#[serde(rename_all = "snake_case")]
pub(super) enum Action {
    Refresh,
    Complete,
    Acquire,
    Pause,
    Resume,
    Cancel,
    Retry,
    Reconcile,
    ResumeCapture,
    RetryMissing,
}
#[derive(Serialize, Deserialize, laravel::validation::Validate)]
#[serde(deny_unknown_fields)]
pub(super) struct Command {
    action: Action,
    input: Option<InputId>,
    observations: Option<Vec<ObservationId>>,
    assignment: Option<Uuid>,
}
impl Command {
    pub(super) fn valid(&self) -> bool {
        match (
            &self.action,
            self.input,
            &self.observations,
            self.assignment,
        ) {
            (Action::Refresh | Action::Complete, Some(_), None, None) => true,
            (Action::Acquire, Some(_), Some(ids), None) => {
                (1..=10).contains(&ids.len())
                    && ids.iter().collect::<HashSet<_>>().len() == ids.len()
            }
            (Action::Refresh | Action::Complete | Action::Acquire, ..) => false,
            (_, None, None, Some(_)) => true,
            _ => false,
        }
    }
    async fn execute(self, root: PathBuf) -> Result<Value> {
        if !self.valid() {
            return Err(Error::msg("Invalid command"));
        }
        if let Some(input) = self.input {
            if !StashInput::query()
                .filter(StashInput::input_id.eq(input))
                .exists()
                .await?
            {
                return Err(Error::msg("Unlinked Input"));
            }
            if let Some(ids) = self.observations {
                let mut results = Vec::new();
                for observation in ids {
                    let result = selected(input, observation, &root).await;
                    results.push(json!({"observation":observation,"assignment_id":result.ok()}));
                }
                return Ok(json!({"selections":results}));
            }
            let intent = if matches!(self.action, Action::Refresh) {
                Intent::Refresh
            } else {
                Intent::Complete
            };
            return integration::admit_discovery(input, || Ok(root), intent, Priority::Interactive)
                .await;
        }
        let uuid = self
            .assignment
            .ok_or_else(|| Error::msg("Missing assignment"))?;
        let id = AssignmentId::from(uuid);
        let job = Assignment::query()
            .filter(Assignment::id.eq(id))
            .first()
            .await?
            .ok_or_else(|| Error::msg("Unknown job"))?;
        if !supported(&job.job_type.0) {
            return Err(Error::msg("Unsupported job"));
        }
        match self.action {
            Action::Cancel => crate::console::cancel(uuid, Some(root)).await?,
            Action::Pause => operations::pause(id, |kind| kind == integration::DISCOVERY).await?,
            Action::Resume => operations::resume(id).await?,
            Action::Retry if job.ended_at.is_some() && job.cancelled_at.is_none() => {
                if !Demand::query()
                    .filter(Demand::assignment_id.eq(id) & Demand::error.is_not_null())
                    .exists()
                    .await?
                {
                    return Err(Error::msg("No failed Demand"));
                }
                if let Some(reference) = AcquisitionRow::query()
                    .filter(AcquisitionRow::assignment_id.eq(id))
                    .first()
                    .await?
                {
                    let receipt = integration::admit_acquisition(
                        &reference.run_id.to_string(),
                        root,
                        Priority::Interactive,
                        Some(reference.source_id.0),
                    )
                    .await?;
                    return Ok(json!({"assignment_id":receipt["assignment_id"]}));
                }
                let run = DiscoveryRun::query()
                    .filter(DiscoveryRun::assignment_id.eq(id))
                    .filter(DiscoveryRun::coverage.is_null() & DiscoveryRun::abandoned_at.is_null())
                    .first()
                    .await?
                    .ok_or_else(|| Error::msg("No recoverable Run"))?;
                return integration::admit_discovery(
                    run.input_id,
                    || Ok(root),
                    run.intent,
                    Priority::Interactive,
                )
                .await;
            }
            Action::Retry => operations::retry(id).await?,
            Action::Reconcile => {
                if !integration::reconcile_acquisition(id, root, false).await? {
                    return Err(Error::msg("Not an acquisition"));
                }
            }
            Action::ResumeCapture => return integration::resume_stopped(id, root).await,
            Action::RetryMissing => return integration::retry_missing(id, root).await,
            _ => return Err(Error::msg("Invalid job action")),
        }
        Ok(json!({"assignment_id":id}))
    }
}
pub(super) fn supported(kind: &str) -> bool {
    matches!(
        kind,
        integration::DISCOVERY | integration::EXTERNAL_DISCOVERY
    ) || integration::custody_backed(kind)
}
async fn selected(input: InputId, id: ObservationId, root: &Path) -> Result<AssignmentId> {
    let row = DiscoveryItem::query()
        .join("discovery_runs", DiscoveryRun::id.eq(DiscoveryItem::run_id))
        .filter(DiscoveryItem::input_id.eq(input) & DiscoveryItem::model_id.eq(id))
        .filter(DiscoveryRun::abandoned_at.is_null() & DiscoveryRun::coverage.is_not_null())
        .project((DiscoveryItem::run_id, DiscoveryItem::source_id))
        .into_query()
        .select_one_as::<Selection>()
        .await?
        .ok_or_else(|| Error::msg("Unknown observation"))?;
    let receipt = integration::admit_acquisition(
        &row.run_id.to_string(),
        root.to_owned(),
        Priority::Interactive,
        Some(row.source_id.0),
    )
    .await?;
    serde_json::from_value(receipt["assignment_id"].clone()).map_err(Into::into)
}
#[derive(laravel::db::FromRow)]
struct Selection {
    run_id: integration::models::RunId,
    source_id: integration::models::SourceId,
}

#[derive(Serialize, Deserialize)]
pub(super) enum Query {
    Pulse,
    Health,
    Progress(Vec<(AssignmentId, Option<ScopeId>)>),
    Submit(Command),
}
#[derive(Deserialize)]
struct Changes {
    cursor: (IncarnationId, u64),
    rows: Vec<Observation>,
    quarantined: usize,
}
#[derive(Serialize, Deserialize)]
struct Observation {
    scope: ScopeId,
    accepted: usize,
    bytes: u64,
    stopped: bool,
    terminal: bool,
    released: bool,
    published: Option<Pin>,
    status: Option<String>,
    resumable: bool,
    retry_missing: bool,
}
#[derive(Default)]
struct State {
    scopes: BTreeMap<ScopeId, Observation>,
    instance: Uuid,
    last: Option<Instant>,
    quarantined: usize,
    pending: usize,
}
impl State {
    fn healthy(&self) -> bool {
        self.last
            .is_some_and(|t| t.elapsed() < Duration::from_secs(15))
            && self.quarantined == 0
    }
    fn read(&self, query: Query) -> Value {
        match query {
            Query::Pulse => json!({
                "worker": self.instance, "revision": telemetry::revision(),
                "healthy": self.healthy(), "pending": self.pending,
                "bytes": telemetry::snapshot().acquisition_bytes,
            }),
            Query::Health => {
                let sample = telemetry::history().pop();
                let current = telemetry::snapshot();
                json!({
                    "custody": self.healthy(), "quarantined": self.quarantined, "pending": self.pending,
                    "sampled_at": sample.as_ref().map(|s| s.operations.observed_at),
                    "resources": sample.as_ref().map(|s| &s.resources), "capacity": current.capacity,
                    "staged": current.acquisition_bytes.get(&telemetry::AcquisitionPhase::ExternalStaging),
                    "workloads": current.workloads,
                })
            }
            Query::Progress(ids) => Value::Array(ids.into_iter().take(25).map(|(id, scope)| {
                let facts = scope.filter(|_| self.healthy()).and_then(|s| self.scopes.get(&s));
                json!({"assignment": id, "transferred": telemetry::transferred(id), "custody": facts})
            }).collect()),
            Query::Submit(_) => Value::Null,
        }
    }
}

type Shared = Arc<Mutex<State>>;
fn lock(state: &Shared) -> std::sync::MutexGuard<'_, State> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}
async fn index(root: &Path, vault: &str, pin: &Pin) -> Result<()> {
    let head = ArchiveItem::query()
        .filter(ArchiveItem::vault_id.eq(VaultId(vault.into())))
        .filter(
            ArchiveItem::object_id.eq(ItemObjectId(pin.object_id.clone()))
                & ArchiveItem::head.eq(true),
        )
        .select_column(ArchiveItem::version)
        .value::<crate::records_and_archives::Version>(ArchiveItem::version)
        .await?;
    if head.is_none_or(|v| v < pin.version) {
        projection::refresh_item(
            root.to_owned(),
            vault.into(),
            pin.object_id.clone(),
            pin.version,
        )
        .await?;
        telemetry::changed();
    }
    Ok(())
}
async fn observe(client: Arc<Client>, root: PathBuf, vault: String, state: Shared) {
    let mut cursor = None;
    let mut pending = BTreeMap::<String, Pin>::new();
    loop {
        let source = client.clone();
        let result =
            task::spawn_blocking(move || source.call::<Changes>(Request::Changes { cursor })).await;
        let Ok(Ok(page)) = result else {
            lock(&state).last = None;
            sleep(Duration::from_secs(3)).await;
            continue;
        };
        let full = page.rows.len() == 32;
        {
            let mut view = lock(&state);
            if cursor.is_none_or(|(epoch, _)| epoch != page.cursor.0) {
                view.scopes.clear();
                pending.clear();
            }
            view.last = Some(Instant::now());
            view.quarantined = page.quarantined;
            if !page.rows.is_empty() {
                telemetry::changed();
            }
            for row in page.rows {
                if let Some(pin) = &row.published
                    && pending
                        .get(&pin.object_id)
                        .is_none_or(|prior| prior.version < pin.version)
                {
                    pending.insert(pin.object_id.clone(), pin.clone());
                }
                view.scopes.insert(row.scope, row);
            }
            view.pending = pending.len();
            cursor = Some(page.cursor);
        }
        if full {
            continue;
        }
        if !pending.is_empty() {
            let mut failed = BTreeMap::new();
            for (key, pin) in pending {
                if index(&root, &vault, &pin).await.is_err() {
                    failed.insert(key, pin);
                }
            }
            pending = failed;
            lock(&state).pending = pending.len();
        }
        sleep(Duration::from_secs(if pending.is_empty() { 1 } else { 5 })).await;
    }
}

// A private parent directory is required. Bind only after the exclusive worker lock.
pub(crate) struct Listener {
    path: PathBuf,
    accept: tokio::task::JoinHandle<()>,
    monitor: tokio::task::JoinHandle<()>,
}
impl Drop for Listener {
    fn drop(&mut self) {
        self.accept.abort();
        self.monitor.abort();
        let _ = std::fs::remove_file(&self.path);
    }
}
pub(crate) async fn start(root: PathBuf) -> Result<Option<Listener>> {
    let app = laravel::config();
    let config = app.section::<Config>();
    let Some(path) = config.socket.clone() else {
        return Ok(None);
    };
    let vault = config
        .vault
        .clone()
        .ok_or_else(|| Error::msg("Expected browser Vault"))?;
    let expected = vault.clone();
    let dir = root.clone();
    let client = task::spawn_blocking(move || -> Result<_> {
        let c = Client::open(&dir, Some(&expected))?;
        c.require_deployment()?;
        Ok(Arc::new(c))
    })
    .await??;
    let parent = path
        .parent()
        .ok_or_else(|| Error::msg("Missing socket parent"))?;
    if !path.is_absolute() || std::fs::metadata(parent)?.permissions().mode() & 0o077 != 0 {
        return Err(Error::msg("Use a private Operations socket directory"));
    }
    if std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_socket()) {
        std::fs::remove_file(&path)?;
    }
    let listener = UnixListener::bind(&path)?;
    let state = Shared::default();
    lock(&state).instance = Uuid::new_v4();
    let monitor = task::spawn(observe(client, root.clone(), vault.clone(), state.clone()));
    let accept = task::spawn(async move {
        let slots = Arc::new(tokio::sync::Semaphore::new(8));
        while let Ok((mut stream, _)) = listener.accept().await {
            let Ok(slot) = slots.clone().try_acquire_owned() else {
                continue;
            };
            let root = root.clone();
            let state = state.clone();
            let expected = vault.clone();
            task::spawn(async move {
                let _permit = slot;
                let Ok(Ok((vault, q))) = timeout(
                    Duration::from_secs(2),
                    read::<(String, Query)>(&mut stream, 8192),
                )
                .await
                else {
                    return;
                };
                if expected != vault {
                    return;
                }
                let value = match q {
                    Query::Submit(cmd) => {
                        let result = Box::pin(cmd.execute(root)).await;
                        telemetry::changed();
                        result.unwrap_or(Value::Null)
                    }
                    _ => lock(&state).read(q),
                };
                let _ = timeout(Duration::from_secs(2), send(&mut stream, &value)).await;
            });
        }
    });
    Ok(Some(Listener {
        path,
        accept,
        monitor,
    }))
}
async fn read<T: serde::de::DeserializeOwned>(s: &mut UnixStream, max: u32) -> Result<T> {
    let len = s.read_u32().await?;
    if len > max {
        return Err(Error::msg("Oversize control message"));
    }
    let mut bytes = vec![0; len as usize];
    s.read_exact(&mut bytes).await?;
    Ok(serde_json::from_slice(&bytes)?)
}
async fn send(s: &mut UnixStream, value: &impl Serialize) -> Result<()> {
    let bytes = serde_json::to_vec(value)?;
    s.write_u32(bytes.len().try_into()?).await?;
    s.write_all(&bytes).await?;
    Ok(())
}
pub(super) async fn ask(query: Query) -> Option<Value> {
    let app = laravel::config();
    let config = app.section::<Config>();
    let path = config.socket.as_ref()?;
    let vault = config.vault.as_ref()?;
    let wait = if matches!(query, Query::Submit(_)) {
        30
    } else {
        2
    };
    timeout(Duration::from_secs(wait), async {
        let mut stream = UnixStream::connect(path).await?;
        send(&mut stream, &(vault, query)).await?;
        read(&mut stream, 65536).await
    })
    .await
    .ok()?
    .ok()
}
