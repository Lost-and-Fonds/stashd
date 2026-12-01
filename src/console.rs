use std::io;
use std::path::PathBuf;
use std::time::Duration;

use laravel::config::Section;
use laravel::console::{Console, command};
use laravel::{Error, Result, db, task};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::operations::{self, Outcome, Priority, WorkKey};
use crate::plugins::{InputMethod, Packages, run_input};
use crate::records_and_archives::{Inspection, Vault, Version};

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
        if !destination.is_absolute() || destination.starts_with(&root) {
            return Err(Error::msg(
                "Export requires an absolute destination outside the Vault",
            ));
        }
        let parent = destination
            .parent()
            .ok_or_else(|| Error::msg("Export destination must name a file"))?
            .canonicalize()?;
        if parent.starts_with(root.canonicalize()?) {
            return Err(Error::msg("Export cannot write inside the Vault"));
        }
        let destination = parent.join(
            destination
                .file_name()
                .ok_or_else(|| Error::msg("Export destination must name a file"))?,
        );
        let mut source = Vault::open(&root)?.read_file(&object, version, &logical_path)?;
        let mut tempfile = tempfile::NamedTempFile::new_in(parent)?;
        io::copy(&mut source, &mut tempfile)?;
        tempfile.persist_noclobber(destination)?;
        Ok::<_, Error>(())
    })
    .await?
}

const VERIFY_OBJECT: &str = "records.verify-object.v1";
const LEASE: Duration = Duration::from_secs(30);

#[derive(Serialize, Deserialize)]
struct VerifyObject {
    vault: String,
    object: String,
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
    let vault = task::spawn_blocking(move || Vault::open(&root)).await??;
    let job = VerifyObject {
        vault: vault.identity().urn().to_owned(),
        object,
    };
    let key = WorkKey::new(format!("{}/{}", job.vault, job.object))?;
    let priority = if interactive {
        Priority::Interactive
    } else {
        Priority::Routine
    };
    let id = db::transaction(async |tx| {
        operations::admit(tx, VERIFY_OBJECT, &key, &job, priority).await
    })
    .await?;
    console.line(serde_json::json!({ "assignment_id": id }).to_string());
    Ok(())
}

/// Execute up to the requested number of eligible Operations Attempts.
#[command("operations:work")]
async fn work(
    #[arg(long, default_value_t = 1)] limit: u32,
    config: Section<ArchiveConfig>,
    console: &mut Console,
) -> Result<()> {
    let root = config.root()?;
    for _ in 0..limit {
        let Some(attempt) = operations::claim(VERIFY_OBJECT, LEASE).await? else {
            break;
        };
        let job: VerifyObject = serde_json::from_str(attempt.input())?;
        let path = root.clone();
        let mut inspection = task::spawn_blocking(move || {
            let vault = Vault::open(&path)?;
            if vault.identity().urn() != job.vault {
                return Err(Error::msg("Configured Vault changed since admission"));
            }
            vault.inspect_object(&job.object)
        });
        let outcome: Outcome<Inspection> = loop {
            tokio::select! {
                result = &mut inspection => break match result? {
                    Ok(inspection) => Outcome::Succeeded(inspection),
                    Err(error) => Outcome::Failed(error.to_string()),
                },
                _ = tokio::time::sleep(LEASE / 3) => {
                    if let Err(error) = operations::renew(&attempt, LEASE).await {
                        // Blocking local I/O cannot be aborted. Wait without publishing its result.
                        let _ = inspection.await;
                        return Err(error);
                    }
                }
            }
        };
        operations::finish(&attempt, outcome).await?;
        console.line(serde_json::json!({ "assignment_id": attempt.assignment() }).to_string());
    }
    Ok(())
}

/// Read persisted status for a single Assignment.
#[command("operations:status")]
async fn status(assignment: Uuid, console: &mut Console) -> Result<()> {
    let assignment = assignment.to_string();
    let json = db::query!(
        "SELECT json_build_object(
            'assignment_id', a.id, 'priority', a.priority,
            'state', CASE
                WHEN a.ended_at IS NOT NULL AND EXISTS (
                    SELECT 1 FROM demands WHERE assignment_id = a.id AND error IS NOT NULL
                ) THEN 'failed'
                WHEN a.ended_at IS NOT NULL THEN 'completed'
                WHEN EXISTS (
                    SELECT 1 FROM demands d JOIN attempts t ON t.demand_id = d.id
                    WHERE d.assignment_id = a.id AND t.ended_at IS NULL
                      AND t.lease_until > clock_timestamp()
                ) THEN 'running'
                ELSE 'queued' END,
            'demands', (
                SELECT json_agg(json_build_object(
                    'id', d.id, 'result', d.result, 'error', d.error, 'attempts', (
                        SELECT count(*) FROM attempts t WHERE t.demand_id = d.id
                    )
                ) ORDER BY d.id) FROM demands d WHERE d.assignment_id = a.id
            )
        )::text
        FROM assignments a WHERE a.id = {assignment}::text::uuid"
    )
    .scalar::<String>()
    .await?
    .ok_or_else(|| Error::msg("Assignment not found"))?;
    console.line(json);
    Ok(())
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
