use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Seek};
use std::path::{Path, PathBuf};
use std::time::Duration;

use laravel::config::Section;
use laravel::console::{Console, command};
use laravel::{Error, Result, db, task};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::catalogue::StashId;
use crate::integration::{
    BroadcastId, SelectionId,
    models::{InputId, RunId},
};
use crate::operations::{self, ATTEMPT_LEASE as LEASE, Attempt, Outcome, Priority, WorkKey};
use crate::plugins::{InputMethod, Packages, run_input};
use crate::records_and_archives::custody;
use crate::records_and_archives::{Evidence, Pin, Vault, Version, rebuild_projection};

#[derive(Clone, Section)]
struct ArchiveConfig {
    #[env("VAULT_ROOT")]
    root: Option<String>,
}

impl ArchiveConfig {
    fn root(&self) -> Result<PathBuf> {
        self.root
            .as_ref()
            .map(PathBuf::from)
            .ok_or_else(|| Error::msg("Set VAULT_ROOT to the absolute path of the local Vault"))
    }
}

/// Initialize Stashd storage in an empty local directory.
#[command("vault:init")]
async fn init_vault(config: Section<ArchiveConfig>, console: &mut Console) -> Result<()> {
    let root = config.root()?;
    let vault = task::spawn_blocking(move || Vault::initialize(&root)).await??;
    console.line(serde_json::to_string(vault.identity())?);
    Ok(())
}

/// Open a Vault and show its persisted identity.
#[command("vault:identity")]
async fn vault_identity(config: Section<ArchiveConfig>, console: &mut Console) -> Result<()> {
    let root = config.root()?;
    let vault = task::spawn_blocking(move || Vault::open(&root)).await??;
    console.line(serde_json::to_string(vault.identity())?);
    Ok(())
}

/// Inspect local storage support without starting custody or probing the backend.
#[command("custody:capabilities")]
async fn custody_capabilities(config: Section<ArchiveConfig>, console: &mut Console) -> Result<()> {
    let root = config.root()?;
    let status = task::spawn_blocking(move || custody::capabilities(&root)).await??;
    console.line(status.to_string());
    Ok(())
}

/// Start synchronized Vault-local custody. Operator evidence is optional.
#[command("custody:serve")]
async fn custody_serve(
    #[arg(long)] qualification: Option<PathBuf>,
    #[arg(long)] proof: bool,
    config: Section<ArchiveConfig>,
) -> Result<()> {
    custody::serve(config.root()?, qualification, proof).await
}

/// Prepare private payload bytes outside the custody decision boundary.
#[command("custody:prepare")]
async fn custody_prepare(
    request: String,
    source: PathBuf,
    config: Section<ArchiveConfig>,
    console: &mut Console,
) -> Result<()> {
    let _host = laravel::config()
        .section::<operations::host::HostConfig>()
        .lock(false)
        .await?;
    let root = config.root()?;
    let prepared =
        task::spawn_blocking(move || custody::prepare(&root, &request, &source)).await??;
    console.line(prepared.to_string());
    Ok(())
}

/// Submit a local custody command and print the authority's reply.
#[command("custody:request")]
async fn custody_request(
    request: String,
    config: Section<ArchiveConfig>,
    console: &mut Console,
) -> Result<()> {
    let root = config.root()?;
    let reply = task::spawn_blocking(move || custody::request(&root, &request)).await??;
    console.line(reply.to_string());
    Ok(())
}

/// Schedule isolated prepared-payload proof work in Operations.
#[command("operations:custody-schedule")]
async fn custody_schedule(
    item: String,
    basis: String,
    config: Section<ArchiveConfig>,
    console: &mut Console,
) -> Result<()> {
    let assignment = operations::custody::schedule(config.root()?, item, basis).await?;
    console.line(serde_json::json!({"assignment_id":assignment}).to_string());
    Ok(())
}

/// Claim and execute one isolated custody proof offer.
#[command("operations:custody-work")]
async fn custody_work(
    source: PathBuf,
    config: Section<ArchiveConfig>,
    console: &mut Console,
) -> Result<()> {
    let _host = laravel::config()
        .section::<operations::host::HostConfig>()
        .lock(false)
        .await?;
    if let Some(execution) = operations::custody::work(config.root()?, source).await? {
        console.line(serde_json::to_string(&execution)?);
    }
    Ok(())
}

/// Reconcile durable authority facts, or request ordered cancellation.
#[command("operations:custody-reconcile")]
async fn custody_reconcile(
    assignment: Uuid,
    #[arg(long)] cancel: bool,
    config: Section<ArchiveConfig>,
    console: &mut Console,
) -> Result<()> {
    let facts = operations::custody::reconcile(config.root()?, assignment.into(), cancel).await?;
    console.line(facts.map_or(serde_json::Value::Null, |facts| serde_json::json!({
        "epoch":facts.epoch, "sequence":facts.sequence, "latest_attempt":facts.latest_attempt,
        "accepted":facts.accepted,"watermark":facts.watermark,"stopped":facts.stopped,
        "settlement":facts.settlement
    })).to_string());
    Ok(())
}

/// Verify acknowledged Object inventories and archived payloads.
#[command("vault:inspect-object")]
async fn inspect_object(
    object: String,
    config: Section<ArchiveConfig>,
    console: &mut Console,
) -> Result<()> {
    let root = config.root()?;
    let inspection =
        task::spawn_blocking(move || Vault::open(&root)?.inspect_object(&object)).await??;
    console.line(serde_json::to_string(&inspection)?);
    Ok(())
}

/// Copy a verified exact-version OCFL file to a new destination.
#[command("vault:export-object-file")]
async fn export_object_file(
    object: String,
    version: Version,
    logical_path: String,
    destination: PathBuf,
    config: Section<ArchiveConfig>,
) -> Result<()> {
    let root = config.root()?;
    task::spawn_blocking(move || {
        let mut source = Vault::open(&root)?.read_file(&object, version, &logical_path)?;
        let (mut output, destination) = new_export(&root, &destination)?;
        io::copy(&mut source, &mut output)?;
        output.persist_noclobber(destination)?;
        Ok::<_, Error>(())
    })
    .await?
}

fn new_export(root: &Path, destination: &Path) -> Result<(tempfile::NamedTempFile, PathBuf)> {
    if !destination.is_absolute() {
        return Err(Error::msg("Export destination requires an absolute path"));
    }
    let filename = destination
        .file_name()
        .ok_or_else(|| Error::msg("Export destination must name a file"))?;
    let parent = destination
        .parent()
        .ok_or_else(|| Error::msg("Export destination must have a parent"))?
        .canonicalize()?;
    if parent.starts_with(root.canonicalize()?) {
        return Err(Error::msg("Export cannot write inside the Vault"));
    }
    Ok((
        tempfile::NamedTempFile::new_in(&parent)?,
        parent.join(filename),
    ))
}

/// Preserve one local file as the next complete Asset version.
#[command("asset:import")]
async fn import_asset(
    item_uri: String,
    asset_key: String,
    logical_path: String,
    source: PathBuf,
    config: Section<ArchiveConfig>,
    console: &mut Console,
) -> Result<()> {
    let root = config.root()?;
    let (version, record) = task::spawn_blocking(move || {
        Vault::open(&root)?.preserve_asset(
            item_uri,
            asset_key,
            BTreeMap::from([(logical_path, source)]),
        )
    })
    .await??;
    let mut reply = serde_json::to_value(record)?;
    reply["version"] = serde_json::to_value(version)?;
    console.line(reply.to_string());
    Ok(())
}

/// Read a verified exact Asset version and its file evidence.
#[command("asset:inspect")]
async fn inspect_asset(
    object: String,
    version: Version,
    config: Section<ArchiveConfig>,
    console: &mut Console,
) -> Result<()> {
    let root = config.root()?;
    let record =
        task::spawn_blocking(move || Vault::open(&root)?.read_asset(&object, version)).await??;
    let mut reply = serde_json::to_value(record)?;
    reply["version"] = serde_json::to_value(version)?;
    console.line(reply.to_string());
    Ok(())
}

/// Export an exact Asset file to a new destination with copy fixity checked.
#[command("asset:export")]
async fn export_asset(
    object: String,
    version: Version,
    logical_path: String,
    destination: PathBuf,
    config: Section<ArchiveConfig>,
    console: &mut Console,
) -> Result<()> {
    let root = config.root()?;
    let (destination, evidence) = task::spawn_blocking(move || {
        let (mut source, evidence) =
            Vault::open(&root)?.read_asset_file(&object, version, &logical_path)?;
        let (mut output, destination) = new_export(&root, &destination)?;
        io::copy(&mut source, &mut output)?;
        output.rewind()?;
        if Evidence::measure(&mut output)? != evidence {
            return Err(Error::msg(
                "Export bytes differ from accepted Asset evidence",
            ));
        }
        output.persist_noclobber(&destination)?;
        Ok((destination, evidence))
    })
    .await??;
    let mut reply = serde_json::to_value(evidence)?;
    reply["destination"] = serde_json::to_value(destination)?;
    console.line(reply.to_string());
    Ok(())
}

/// Commit a complete Item metadata snapshot with exact Asset pins.
#[command("item:commit")]
async fn commit_item(
    uri: String,
    #[arg(default_value = "{}")] metadata: String,
    #[arg(default_value = "[]")] pins: String,
    config: Section<ArchiveConfig>,
    console: &mut Console,
) -> Result<()> {
    let metadata = crate::json::decode(metadata.as_bytes())?;
    let pins: Vec<Pin> = serde_json::from_value(crate::json::decode(pins.as_bytes())?)?;
    let root = config.root()?;
    let (version, record) =
        task::spawn_blocking(move || Vault::open(&root)?.commit_item(uri, metadata, pins))
            .await??;
    console
        .line(serde_json::json!({"object_id": record.object_id, "version": version}).to_string());
    Ok(())
}

/// Read an acknowledged Item record and its exact historical Asset pins.
#[command("item:inspect")]
async fn inspect_item(
    object: String,
    version: Option<Version>,
    config: Section<ArchiveConfig>,
    console: &mut Console,
) -> Result<()> {
    let root = config.root()?;
    let (version, record) =
        task::spawn_blocking(move || Vault::open(&root)?.read_item(&object, version)).await??;
    let mut reply = serde_json::to_value(record)?;
    reply["ocfl_version"] = serde_json::to_value(version)?;
    console.line(reply.to_string());
    Ok(())
}

/// Rebuild disposable Item and pin projections from verified local Vault histories.
#[command("vault:rebuild-projection")]
async fn rebuild_archive_projection(
    config: Section<ArchiveConfig>,
    console: &mut Console,
) -> Result<()> {
    let report = rebuild_projection(config.root()?).await?;
    console.line(serde_json::to_string(&report)?);
    Ok(())
}

/// Replay an exact preservation plan retained in the local Vault.
#[command("vault:recover-transaction")]
async fn recover_transaction(
    id: String,
    config: Section<ArchiveConfig>,
    console: &mut Console,
) -> Result<()> {
    let root = config.root()?;
    let completion =
        task::spawn_blocking(move || Vault::open(&root)?.recover_transaction(&id)).await??;
    console.line(serde_json::to_string(&completion)?);
    Ok(())
}

/// Adopt private custody and seal an Item delta without publishing it.
#[command("vault:prepare-transaction")]
async fn prepare_transaction(
    id: String,
    uri: String,
    sources: String,
    #[arg(long, default_value = "{}")] metadata: String,
    #[arg(long, default_value = "[]")] pins: String,
    config: Section<ArchiveConfig>,
    console: &mut Console,
) -> Result<()> {
    let sources = serde_json::from_value(crate::json::decode(sources.as_bytes())?)?;
    let metadata = crate::json::decode(metadata.as_bytes())?;
    let pins = serde_json::from_value(crate::json::decode(pins.as_bytes())?)?;
    let root = config.root()?;
    let seal = task::spawn_blocking(move || {
        Vault::open(&root)?.prepare_transaction(id, uri, sources, metadata, pins)
    })
    .await??;
    console.line(serde_json::to_string(&seal)?);
    Ok(())
}

/// Release redundant private custody after independently verifying preservation.
#[command("vault:release-custody")]
async fn release_custody(
    id: String,
    config: Section<ArchiveConfig>,
    console: &mut Console,
) -> Result<()> {
    let root = config.root()?;
    let completion =
        task::spawn_blocking(move || Vault::open(&root)?.release_transaction_custody(&id))
            .await??;
    console.line(serde_json::to_string(&completion)?);
    Ok(())
}

pub(crate) const VERIFY_OBJECT: &str = "records.verify-object.v1";

/// Stream one evidence report per journal entry in an offline Vault snapshot.
#[command("vault:audit-transactions")]
async fn audit_transactions(config: Section<ArchiveConfig>, console: &mut Console) -> Result<()> {
    let root = config.root()?;
    let report = task::spawn_blocking(move || Vault::open(&root)?.audit_transactions()).await??;
    for row in BufReader::new(report).lines() {
        console.line(row?);
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
struct VerifyObject {
    vault: String,
    object: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    minimum_head: Option<Version>,
}

/// Admit an asynchronous fixity inspection for an Object in the configured Vault.
#[command("vault:request-inspection")]
async fn request_inspection(
    object: String,
    #[arg(long)] interactive: bool,
    config: Section<ArchiveConfig>,
    console: &mut Console,
) -> Result<()> {
    let root = config.root()?;
    let job = task::spawn_blocking(move || {
        let vault = Vault::open(&root)?;
        Ok::<_, Error>(VerifyObject {
            vault: vault.identity().urn().to_owned(),
            minimum_head: vault.inspection_watermark(&object),
            object,
        })
    })
    .await??;
    let key = WorkKey::new(format!("{}/{}", job.vault, job.object))?;
    let priority = if interactive {
        Priority::Interactive
    } else {
        Priority::Routine
    };
    let id = db::transaction(async |tx| {
        operations::admit_ordered(
            tx,
            VERIFY_OBJECT,
            &key,
            &job,
            priority,
            job.minimum_head.map(Version::number),
        )
        .await
    })
    .await?;
    console.line(serde_json::json!({ "assignment_id": id }).to_string());
    Ok(())
}

/// Execute up to the requested number of eligible Operations Attempts.
#[command("operations:work", long_running)]
async fn work(
    #[arg(long)] limit: Option<u32>,
    #[arg(long)] once: bool,
    #[arg(long)] watch: bool,
    #[arg(long)] adaptive: bool,
    #[arg(long)] concurrency: Option<u32>,
    config: Section<ArchiveConfig>,
    console: &mut Console,
) -> Result<()> {
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::signal::unix::{SignalKind, signal};

    if watch && once {
        return Err(Error::msg("Choose either --watch or --once"));
    }
    if adaptive && concurrency.is_some() {
        return Err(Error::msg("Choose adaptive or fixed concurrency"));
    }
    let supervised = adaptive || concurrency.is_some();
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let stopping = AtomicBool::new(false);
    let maximum = limit.unwrap_or(if once || watch { u32::MAX } else { 1 });
    let vault = if supervised {
        Some(config.root()?)
    } else {
        None
    };
    let _host = laravel::config()
        .section::<operations::host::HostConfig>()
        .lock(supervised)
        .await?;
    let _controls = if watch && supervised {
        crate::browser::worker::start(config.root()?).await?
    } else {
        None
    };
    let worker = operations::register_worker().await?;
    let drain = async {
        if let Some(vault) = vault {
            operations::supervisor::run(
                operations::supervisor::Settings {
                    worker,
                    limit: maximum,
                    watch,
                    fixed: concurrency,
                    vault,
                },
                &stopping,
                |attempt| {
                    let config: ArchiveConfig = (*config).clone();
                    async move { run_attempt(&attempt, &config).await }
                },
                |id| console.line(serde_json::json!({ "assignment_id": id }).to_string()),
            )
            .await
        } else {
            let sampling = operations::telemetry::sample_while_watching(config.root().ok());
            tokio::select! {
                result = drain_work(worker, maximum, watch, &stopping, config, console) => result,
                never = sampling, if watch => match never {},
            }
        }
    };
    tokio::pin!(drain);
    let result = tokio::select! {
        result = &mut drain => result,
        _ = async { tokio::select! { _ = terminate.recv() => {}, _ = interrupt.recv() => {} } } => {
            stopping.store(true, Ordering::Relaxed);
            drain.await
        }
    };
    let stopped = operations::stop_worker(worker).await;
    result.and(stopped)
}

async fn drain_work(
    worker: operations::WorkerId,
    limit: u32,
    watch: bool,
    stopping: &std::sync::atomic::AtomicBool,
    config: Section<ArchiveConfig>,
    console: &mut Console,
) -> Result<()> {
    let mut executed = 0;
    while executed < limit && !stopping.load(std::sync::atomic::Ordering::Relaxed) {
        let Some(attempt) = operations::claim(worker, LEASE).await? else {
            if watch {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                continue;
            }
            break;
        };
        run_attempt(&attempt, &config).await?;
        console.line(serde_json::json!({ "assignment_id": attempt.assignment() }).to_string());
        executed += 1;
    }
    Ok(())
}

async fn run_attempt(attempt: &Attempt, config: &ArchiveConfig) -> Result<()> {
    let workload = operations::telemetry::Workload::for_job(attempt.job_type());
    operations::telemetry::track(
        attempt.assignment(),
        operations::telemetry::run_attempt(workload, execute_attempt(attempt, config)),
    )
    .await
}

async fn execute_attempt(
    attempt: &Attempt,
    config: &ArchiveConfig,
) -> Result<Option<operations::models::AttemptOutcome>> {
    let result = async {
        // Keep the large departmental futures off Tokio worker stacks in debug builds too.
        match attempt.job_type() {
            VERIFY_OBJECT => Box::pin(verify_work(attempt, config.root()?)).await,
            crate::integration::DISCOVERY => Box::pin(crate::integration::discover(attempt)).await,
            crate::integration::EXTERNAL_DISCOVERY => {
                Box::pin(crate::integration::discover_external(attempt, || {
                    laravel::config().section::<PluginConfig>().root()
                }))
                .await
            }
            crate::integration::ACQUISITION => {
                Box::pin(crate::integration::acquire(attempt, config.root()?))
                    .await
                    .map(Outcome::Succeeded)
            }
            crate::integration::EXTERNAL_ACQUISITION => {
                Box::pin(crate::integration::acquire_external(
                    attempt,
                    config.root()?,
                    || laravel::config().section::<PluginConfig>().root(),
                ))
                .await
            }
            crate::integration::BROADCAST => {
                Box::pin(crate::integration::build(attempt, config.root()?))
                    .await
                    .map(Outcome::Succeeded)
            }
            _ => Err(Error::msg("No executor installed for the Job type")),
        }
    }
    .await;
    if crate::integration::custody_backed(attempt.job_type())
        && let Ok(Outcome::Succeeded(published)) = &result
    {
        crate::records_and_archives::publication_boundary("acquisition-before-projection");
        return Ok(operations::finish_published(attempt, published)
            .await?
            .then_some(operations::models::AttemptOutcome::Succeeded));
    }
    let outcome = match result {
        Ok(outcome) => outcome,
        Err(error)
            if error
                .downcast_ref::<crate::plugins::TeardownFailed>()
                .is_some() =>
        {
            return Err(error);
        }
        Err(error)
            if error
                .downcast_ref::<crate::plugins::CapacityBusy>()
                .is_some() =>
        {
            Outcome::Deferred
        }
        Err(error)
            if matches!(
                crate::integration::custody_failure_kind(&error),
                Some(
                    crate::records_and_archives::custody::FailureKind::Busy
                        | crate::records_and_archives::custody::FailureKind::Capacity
                        | crate::records_and_archives::custody::FailureKind::Unavailable
                        | crate::records_and_archives::custody::FailureKind::Uncertain
                        | crate::records_and_archives::custody::FailureKind::StaleAuthority
                )
            ) =>
        {
            Outcome::Deferred
        }
        Err(error) => match error.downcast_ref::<crate::plugins::ProviderWait>() {
            Some(wait) => Outcome::ProviderWait(wait.0),
            None => Outcome::Failed(error.to_string()),
        },
    };
    Ok(Some(operations::finish_recorded(attempt, outcome).await?))
}

async fn verify_work(attempt: &Attempt, path: PathBuf) -> Result<Outcome<serde_json::Value>> {
    let job: VerifyObject = serde_json::from_str(attempt.input())?;
    let (inspection, head) = operations::blocking(attempt, move || {
        let vault = Vault::open(&path)?;
        if vault.identity().urn() != job.vault {
            return Err(Error::msg("Configured Vault changed since admission"));
        }
        let inspection = vault.inspect_object(&job.object)?;
        let head = inspection.head.parse::<Version>()?;
        if job.minimum_head.is_some_and(|minimum| minimum > head) {
            return Err(Error::msg(
                "Vault inspection could not cover the acknowledged head at admission",
            ));
        }
        Ok((inspection, head))
    })
    .await?;
    crate::records_and_archives::publication_boundary("fixity-read-acknowledged-snapshot");
    Ok(Outcome::VerifiedThrough(
        serde_json::to_value(inspection)?,
        head.number(),
    ))
}

/// Configure a local Filesystem Input.
#[command("input:create")]
async fn create_input(
    component: String,
    root: PathBuf,
    config: Section<ArchiveConfig>,
    console: &mut Console,
) -> Result<()> {
    if component != "filesystem" {
        return Err(Error::msg(
            "The configured Input must use the Filesystem component",
        ));
    }
    let input = crate::integration::create_filesystem_input(root, config.root()?, None).await?;
    console.line(input.to_string());
    Ok(())
}

/// Restore a known Filesystem Input and its verified Catalogue identities in a replacement database.
#[command("input:restore-filesystem")]
async fn restore_input(
    id: InputId,
    root: PathBuf,
    config: Section<ArchiveConfig>,
    console: &mut Console,
) -> Result<()> {
    let input = crate::integration::create_filesystem_input(root, config.root()?, Some(id)).await?;
    console.line(input.to_string());
    Ok(())
}

/// Admit or rejoin a discovery run.
#[command("input:discover")]
async fn discover_input(
    input: InputId,
    #[arg(long, default_value = "complete")] intent: crate::integration::Intent,
    #[arg(long)] interactive: bool,
    config: Section<ArchiveConfig>,
    console: &mut Console,
) -> Result<()> {
    let priority = if interactive {
        Priority::Interactive
    } else {
        Priority::Routine
    };
    let result =
        crate::integration::admit_discovery(input, || config.root(), intent, priority).await?;
    console.line(result.to_string());
    Ok(())
}

/// Inspect progress and coverage for a persisted Discovery Run.
#[command("input:discovery")]
async fn discovery_status(run: RunId, console: &mut Console) -> Result<()> {
    console.line(crate::integration::discovery_status(run).await?);
    Ok(())
}

/// Read a bounded page of observations accepted for a Discovery Run.
#[command("input:discoveries")]
async fn discoveries(
    run: RunId,
    #[arg(default_value = "")] after: String,
    console: &mut Console,
) -> Result<()> {
    console.line(
        crate::integration::discoveries(run, &after)
            .await?
            .to_string(),
    );
    Ok(())
}

/// Admit a bounded refill, or only the specified source from input:discoveries.
#[command("input:acquire")]
async fn acquire_input(
    run: Uuid,
    #[arg(long)] source_id: Option<String>,
    #[arg(long)] interactive: bool,
    config: Section<ArchiveConfig>,
    console: &mut Console,
) -> Result<()> {
    let priority = if interactive {
        Priority::Interactive
    } else {
        Priority::Routine
    };
    console.line(
        crate::integration::admit_acquisition(
            &run.to_string(),
            config.root()?,
            priority,
            source_id,
        )
        .await?
        .to_string(),
    );
    Ok(())
}

/// Read saved acquisition progress without starting any new work.
#[command("input:admission")]
async fn acquisition_status(run: Uuid, console: &mut Console) -> Result<()> {
    console.line(crate::integration::acquisition_status(&run.to_string()).await?);
    Ok(())
}

/// Page through assigned file acquisitions and their saved outcomes.
#[command("input:acquisitions")]
async fn acquisitions(
    run: Uuid,
    #[arg(default_value = "")] after: String,
    console: &mut Console,
) -> Result<()> {
    console.line(
        crate::integration::acquisitions(&run.to_string(), &after)
            .await?
            .to_string(),
    );
    Ok(())
}

/// Configure a disjoint local Filesystem destination.
#[command("broadcast:create")]
async fn create_broadcast(
    component: String,
    root: PathBuf,
    config: Section<ArchiveConfig>,
    console: &mut Console,
) -> Result<()> {
    if component != "filesystem" {
        return Err(Error::msg(
            "The configured Broadcast must use the Filesystem component",
        ));
    }
    console.line(
        crate::integration::create_broadcast(root, config.root()?)
            .await?
            .to_string(),
    );
    Ok(())
}

/// Freeze exact Item revisions for the preserved members of a Stash.
#[command("stash:broadcast:select")]
async fn select_broadcast(
    stash: StashId,
    broadcast: BroadcastId,
    config: Section<ArchiveConfig>,
    console: &mut Console,
) -> Result<()> {
    console.line(
        crate::integration::select_stash(stash, broadcast, config.root()?)
            .await?
            .to_string(),
    );
    Ok(())
}

/// Admit or replay a frozen Broadcast selection.
#[command("broadcast:build")]
async fn build_broadcast(
    selection: SelectionId,
    #[arg(long)] interactive: bool,
    console: &mut Console,
) -> Result<()> {
    let priority = if interactive {
        Priority::Interactive
    } else {
        Priority::Routine
    };
    console.line(
        crate::integration::admit_broadcast(selection, priority)
            .await?
            .to_string(),
    );
    Ok(())
}

/// Read one bounded page of reports after Broadcast completion.
#[command("broadcast:publication")]
async fn publication_status(
    selection: SelectionId,
    #[arg(default_value = "")] after: String,
    console: &mut Console,
) -> Result<()> {
    console.line(
        crate::integration::broadcast_status(selection, &after)
            .await?
            .to_string(),
    );
    Ok(())
}

/// Create a Stash for organizing Catalogue Items.
#[command("stash:create")]
async fn create_stash(name: String, console: &mut Console) -> Result<()> {
    let id = crate::catalogue::create_stash(&name).await?;
    console.line(serde_json::json!({ "id": id }).to_string());
    Ok(())
}

/// Make the Input's discovered Items visible in the Stash.
#[command("stash:input:attach")]
async fn attach_stash_input(stash: StashId, input: InputId) -> Result<()> {
    crate::catalogue::attach(stash, input).await
}

/// Read a bounded page of the Stash's members.
#[command("stash:items")]
async fn stash_items(
    stash: StashId,
    #[arg(default_value = "")] after: String,
    config: Section<ArchiveConfig>,
    console: &mut Console,
) -> Result<()> {
    console.line(serde_json::to_string(
        &crate::catalogue::members(stash, &after, config.root.as_ref().map(PathBuf::from)).await?,
    )?);
    Ok(())
}

/// Read persisted status for a single Assignment.
#[command("operations:status")]
async fn status(assignment: Uuid, console: &mut Console) -> Result<()> {
    console.line(serde_json::to_string(
        &operations::assignment_status(assignment.into()).await?,
    )?);
    Ok(())
}

/// Report durable Job phases, leased Attempts and independently observed local workers.
#[command("operations:summary")]
async fn operations_summary(
    #[arg(long)] resources: bool,
    config: Section<ArchiveConfig>,
    console: &mut Console,
) -> Result<()> {
    let vault = config.root().ok();
    console.line(serde_json::to_string(
        &operations::summary(resources, vault).await?,
    )?);
    Ok(())
}

/// Resume an Assignment whose automatic retry budget is exhausted.
#[command("operations:retry")]
async fn retry_assignment(assignment: Uuid) -> Result<()> {
    operations::retry(assignment.into()).await
}

/// Pause unclaimed work, or ask an active checkpoint-aware Assignment to pause.
#[command("operations:pause")]
async fn pause_assignment(assignment: Uuid) -> Result<()> {
    operations::pause(assignment.into(), |kind| {
        kind == crate::integration::DISCOVERY
    })
    .await
}

/// Clear a pause request or make safely paused work runnable again.
#[command("operations:resume")]
async fn resume_assignment(assignment: Uuid) -> Result<()> {
    operations::resume(assignment.into()).await
}

/// Cancel discovery or fixity without removing accepted observations or archives.
#[command("operations:cancel")]
async fn cancel_assignment(assignment: Uuid, config: Section<ArchiveConfig>) -> Result<()> {
    cancel(assignment, config.root().ok()).await
}

pub(crate) async fn cancel(assignment: Uuid, root: Option<PathBuf>) -> Result<()> {
    use operations::telemetry::{self, Activity};

    let cancellation = async {
        if let Some(root) = root
            && crate::integration::reconcile_acquisition(assignment.into(), root, true).await?
        {
            return Ok(());
        }
        operations::cancel(assignment.into(), async |tx, kind| match kind {
            VERIFY_OBJECT => Ok(()),
            crate::integration::DISCOVERY | crate::integration::EXTERNAL_DISCOVERY => {
                crate::integration::abandon_discovery(tx, assignment.into()).await
            }
            _ => Err(Error::msg(
                "This operation has no safe cancellation boundary",
            )),
        })
        .await
    };
    telemetry::measure(Activity::Cancel, cancellation, telemetry::classify).await
}

/// Finish publication and rebuild the SQL receipt for accepted acquisition custody.
#[command("input:reconcile-acquisition")]
async fn reconcile_acquisition(assignment: Uuid, config: Section<ArchiveConfig>) -> Result<()> {
    if !crate::integration::reconcile_acquisition(assignment.into(), config.root()?, false).await? {
        return Err(Error::msg("Unknown custody-backed acquisition Assignment"));
    }
    Ok(())
}

/// Resume a stopped v0.20 acquisition under a new Assignment.
#[command("input:resume-acquisition")]
async fn resume_acquisition(
    assignment: Uuid,
    config: Section<ArchiveConfig>,
    console: &mut Console,
) -> Result<()> {
    console.line(
        crate::integration::resume_stopped(assignment.into(), config.root()?)
            .await?
            .to_string(),
    );
    Ok(())
}

/// Capture only the declared component gaps of a verified partial acquisition.
#[command("input:retry-missing")]
async fn retry_missing(
    assignment: Uuid,
    config: Section<ArchiveConfig>,
    console: &mut Console,
) -> Result<()> {
    console.line(
        crate::integration::retry_missing(assignment.into(), config.root()?)
            .await?
            .to_string(),
    );
    Ok(())
}

/// Retain an exact unplanned legacy seal after quiescing all acquisition writers.
#[command("vault:retain-legacy-acquisition")]
async fn retain_legacy_acquisition(
    transaction: Uuid,
    candidate_sha512: String,
    #[arg(long)] quiesced: bool,
    config: Section<ArchiveConfig>,
) -> Result<()> {
    if !quiesced {
        return Err(Error::msg("Quiesce all legacy workers and pass --quiesced"));
    }
    let root = config.root()?;
    task::spawn_blocking(move || {
        Vault::open(&root)?
            .retain_ambiguous_acquisition(&transaction.to_string(), &candidate_sha512)
    })
    .await?
}

#[derive(Clone, Section)]
struct PluginConfig {
    #[env("STASHD_PLUGIN_ROOT")]
    root: Option<String>,
}

impl PluginConfig {
    fn root(&self) -> Result<PathBuf> {
        self.root.as_ref().map(PathBuf::from).ok_or_else(|| {
            Error::msg("Set STASHD_PLUGIN_ROOT to the absolute path of the private plugin store")
        })
    }
}

/// Resolve and configure an external Input pinned to one installed revision.
#[command("input:create-external")]
async fn create_external_input(
    plugin: String,
    revision: String,
    component: String,
    reference: String,
    #[arg(long)] producer_namespace: Option<String>,
    #[arg(long)] replace_input: Option<InputId>,
    config: Section<PluginConfig>,
    console: &mut Console,
) -> Result<()> {
    let input = crate::integration::configure_external(
        config.root()?,
        plugin,
        revision,
        component,
        reference,
        producer_namespace,
        replace_input,
    )
    .await?;
    console.line(input.to_string());
    Ok(())
}

/// Import an unpacked plugin package as an immutable revision.
#[command("plugin:install")]
async fn install_plugin(
    path: PathBuf,
    config: Section<PluginConfig>,
    console: &mut Console,
) -> Result<()> {
    let root = config.root()?;
    let installed = task::spawn_blocking(move || Packages::open(&root)?.install(&path)).await??;
    console.line(serde_json::to_string(&installed)?);
    Ok(())
}

/// Run probe or resolve against an exact external Input package revision.
#[command("input:external")]
async fn external_input(
    plugin: String,
    revision: String,
    component: String,
    method: InputMethod,
    reference: String,
    #[arg(long, default_value_t = 10)] timeout: u64,
    console: &mut Console,
) -> Result<()> {
    let root = laravel::config().section::<PluginConfig>().root()?;
    let packages = Packages::open(&root)?;
    let reply = run_input(
        packages,
        plugin,
        revision,
        component,
        method,
        reference,
        Duration::from_secs(timeout),
    )
    .await?;
    console.line(reply.into_json().to_string());
    Ok(())
}
