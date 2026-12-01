mod acquisition;
mod broadcast;
mod filesystem;

pub use acquisition::{ACQUISITION, acquire, acquisition_status, admit_acquisition};
pub use broadcast::{
    BROADCAST, admit_broadcast, broadcast_status, build, create_broadcast, select_stash,
};

use std::path::{Path, PathBuf};

use laravel::db::{self, query};
use laravel::{Error, Result, task};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::catalogue;
use crate::operations::{self, Attempt, Priority, WorkKey};

pub const DISCOVERY: &str = "integration.filesystem-discovery.v1";

pub async fn create_filesystem_input(root: PathBuf, vault: PathBuf) -> Result<Value> {
    let (root, vault) = task::spawn_blocking(move || {
        let root = filesystem::root_path(root, false)?;
        let vault = filesystem::root_path(vault, true)?;
        separate(&root, &vault)?;
        Ok::<_, Error>((root, vault))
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

pub async fn admit_discovery(input: &str, vault: PathBuf, priority: Priority) -> Result<Value> {
    let key = WorkKey::new(format!("{input}/complete"))?;
    db::transaction(async |tx| {
        let root = query!(tx, "SELECT root FROM inputs WHERE id={input}::text::uuid AND component='filesystem' FOR UPDATE")
            .scalar::<String>().await?.ok_or_else(|| Error::msg("Filesystem Input not found"))?;
        let run = query!(tx, "SELECT id::text FROM discovery_runs WHERE input_id={input}::text::uuid AND coverage IS NULL")
            .scalar::<String>().await?.unwrap_or_else(|| Uuid::new_v4().to_string());
        let job = Discovery { run: run.clone(), input: input.into(), vault, root: root.into() };
        let assignment = operations::admit(tx, DISCOVERY, &key, &job, priority).await?;
        query!(tx,
            "INSERT INTO discovery_runs (id, input_id, assignment_id) VALUES ({run}::text::uuid, {input}::text::uuid, {assignment}::text::uuid)
             ON CONFLICT (id) DO UPDATE SET assignment_id=excluded.assignment_id"
        ).insert().await?;
        Ok(json!({ "run_id": run, "assignment_id": assignment }))
    }).await
}

pub async fn discover(attempt: &Attempt) -> Result<Value> {
    let job: Discovery = serde_json::from_str(attempt.input())?;
    let run = &job.run;
    let assignment = attempt.assignment();
    let (mut expected, coverage) = query!(
        "SELECT continuation, coverage::text FROM discovery_runs WHERE id={run}::text::uuid AND assignment_id={assignment}::text::uuid"
    ).select_one_as::<(Option<String>, Option<String>)>().await?
        .ok_or_else(|| Error::msg("Discovery Run no longer belongs to this Assignment"))?;
    if let Some(coverage) = coverage {
        return Ok(json!({"run_id": run, "coverage": serde_json::from_str::<Value>(&coverage)? }));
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
        let batch = serde_json::to_string(&observations)?;
        let input = &job.input;
        operations::renew(attempt, operations::ATTEMPT_LEASE).await?;
        operations::checkpoint(attempt, async |tx| {
            let changed = query!(tx,
                "UPDATE discovery_runs SET continuation={continuation}, coverage={cover}::text::json, batches=batches+1
                 WHERE id={run}::text::uuid AND assignment_id={assignment}::text::uuid
                       AND coverage IS NULL AND continuation IS NOT DISTINCT FROM {expected}"
            ).update().await?;
            if changed != 1 {
                return Err(Error::msg("Discovery batch no longer belongs to the active checkpoint"));
            }
            catalogue::observe(tx, input, &batch).await?;
            query!(tx,
                "INSERT INTO discovery_items (run_id, input_id, source_id, observation)
                 SELECT {run}::text::uuid, {input}::text::uuid, item->>'id', item
                 FROM json_array_elements({batch}::text::json) item
                 ON CONFLICT (run_id, source_id) DO UPDATE SET observation=excluded.observation"
            ).insert().await?;
            Ok(())
        }).await?;
        expected = continuation;
        if let filesystem::Progress::Finished(coverage) = progress {
            return Ok(json!({"run_id": run, "coverage": coverage}));
        }
    }
}

pub async fn discovery_status(run: &str) -> Result<String> {
    query!(
        "SELECT json_build_object(
            'id', r.id, 'input_id', r.input_id, 'assignment_id', r.assignment_id,
            'status', CASE WHEN r.coverage IS NOT NULL THEN 'finished' ELSE 'running' END,
            'coverage', r.coverage, 'batches', r.batches, 'continuation', r.continuation,
            'items', (SELECT count(*) FROM discovery_items WHERE run_id=r.id)
        )::text FROM discovery_runs r WHERE r.id={run}::text::uuid"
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
