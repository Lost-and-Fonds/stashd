use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Seek};
use std::path::{Path, PathBuf};
use std::time::Duration;

use laravel::config::Section;
use laravel::console::{Console, command};
use laravel::{Error, Result, db, task};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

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

/// Report the local custody profile for deployment qualification.
#[command("custody:capabilities")]
async fn custody_capabilities(config: Section<ArchiveConfig>, console: &mut Console) -> Result<()> {
    let root = config.root()?;
    let status = task::spawn_blocking(move || custody::capabilities(&root)).await??;
    console.line(status.to_string());
    Ok(())
}

/// Run the Vault-local custody authority in the foreground.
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

const VERIFY_OBJECT: &str = "records.verify-object.v1";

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
#[command("operations:work")]
async fn work(
    #[arg(long)] limit: Option<u32>,
    #[arg(long)] once: bool,
    #[arg(long)] watch: bool,
    config: Section<ArchiveConfig>,
    console: &mut Console,
) -> Result<()> {
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::signal::unix::{SignalKind, signal};

    if watch && once {
        return Err(Error::msg("Choose either --watch or --once"));
    }
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let stopping = AtomicBool::new(false);
    let maximum = limit.unwrap_or(if once || watch { u32::MAX } else { 1 });
    let worker = operations::register_worker().await?;
    let drain = drain_work(&worker, maximum, watch, &stopping, config, console);
    tokio::pin!(drain);
    let result = tokio::select! {
        result = &mut drain => result,
        _ = async { tokio::select! { _ = terminate.recv() => {}, _ = interrupt.recv() => {} } } => {
            stopping.store(true, Ordering::Relaxed);
            drain.await
        }
    };
    let stopped = operations::stop_worker(&worker).await;
    result.and(stopped)
}

async fn drain_work(
    worker: &str,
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
        let result = async {
            match attempt.job_type() {
                VERIFY_OBJECT => verify_work(&attempt, config.root()?).await,
                crate::integration::DISCOVERY => crate::integration::discover(&attempt).await,
                crate::integration::EXTERNAL_DISCOVERY => {
                    crate::integration::discover_external(&attempt, || {
                        laravel::config().section::<PluginConfig>().root()
                    })
                    .await
                }
                crate::integration::ACQUISITION => {
                    crate::integration::acquire(&attempt, config.root()?)
                        .await
                        .map(Outcome::Succeeded)
                }
                crate::integration::EXTERNAL_ACQUISITION => {
                    crate::integration::acquire_external(&attempt, config.root()?, || {
                        laravel::config().section::<PluginConfig>().root()
                    })
                    .await
                }
                crate::integration::BROADCAST => {
                    crate::integration::build(&attempt, config.root()?)
                        .await
                        .map(Outcome::Succeeded)
                }
                _ => Err(Error::msg("No executor installed for the Job type")),
            }
        }
        .await;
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
            Err(error) => match error.downcast_ref::<crate::plugins::ProviderWait>() {
                Some(wait) => Outcome::ProviderWait(wait.0),
                None => Outcome::Failed(error.to_string()),
            },
        };
        operations::finish(&attempt, outcome).await?;
        console.line(serde_json::json!({ "assignment_id": attempt.assignment() }).to_string());
        executed += 1;
    }
    Ok(())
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
    id: Uuid,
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
    input: Uuid,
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
        crate::integration::admit_discovery(&input.to_string(), || config.root(), intent, priority)
            .await?;
    console.line(result.to_string());
    Ok(())
}

/// Inspect progress and coverage for a persisted Discovery Run.
#[command("input:discovery")]
async fn discovery_status(run: Uuid, console: &mut Console) -> Result<()> {
    console.line(crate::integration::discovery_status(&run.to_string()).await?);
    Ok(())
}

/// Read a bounded page of observations accepted for a Discovery Run.
#[command("input:discoveries")]
async fn discoveries(
    run: Uuid,
    #[arg(default_value = "")] after: String,
    console: &mut Console,
) -> Result<()> {
    console.line(
        crate::integration::discoveries(&run.to_string(), &after)
            .await?
            .to_string(),
    );
    Ok(())
}

/// Admit a bounded refill of per-file acquisition work from a finished Run.
#[command("input:acquire")]
async fn acquire_input(
    run: Uuid,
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
        crate::integration::admit_acquisition(&run.to_string(), config.root()?, priority)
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
    stash: Uuid,
    broadcast: Uuid,
    config: Section<ArchiveConfig>,
    console: &mut Console,
) -> Result<()> {
    console.line(
        crate::integration::select_stash(
            &stash.to_string(),
            &broadcast.to_string(),
            config.root()?,
        )
        .await?
        .to_string(),
    );
    Ok(())
}

/// Admit or replay a frozen Broadcast selection.
#[command("broadcast:build")]
async fn build_broadcast(
    selection: Uuid,
    #[arg(long)] interactive: bool,
    console: &mut Console,
) -> Result<()> {
    let priority = if interactive {
        Priority::Interactive
    } else {
        Priority::Routine
    };
    console.line(
        crate::integration::admit_broadcast(&selection.to_string(), priority)
            .await?
            .to_string(),
    );
    Ok(())
}

/// Read one bounded page of reports after Broadcast completion.
#[command("broadcast:publication")]
async fn publication_status(
    selection: Uuid,
    #[arg(default_value = "")] after: String,
    console: &mut Console,
) -> Result<()> {
    console.line(
        crate::integration::broadcast_status(&selection.to_string(), &after)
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
async fn attach_stash_input(stash: Uuid, input: Uuid) -> Result<()> {
    crate::catalogue::attach(&stash.to_string(), &input.to_string()).await
}

/// Read a bounded page of the Stash's members.
#[command("stash:items")]
async fn stash_items(
    stash: Uuid,
    #[arg(default_value = "")] after: String,
    console: &mut Console,
) -> Result<()> {
    console.line(serde_json::to_string(
        &crate::catalogue::members(&stash.to_string(), &after).await?,
    )?);
    Ok(())
}

/// Read persisted status for a single Assignment.
#[command("operations:status")]
async fn status(assignment: Uuid, console: &mut Console) -> Result<()> {
    let assignment = assignment.to_string();
    let json = db::query!(
        "SELECT json_build_object(
            'assignment_id', a.id, 'priority', a.priority, 'work_key', a.work_key, 'job_type', a.job_type,
            'state', states.phase, 'predecessor', a.predecessor,
            'cancel_requested_at', a.cancel_requested_at, 'cancelled_at', a.cancelled_at,
            'follow_up_watermark', CASE WHEN a.follow_up IS NOT NULL THEN a.observed_watermark END,
            'demands', (
                SELECT json_agg(json_build_object(
                    'id', d.id, 'result', d.result, 'error', d.error, 'cancelled_at', d.cancelled_at,
                    'retry_failures', d.retry_failures, 'available_at', d.available_at, 'attempts', (
                        SELECT count(*) FROM attempts t WHERE t.demand_id = d.id
                     ), 'open_attempt', (
                         SELECT json_build_object('id', t.id, 'worker_id', t.worker_id,
                             'started_at', t.started_at, 'lease_until', t.lease_until)
                         FROM attempts t WHERE t.demand_id=d.id AND t.ended_at IS NULL
                     ), 'last_failure', (
                        SELECT json_build_object('kind', t.failure_kind, 'message', t.failure, 'ended_at', t.ended_at)
                        FROM attempts t WHERE t.demand_id = d.id AND t.failure_kind IS NOT NULL
                        ORDER BY t.id DESC LIMIT 1
                    )
                ) ORDER BY d.id) FROM demands d WHERE d.assignment_id = a.id
            )
        )::text
        FROM assignments a JOIN operation_assignment_states states USING (id)
        WHERE a.id = {assignment}::text::uuid"
    )
    .scalar::<String>()
    .await?
    .ok_or_else(|| Error::msg("Assignment not found"))?;
    console.line(json);
    Ok(())
}

/// Report durable Job phases, leased Attempts and independently observed local workers.
#[command("operations:summary")]
async fn operations_summary(console: &mut Console) -> Result<()> {
    let ledger = db::query!(
        "SELECT json_build_object(
             'assignments', (SELECT coalesce(json_object_agg(phase,total),json_build_object())
              FROM (SELECT phase,count(*) total FROM operation_assignment_states GROUP BY phase) totals),
             'leased_attempts', (SELECT count(*) FROM attempts WHERE ended_at IS NULL AND lease_until>statement_timestamp()),
             'expired_attempts', (SELECT count(*) FROM attempts WHERE ended_at IS NULL AND lease_until<=statement_timestamp())
         )::text"
    ).scalar::<String>().await?.ok_or_else(|| Error::msg("Operations ledger is unavailable"))?;
    let mut summary: serde_json::Value = serde_json::from_str(&ledger)?;
    summary["processes"] = operations::observe_workers().await?;
    console.line(summary.to_string());
    Ok(())
}

/// Resume an Assignment whose automatic retry budget is exhausted.
#[command("operations:retry")]
async fn retry_assignment(assignment: Uuid) -> Result<()> {
    operations::retry(&assignment.to_string()).await
}

/// Pause unclaimed work, or ask an active checkpoint-aware Assignment to pause.
#[command("operations:pause")]
async fn pause_assignment(assignment: Uuid) -> Result<()> {
    operations::pause(&assignment.to_string(), |kind| {
        kind == crate::integration::DISCOVERY
    })
    .await
}

/// Clear a pause request or make safely paused work runnable again.
#[command("operations:resume")]
async fn resume_assignment(assignment: Uuid) -> Result<()> {
    operations::resume(&assignment.to_string()).await
}

/// Cancel discovery or fixity without removing accepted observations or archives.
#[command("operations:cancel")]
async fn cancel_assignment(assignment: Uuid) -> Result<()> {
    let assignment = assignment.to_string();
    operations::cancel(&assignment, async |tx, kind| match kind {
        VERIFY_OBJECT => Ok(()),
        crate::integration::DISCOVERY | crate::integration::EXTERNAL_DISCOVERY => {
            crate::integration::abandon_discovery(tx, &assignment).await
        }
        _ => Err(Error::msg(
            "This operation has no safe cancellation boundary",
        )),
    })
    .await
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
    config: Section<PluginConfig>,
    console: &mut Console,
) -> Result<()> {
    let input = crate::integration::configure_external(
        config.root()?,
        plugin,
        revision,
        component,
        reference,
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
    console.line(reply.to_string());
    Ok(())
}
