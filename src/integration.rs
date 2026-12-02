mod acquisition;
mod broadcast;
mod external;
mod filesystem;

pub use acquisition::{
    ACQUISITION, EXTERNAL_ACQUISITION, acquire, acquire_external, acquisition_status, acquisitions,
    admit_acquisition,
};
pub(crate) use acquisition::{custody_backed, custody_failure_kind, reconcile_acquisition};
pub use broadcast::{
    BROADCAST, admit_broadcast, broadcast_status, build, create_broadcast, select_stash,
};
pub use external::{EXTERNAL_DISCOVERY, configure_external, discover_external};

use std::path::{Path, PathBuf};

use laravel::db::{self, query};
use laravel::{Error, Result, task};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::catalogue;
use crate::event_management::{
    DiscoveryCheckpointCommitted, DiscoveryCoverage, DiscoveryRunCompleted,
};
use crate::operations::{self, Attempt, Outcome, Priority, WorkKey};

pub const DISCOVERY: &str = "integration.filesystem-discovery.v1";

pub async fn create_filesystem_input(
    root: PathBuf,
    vault: PathBuf,
    restore: Option<Uuid>,
) -> Result<Value> {
    if let Some(id) = restore {
        let id = id.to_string();
        if query!("SELECT EXISTS(SELECT 1 FROM inputs WHERE id={id}::text::uuid)")
            .scalar::<bool>()
            .await?
            == Some(true)
        {
            return Err(Error::msg("This Filesystem Input is already configured"));
        }
    }
    let restored_id = restore.map(|id| id.to_string());
    let (root, vault, claims) = task::spawn_blocking(move || {
        let root = filesystem::root_path(root, false)?;
        let vault = filesystem::root_path(vault, true)?;
        separate(&root, &vault)?;
        let claims = restore
            .map(|id| {
                let archive = crate::records_and_archives::Vault::open(&vault)?;
                crate::records_and_archives::custody::Client::finish_filesystem_captures(
                    &archive, id,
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
        query!(tx, "LOCK TABLE inputs, broadcasts IN SHARE ROW EXCLUSIVE MODE")
            .statement()
            .await?;
        for other in query!(tx, "SELECT root FROM inputs WHERE root <> {root_text} UNION ALL SELECT root FROM broadcasts")
            .select_as::<String>()
            .await?
        {
            separate(&root, Path::new(&other))?;
            separate(&vault, Path::new(&other))?;
        }
        if let Some((id, claims)) = restored_id.as_ref().zip(claims.as_ref()) {
            query!(tx,
                "INSERT INTO inputs (id,component,root) VALUES ({id}::text::uuid,'filesystem',{root_text})"
            ).insert().await?;
            catalogue::restore_filesystem(tx, id, claims).await?;
            return Ok(id.clone());
        }
        query!(
            tx,
            "INSERT INTO inputs (component, root) VALUES ('filesystem', {root_text})
             ON CONFLICT (root) DO UPDATE SET root=excluded.root RETURNING id::text"
        )
        .scalar::<String>()
        .await?
        .ok_or_else(|| Error::msg("Input configuration not stored"))
    })
    .await?;
    Ok(
        json!({ "id": id, "kind": "input", "component": "filesystem", "settings": { "root": root_text } }),
    )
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
    run: String,
    input: String,
    root: PathBuf,
    vault: PathBuf,
}

pub async fn admit_discovery(
    input: &str,
    vault: impl FnOnce() -> Result<PathBuf>,
    intent: Intent,
    priority: Priority,
) -> Result<Value> {
    db::transaction(async |tx| {
        let mode = intent.as_str();
        let (component, root) = query!(
            tx,
            "SELECT component, root FROM inputs WHERE id={input}::text::uuid FOR NO KEY UPDATE"
        )
        .select_one_as::<(String, Option<String>)>()
        .await?
        .ok_or_else(|| Error::msg("Input not found"))?;
        let existing = query!(
            tx,
            "SELECT r.id::text, a.id::text, a.ended_at IS NULL, a.job_type, a.work_key,
                    d.input::text FROM discovery_runs r
             JOIN assignments a ON a.id=r.assignment_id JOIN demands d ON d.assignment_id=a.id
             WHERE r.input_id={input}::text::uuid AND r.intent={mode}
                AND ((r.coverage IS NULL AND r.abandoned_at IS NULL) OR a.ended_at IS NULL)"
        )
        .select_one_as::<(String, String, bool, String, String, String)>()
        .await?;
        let (run, kind, key, job) = match existing {
            Some((run, assignment, active, kind, key, job)) => {
                if active {
                    operations::promote(tx, &assignment, priority).await?;
                    return Ok(json!({ "run_id": run, "assignment_id": assignment }));
                }
                (run, kind, key, job)
            }
            None => {
                let run = Uuid::new_v4().to_string();
                let (kind, job) = match component.as_str() {
                    "filesystem" => {
                        if intent != Intent::Complete {
                            return Err(Error::msg("Filesystem currently supports complete scans"));
                        }
                        let root = root.ok_or_else(|| Error::msg("Missing Filesystem root"))?;
                        (
                            DISCOVERY,
                            serde_json::to_string(&Discovery {
                                run: run.clone(),
                                input: input.into(),
                                vault: vault()?,
                                root: root.into(),
                            })?,
                        )
                    }
                    "external" => (
                        EXTERNAL_DISCOVERY,
                        serde_json::to_string(&external::job(tx, input, &run, intent).await?)?,
                    ),
                    _ => return Err(Error::msg("No discovery adapter for the configured Input")),
                };
                (run, kind.into(), format!("{input}/{mode}"), job)
            }
        };
        // Freeze separate mode intent now; serialize execution while both modes
        // share a completed refresh baseline. The Input row serializes admission.
        let predecessor = query!(
            tx,
            "SELECT a.id::text FROM discovery_runs r JOIN assignments a ON a.id=r.assignment_id
             WHERE r.input_id={input}::text::uuid AND r.intent<> {mode} AND a.ended_at IS NULL"
        )
        .scalar::<String>()
        .await?;
        let assignment = operations::admit_saved(
            tx,
            &kind,
            &WorkKey::new(key)?,
            &job,
            priority,
            predecessor.as_deref(),
        )
        .await?;
        query!(
            tx,
            "INSERT INTO discovery_runs (id, input_id, assignment_id, intent)
             VALUES ({run}::text::uuid, {input}::text::uuid, {assignment}::text::uuid, {mode})
             ON CONFLICT (id) DO UPDATE SET assignment_id=excluded.assignment_id"
        )
        .insert()
        .await?;
        Ok(json!({ "run_id": run, "assignment_id": assignment }))
    })
    .await
}

pub(crate) async fn abandon_discovery(
    tx: &mut laravel::db::AnyTransaction<'_>,
    assignment: &str,
) -> Result<()> {
    let changed = query!(
        tx,
        "UPDATE discovery_runs SET abandoned_at=clock_timestamp()
         WHERE assignment_id={assignment}::text::uuid AND coverage IS NULL AND abandoned_at IS NULL"
    )
    .update()
    .await?;
    if changed != 1 {
        return Err(Error::msg(
            "Discovery already committed terminal coverage or has no open Run",
        ));
    }
    Ok(())
}

#[derive(Clone, Copy, Deserialize, PartialEq, Serialize)]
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
    let run = &job.run;
    let assignment = attempt.assignment().to_string();
    let (mut expected, coverage) = query!(
        "SELECT continuation, coverage::text FROM discovery_runs WHERE id={run}::text::uuid AND assignment_id={assignment}::text::uuid"
    ).select_one_as::<(Option<String>, Option<String>)>().await?
        .ok_or_else(|| Error::msg("Discovery Run no longer belongs to this Assignment"))?;
    if let Some(coverage) = coverage {
        return Ok(Outcome::Succeeded(
            json!({"run_id": run, "coverage": serde_json::from_str::<Value>(&coverage)? }),
        ));
    }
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
                (None, Some(serde_json::to_string(coverage)?))
            }
        };
        let batch = encode_observations(observations.iter().map(|item| (&item.id, item)))?;
        let input = &job.input;
        operations::renew(attempt, operations::ATTEMPT_LEASE).await?;
        save_batch(
            attempt,
            Batch {
                run,
                input,
                expected: expected.as_deref(),
                batch: &batch,
                continuation: continuation.as_deref(),
                coverage: cover.as_deref(),
                refresh: None,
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

struct Batch<'a> {
    run: &'a str,
    input: &'a str,
    expected: Option<&'a str>,
    batch: &'a str,
    continuation: Option<&'a str>,
    coverage: Option<&'a str>,
    refresh: Option<Option<&'a str>>,
}

fn encode_observations(
    items: impl Iterator<Item = (impl AsRef<str>, impl Serialize)>,
) -> Result<String> {
    // PostgreSQL text cannot represent NUL. Keep the wire observation as
    // escaped JSON in the SQL input envelope and cast it back to JSON on insert.
    let rows = items
        .map(|(id, item)| {
            Ok(json!({"id": id.as_ref(), "observation": serde_json::to_string(&item)?}))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(serde_json::to_string(&rows)?)
}

async fn save_batch(attempt: &Attempt, update: Batch<'_>) -> Result<()> {
    let Batch {
        run,
        input,
        expected,
        batch,
        continuation,
        coverage,
        refresh,
    } = update;
    #[derive(Deserialize)]
    struct Coverage {
        kind: DiscoveryCoverage,
    }
    let terminal = coverage.map(serde_json::from_str::<Coverage>).transpose()?;
    let assignment = attempt.assignment().to_string();
    let checkpoint = operations::checkpoint(attempt, async |tx| {
        let checkpoint = query!(tx,
            "UPDATE discovery_runs SET continuation={continuation}, coverage={coverage}::text::json, batches=batches+1
             WHERE id={run}::text::uuid AND assignment_id={assignment}::text::uuid
                    AND coverage IS NULL AND abandoned_at IS NULL AND continuation IS NOT DISTINCT FROM {expected}
             RETURNING batches"
        ).scalar::<i32>().await?
            .ok_or_else(|| Error::msg("Discovery batch no longer belongs to the active checkpoint"))?;
        catalogue::observe(tx, input, batch).await?;
        query!(tx,
            "INSERT INTO discovery_items (run_id, input_id, source_id, observation)
             SELECT {run}::text::uuid, {input}::text::uuid, item->>'id', (item->>'observation')::json
             FROM json_array_elements({batch}::text::json) item
             ON CONFLICT (run_id, source_id) DO UPDATE SET observation=excluded.observation"
        ).insert().await?;
        if let Some(refresh) = refresh {
            query!(tx, "UPDATE external_input_pins SET refresh_state={refresh} WHERE input_id={input}::text::uuid")
                .update().await?;
        }
        Ok(checkpoint)
    }).await?;

    // Listener failures must not turn an accepted batch into a failed RPC acknowledgement.
    let dispatched = match terminal {
        Some(Coverage { kind }) => {
            laravel::event::dispatch(DiscoveryRunCompleted {
                run_id: run.into(),
                coverage: kind,
            })
            .await
        }
        None => {
            laravel::event::dispatch(DiscoveryCheckpointCommitted {
                run_id: run.into(),
                checkpoint,
            })
            .await
        }
    };
    if dispatched.is_err() {
        tracing::warn!(
            run,
            "Accepted discovery event could not be delivered to its listener"
        );
    }
    Ok(())
}

pub async fn discovery_status(run: &str) -> Result<String> {
    query!(
        "SELECT json_build_object(
            'id', r.id, 'input_id', r.input_id, 'assignment_id', r.assignment_id,
            'status', CASE WHEN a.cancelled_at IS NOT NULL THEN 'cancelled'
                           WHEN r.abandoned_at IS NOT NULL THEN 'cancelling'
                           WHEN r.coverage IS NOT NULL THEN 'finished' ELSE 'running' END,
            'coverage', r.coverage, 'batches', r.batches, 'continuation', r.continuation,
            'items', (SELECT count(*) FROM discovery_items WHERE run_id=r.id)
         )::text FROM discovery_runs r JOIN assignments a ON a.id=r.assignment_id WHERE r.id={run}::text::uuid"
    )
    .scalar()
    .await?
    .ok_or_else(|| Error::msg("Discovery Run not found"))
}

pub async fn discoveries(run: &str, after: &str) -> Result<Value> {
    let rows = query!(
        "SELECT d.source_id, d.observation::text, s.item_uri
         FROM discovery_items d JOIN catalogue_sources s USING(input_id,source_id)
         WHERE d.run_id={run}::text::uuid AND d.source_id > {after} ORDER BY d.source_id LIMIT 101"
    )
    .select_as::<(String, String, String)>()
    .await?;
    let next = (rows.len() > 100).then(|| rows[99].0.clone());
    let items = rows
        .into_iter()
        .take(100)
        .map(|(source_id, observation, item_uri)| {
            let observation: Value = serde_json::from_str(&observation)?;
            Ok(json!({"source_id": source_id, "item_uri": item_uri, "observation": observation}))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(json!({"items": items, "next": next }))
}
