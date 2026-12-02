mod destination;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use laravel::db::{self, query};
use laravel::{Error, Result, task};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::operations::{self, Attempt, Priority, WorkKey};
use crate::records_and_archives::{Pin, Vault};

use super::{filesystem, separate};
use destination::{Destination, fold};

pub const BROADCAST: &str = "integration.filesystem-broadcast.v1";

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
        query!(tx, "LOCK TABLE inputs, broadcasts IN SHARE ROW EXCLUSIVE MODE").statement().await?;
        for other in query!(tx, "SELECT root FROM broadcasts WHERE root <> {root_text} UNION ALL SELECT root FROM inputs WHERE root IS NOT NULL")
            .select_as::<String>().await? {
            separate(&root, Path::new(&other))?;
            separate(&vault, Path::new(&other))?;
        }
        query!(tx,
            "INSERT INTO broadcasts (root) VALUES ({root_text})
             ON CONFLICT (root) DO UPDATE SET root=excluded.root RETURNING id::text"
        ).scalar::<String>().await?.ok_or_else(|| Error::msg("Broadcast configuration not stored"))
    }).await?;
    Ok(
        json!({ "id": id, "kind": "broadcast", "component": "filesystem", "settings": { "root": root_text } }),
    )
}

pub async fn select_stash(stash: &str, broadcast: &str, vault_root: PathBuf) -> Result<Value> {
    let vault = task::spawn_blocking(move || {
        Ok::<_, Error>(Vault::open(&vault_root)?.identity().urn().to_owned())
    })
    .await??;
    db::transaction(async |tx| {
        if query!(tx, "SELECT EXISTS (SELECT 1 FROM stashes WHERE id={stash}::text::uuid)").scalar::<bool>().await? != Some(true) {
            return Err(Error::msg("Stash not found"));
        }
        if query!(tx, "SELECT EXISTS (
            SELECT 1 FROM stash_inputs a JOIN discovery_runs r USING(input_id)
            JOIN acquisitions c ON c.run_id=r.id JOIN demands d ON d.assignment_id=c.assignment_id
            WHERE a.stash_id={stash}::text::uuid AND d.result IS NOT NULL
              AND d.input->>'vault'={vault} AND d.result->>'status' IN ('preserved','partial')
              AND EXISTS (SELECT 1 FROM inputs i WHERE i.id=a.input_id AND i.component='external')
        )").scalar::<bool>().await? == Some(true) {
            return Err(Error::msg("Filesystem Broadcast requires explicit destination paths for external acquisitions"));
        }
        let selection = query!(tx,
            "INSERT INTO broadcast_selections (broadcast_id, vault_id)
             VALUES ({broadcast}::text::uuid, {vault}) RETURNING id::text"
        ).scalar::<String>().await?.ok_or_else(|| Error::msg("Selection was not saved"))?;
        let items = query!(tx,
            "INSERT INTO broadcast_entries (selection_id, item_id, item_version)
             SELECT {selection}::text::uuid, item->>'object_id', item->>'version'
             FROM (
                SELECT DISTINCT ON (s.item_uri) d.result->'item' AS item
                FROM stash_inputs a JOIN catalogue_sources s USING(input_id)
                JOIN discovery_items i USING(input_id,source_id)
                JOIN acquisitions c USING(run_id,source_id)
                JOIN demands d ON d.assignment_id=c.assignment_id
                WHERE a.stash_id={stash}::text::uuid AND d.result IS NOT NULL AND d.input->>'vault'={vault}
                ORDER BY s.item_uri, d.finished_at DESC, d.id DESC
             ) saved"
        ).insert().await?.rows_affected();
        Ok(json!({ "id": selection, "items": items }))
    }).await
}

#[derive(Deserialize, Serialize)]
struct Build {
    selection: String,
}

pub async fn admit_broadcast(selection: &str, priority: Priority) -> Result<Value> {
    let job = Build {
        selection: selection.into(),
    };
    let key = WorkKey::new(selection.into())?;
    db::transaction(async |tx| {
        let current = query!(tx, "SELECT assignment_id::text FROM broadcast_selections WHERE id={selection}::text::uuid FOR UPDATE")
            .scalar::<Option<String>>().await?.ok_or_else(|| Error::msg("Frozen selection not found"))?;
        if let Some(assignment) = &current
            && query!(tx, "SELECT EXISTS (SELECT 1 FROM demands WHERE assignment_id={assignment}::text::uuid AND result IS NOT NULL)")
                .scalar::<bool>().await? == Some(true)
        {
            return Ok(json!({"selection_id":selection,"assignment_id":assignment}));
        }
        let assignment = operations::admit(tx, BROADCAST, &key, &job, priority).await?;
        query!(tx,
            "UPDATE broadcast_selections SET assignment_id={assignment}::text::uuid WHERE id={selection}::text::uuid"
        ).update().await?;
        Ok(json!({"selection_id":selection,"assignment_id":assignment}))
    }).await
}

pub async fn build(attempt: &Attempt, vault_root: PathBuf) -> Result<Value> {
    let job: Build = serde_json::from_str(attempt.input())?;
    let selection = &job.selection;
    let assignment = attempt.assignment().to_string();
    let (vault_id, root) = query!(
        "SELECT s.vault_id,b.root FROM broadcast_selections s JOIN broadcasts b ON b.id=s.broadcast_id
         WHERE s.id={selection}::text::uuid AND s.assignment_id={assignment}::text::uuid"
    ).select_one_as::<(String,String)>().await?.ok_or_else(|| Error::msg("Broadcast does not belong to this Assignment"))?;
    let (vault, output) = supervised(attempt, move || {
        let output = filesystem::root_path(PathBuf::from(root), true)?;
        let vault_root = filesystem::root_path(vault_root, false)?;
        separate(&output, &vault_root)?;
        let vault = Vault::open(&vault_root)?;
        if vault.identity().urn() != vault_id {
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
        query!(
            tx,
            "DELETE FROM broadcast_names WHERE selection_id={selection}::text::uuid"
        )
        .delete()
        .await?;
        query!(
            tx,
            "UPDATE broadcast_entries SET report=NULL WHERE selection_id={selection}::text::uuid"
        )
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
    selection: &str,
    vault: &Arc<Vault>,
    output: &Arc<Destination>,
) -> Result<()> {
    let mut after = String::new();
    loop {
        let rows = query!(
            "SELECT item_id,item_version FROM broadcast_entries WHERE selection_id={selection}::text::uuid
             AND item_id > {after} ORDER BY item_id LIMIT 100"
        ).select_as::<(String,String)>().await?;
        let Some(last) = rows.last() else {
            return Ok(());
        };
        after = last.0.clone();
        let archive = vault.clone();
        let destination = output.clone();
        let plan = supervised(attempt, move || {
            rows.into_iter()
                .map(|(id, version)| plan_entry(&archive, &destination, id, &version))
                .collect::<Result<Vec<_>>>()
        })
        .await?;
        operations::checkpoint(attempt, async |tx| {
            for row in plan {
                let binding = serde_json::to_string(&names(&row.path))?;
                let accepted = query!(tx,
                    "INSERT INTO broadcast_names (selection_id,folded,path,directory)
                     SELECT {selection}::text::uuid, p.folded, p.path, p.directory
                     FROM json_to_recordset({binding}::text::json) AS p(folded text,path text,directory boolean)
                     ON CONFLICT (selection_id,folded) DO UPDATE SET path=excluded.path
                     WHERE broadcast_names.directory AND excluded.directory AND broadcast_names.path=excluded.path"
                ).insert().await?.rows_affected();
                if accepted != row.path.split('/').count() as u64 {
                    return Err(Error::msg("Duplicate, case-folding or file/directory destination collision"));
                }
                let version = row.pin.version.to_string();
                query!(tx,
                    "UPDATE broadcast_entries SET asset_id={row.pin.object_id},asset_version={version},path={row.path}
                     WHERE selection_id={selection}::text::uuid AND item_id={row.item}"
                ).update().await?;
            }
            Ok(())
        }).await?;
    }
}

async fn publish(
    attempt: &Attempt,
    selection: &str,
    vault: &Arc<Vault>,
    output: &Arc<Destination>,
) -> Result<u64> {
    let mut after = String::new();
    let mut files = 0_u64;
    loop {
        let rows = query!(
            "SELECT item_id,asset_id,asset_version,path FROM broadcast_entries
             WHERE selection_id={selection}::text::uuid AND item_id > {after} ORDER BY item_id LIMIT 100"
        ).select_as::<(String,String,String,String)>().await?;
        if rows.is_empty() {
            return Ok(files);
        }
        for (item, asset, version, path) in rows {
            let version = version.parse()?;
            let archive = vault.clone();
            let destination = output.clone();
            let path_for_copy = path.clone();
            let staged = supervised(attempt, move || {
                let (stream, evidence) = archive.read_asset_file(&asset, version, "data.bin")?;
                destination.stage(&path_for_copy, stream, evidence)
            })
            .await?;
            operations::checkpoint(attempt, async |tx| {
                let status = staged.publish(output, &path)?;
                let report = json!({"path":path,"status":status,"size":staged.evidence.size,"sha512":staged.evidence.digest}).to_string();
                query!(tx,
                    "UPDATE broadcast_entries SET report={report}::text::json
                     WHERE selection_id={selection}::text::uuid AND item_id={item}"
                ).update().await?;
                Ok(())
            }).await?;
            after = item;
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
    item: String,
    path: String,
    pin: Pin,
}

fn plan_entry(vault: &Vault, output: &Destination, item: String, version: &str) -> Result<Entry> {
    let (_, record) = vault.read_item(&item, Some(version.parse()?))?;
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
    if asset.item_object_id != item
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

#[derive(Serialize)]
struct Name<'a> {
    folded: String,
    path: &'a str,
    directory: bool,
}

fn names(path: &str) -> Vec<Name<'_>> {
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
        .collect()
}

pub async fn broadcast_status(selection: &str, after: &str) -> Result<Value> {
    let status = query!(
        "SELECT CASE WHEN EXISTS (SELECT 1 FROM demands WHERE assignment_id=s.assignment_id AND result IS NOT NULL)
                     THEN 'complete'
                     WHEN EXISTS (SELECT 1 FROM demands WHERE assignment_id=s.assignment_id AND error IS NOT NULL)
                     THEN 'failed' ELSE 'pending' END
         FROM broadcast_selections s WHERE s.id={selection}::text::uuid"
    ).scalar::<String>().await?.ok_or_else(|| Error::msg("Frozen selection not found"))?;
    let mut rows = Vec::new();
    if status == "complete" {
        rows = query!(
            "SELECT item_id,report::text FROM broadcast_entries WHERE selection_id={selection}::text::uuid
             AND item_id > {after} ORDER BY item_id LIMIT 101"
        ).select_as::<(String,String)>().await?;
    }
    let next = (rows.len() > 100).then(|| rows[99].0.clone());
    let reports = rows
        .into_iter()
        .take(100)
        .map(|(_, report)| serde_json::from_str::<Value>(&report))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(json!({"selection_id":selection,"status":status,"items":reports,"next":next}))
}
