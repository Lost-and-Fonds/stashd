use std::path::PathBuf;
use std::sync::Arc;

use laravel::db::{self, query};
use laravel::{Error, Result, task};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::operations::{self, Attempt, Outcome, Priority, WorkKey};
use crate::plugins::{Packages, invoke_acquire};
use crate::records_and_archives::{FilesystemPreparation, PreparedCustody, Vault};

use super::{external, filesystem, separate};

pub const ACQUISITION: &str = "acquisition.filesystem-file.v1";
pub const EXTERNAL_ACQUISITION: &str = "acquisition.external.v1";
const MAX_OUTSTANDING: i64 = 100;

#[derive(Deserialize, Serialize)]
struct Acquisition {
    run: String,
    source: String,
    transaction: String,
    vault: String,
}

pub async fn admit_acquisition(run: &str, root: PathBuf, priority: Priority) -> Result<Value> {
    let vault = task::spawn_blocking(move || {
        Ok::<_, Error>(Vault::open(&root)?.identity().urn().to_owned())
    })
    .await??;
    db::transaction(async |tx| {
        let (input, component) = query!(tx,
            "SELECT i.id::text, i.component FROM inputs i JOIN discovery_runs r ON r.input_id=i.id
             WHERE r.id={run}::text::uuid AND r.coverage IS NOT NULL
             FOR NO KEY UPDATE OF i"
        ).select_one_as::<(String,String)>().await?.ok_or_else(|| Error::msg("Finish discovery before admitting acquisition"))?;
        let kind = match component.as_str() {
            "filesystem" => ACQUISITION,
            "external" => EXTERNAL_ACQUISITION,
            _ => return Err(Error::msg("No acquisition adapter for the configured Input")),
        };
        if query!(tx,
            "SELECT EXISTS (
                SELECT 1 FROM acquisitions c JOIN demands d ON d.assignment_id=c.assignment_id
                WHERE c.run_id={run}::text::uuid AND (d.input->>'vault') IS DISTINCT FROM {vault}
            )"
        ).scalar::<bool>().await? == Some(true) {
            return Err(Error::msg("Configured Vault differs from the Run's admitted acquisitions"));
        }
        if query!(tx,
            "SELECT EXISTS (
                SELECT 1 FROM acquisitions c JOIN discovery_runs r ON r.id=c.run_id
                JOIN demands d ON d.assignment_id=c.assignment_id
                WHERE r.input_id={input}::text::uuid AND c.run_id<>{run}::text::uuid AND d.result IS NULL
            )"
        ).scalar::<bool>().await? == Some(true) {
            return Err(Error::msg("Resolve the other unfinished acquisition run for this Input first"));
        }
        let outstanding = query!(tx,
            "SELECT count(*) FROM acquisitions c JOIN demands d ON d.assignment_id=c.assignment_id
             WHERE c.run_id={run}::text::uuid AND d.result IS NULL"
        ).scalar::<i64>().await?.unwrap_or(0);
        let fresh = (MAX_OUTSTANDING - outstanding).max(0);
        let rows = query!(tx,
            "SELECT s.source_id, s.item_uri, c.transaction_id::text, c.assignment_id::text
             FROM discovery_items i JOIN catalogue_sources s USING(input_id,source_id)
             LEFT JOIN acquisitions c USING(run_id,source_id)
             LEFT JOIN assignments a ON c.assignment_id=a.id
             LEFT JOIN demands d ON d.assignment_id=a.id
             WHERE i.run_id={run}::text::uuid AND a.ended_at IS NOT NULL AND d.error IS NOT NULL
             UNION ALL
             (SELECT s.source_id, s.item_uri, NULL::text, NULL::text
              FROM discovery_items i JOIN catalogue_sources s USING(input_id,source_id)
              LEFT JOIN acquisitions c USING(run_id,source_id)
              WHERE i.run_id={run}::text::uuid AND c.assignment_id IS NULL ORDER BY s.source_id LIMIT {fresh})"
        ).select_as::<(String, String, Option<String>, Option<String>)>().await?;
        let mut admitted = 0;
        for (source, uri, transaction, previous) in rows {
            let transaction = transaction.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            let job = Acquisition { run: run.into(), source, transaction, vault: vault.clone() };
            let key = WorkKey::new(format!("{}/{uri}", job.run))?;
            let assignment = operations::admit(tx, kind, &key, &job, priority).await?;
            let source = &job.source;
            let transaction = &job.transaction;
            query!(tx,
                "INSERT INTO acquisitions (run_id, source_id, transaction_id, assignment_id)
                 VALUES ({run}::text::uuid, {source}, {transaction}::text::uuid, {assignment}::text::uuid)
                 ON CONFLICT (run_id,source_id) DO UPDATE SET assignment_id=excluded.assignment_id"
            ).insert().await?;
            if previous.is_none() {
                admitted += 1;
            }
        }
        let first = query!(tx,
            "SELECT assignment_id::text FROM acquisitions WHERE run_id={run}::text::uuid ORDER BY source_id LIMIT 1"
        ).scalar::<String>().await?;
        Ok(json!({"run_id":run,"assignment_id":first,"first_assignment_id":first,"new_sources":admitted}))
    }).await
}

pub async fn acquire(attempt: &Attempt, vault: PathBuf) -> Result<Value> {
    let job: Acquisition = serde_json::from_str(attempt.input())?;
    let assignment = attempt.assignment().to_string();
    let run = &job.run;
    let source = &job.source;
    let transaction = &job.transaction;
    let (input, root, uri, path) = query!(
        "SELECT r.input_id::text, f.root, s.item_uri, i.observation->>'relative_path'
         FROM acquisitions c JOIN discovery_runs r ON r.id=c.run_id
         JOIN inputs f ON f.id=r.input_id
         JOIN discovery_items i USING(run_id,source_id)
         JOIN catalogue_sources s ON s.input_id=i.input_id AND s.source_id=i.source_id
         WHERE c.run_id={run}::text::uuid AND c.source_id={source}
           AND c.assignment_id={assignment}::text::uuid AND c.transaction_id={transaction}::text::uuid
           AND r.coverage IS NOT NULL AND f.component='filesystem'"
    ).select_one_as::<(String, String, String, String)>().await?
        .ok_or_else(|| Error::msg("Acquisition does not belong to the saved Demand"))?;
    if format!("{:x}", Sha256::digest(path.as_bytes())) != job.source
        || !filesystem::valid_relative(&path)
    {
        return Err(Error::msg(
            "Saved Filesystem locator does not match the discovered path",
        ));
    }
    operations::renew(attempt, operations::ATTEMPT_LEASE).await?;
    let (archive, prepared, id) = operations::blocking(attempt, move || {
        let root_path = PathBuf::from(&root);
        let vault_path = filesystem::root_path(vault, false)?;
        separate(&root_path, &vault_path)?;
        let archive = Arc::new(Vault::open(&vault_path)?);
        if archive.identity().urn() != job.vault {
            return Err(Error::msg(
                "Configured Vault changed since acquisition admission",
            ));
        }
        let provenance =
            json!({"version":1,"input_id":input,"path":path,"root":root,"outcome":"complete"});
        let prepared = archive.prepare_filesystem(
            &job.transaction,
            uri,
            || {
                let root = filesystem::root_path(root_path, false)?;
                Ok(root.join(path))
            },
            provenance,
        )?;
        Ok((archive, prepared, job.transaction))
    })
    .await?;
    match prepared {
        FilesystemPreparation::Settled(result) => Ok(result),
        FilesystemPreparation::Custody(custody) => {
            accept_custody(attempt, archive.clone(), custody).await?;
            operations::blocking(attempt, move || archive.finalize_filesystem(&id)).await
        }
    }
}

pub async fn acquire_external(
    attempt: &Attempt,
    root: PathBuf,
    store: impl FnOnce() -> Result<PathBuf>,
) -> Result<Outcome<Value>> {
    let job: Acquisition = serde_json::from_str(attempt.input())?;
    let assignment = attempt.assignment().to_string();
    let (discovery, observation, uri) = query!(
        "SELECT d.input::text, i.observation::text, s.item_uri
         FROM acquisitions c JOIN discovery_runs r ON r.id=c.run_id
         JOIN demands d ON d.assignment_id=r.assignment_id
         JOIN discovery_items i USING(run_id,source_id)
         JOIN catalogue_sources s ON s.input_id=i.input_id AND s.source_id=i.source_id
         WHERE c.run_id={job.run}::text::uuid AND c.source_id={job.source}
           AND c.assignment_id={assignment}::text::uuid AND c.transaction_id={job.transaction}::text::uuid
           AND r.coverage IS NOT NULL"
    ).select_one_as::<(String,String,String)>().await?
        .ok_or_else(|| Error::msg("External acquisition does not belong to the saved Demand"))?;
    let discovered: external::Job = serde_json::from_str(&discovery)?;
    let item: Value = crate::json::decode(observation.as_bytes())?;
    let source = item["id"]
        .as_str()
        .ok_or_else(|| Error::msg("Missing discovered Item identity"))?;
    if format!("{:x}", Sha256::digest(source.as_bytes())) != job.source || discovered.run != job.run
    {
        return Err(Error::msg(
            "External acquisition does not match the discovery observation",
        ));
    }
    let binding = json!({
        "input_id": discovered.input, "run_id":job.run, "source_id":source,
        "observation_sha256":format!("{:x}", Sha256::digest(observation.as_bytes())),
        "plugin":discovered.plugin,"revision":discovered.revision,"component":discovered.component,
    });
    let transaction = job.transaction;
    let vault = operations::blocking(attempt, move || {
        let vault = Vault::open(&root)?;
        if vault.identity().urn() != job.vault {
            return Err(Error::msg(
                "Configured Vault changed since acquisition admission",
            ));
        }
        Ok(Arc::new(vault))
    })
    .await?;
    if let Some(result) = recover_external(attempt, &vault, &transaction, &uri, &binding).await? {
        return Ok(Outcome::Succeeded(result));
    }
    operations::renew(attempt, operations::ATTEMPT_LEASE).await?;
    let (reply, artifacts) = invoke_acquire(
        Packages::open(&store()?)?,
        (discovered.plugin, discovered.revision, discovered.component),
        item,
        external::DEADLINE,
        operations::wait_for_revocation(attempt),
    )
    .await?;
    if let Some(failure) = external::invocation_failure(&reply, "acquisition") {
        return Ok(failure);
    }
    operations::renew(attempt, operations::ATTEMPT_LEASE).await?;
    let (archive, id, owner, provenance) = (
        vault.clone(),
        transaction.clone(),
        uri.clone(),
        binding.clone(),
    );
    let outcome = reply["result"]["ok"]["outcome"].clone();
    let custody = operations::blocking(attempt, move || {
        let files = artifacts
            .into_iter()
            .map(|artifact| (artifact.file, artifact.details))
            .collect();
        archive.stage_external_custody(id, owner, provenance, outcome, files)
    })
    .await?;
    accept_custody(attempt, vault.clone(), custody).await?;
    let result = recover_external(attempt, &vault, &transaction, &uri, &binding)
        .await?
        .ok_or_else(|| Error::msg("Accepted external custody could not be found"))?;
    Ok(Outcome::Succeeded(result))
}

async fn accept_custody(
    attempt: &Attempt,
    archive: Arc<Vault>,
    custody: PreparedCustody,
) -> Result<()> {
    operations::checkpoint(attempt, async |_tx| {
        task::spawn_blocking(move || archive.accept_custody(custody)).await?
    })
    .await
}

async fn recover_external(
    attempt: &Attempt,
    vault: &Arc<Vault>,
    id: &str,
    uri: &str,
    binding: &Value,
) -> Result<Option<Value>> {
    let (vault, id, uri, binding) = (
        vault.clone(),
        id.to_owned(),
        uri.to_owned(),
        binding.clone(),
    );
    operations::blocking(attempt, move || {
        vault.recover_external_acquisition(&id, &uri, &binding)
    })
    .await
}

pub async fn acquisition_status(run: &str) -> Result<String> {
    query!(
        "SELECT json_build_object(
           'run_id', r.id,
           'total', count(i.source_id),
           'admitted', count(c.source_id),
           'settled', count(d.result),
           'outstanding', count(c.source_id) - count(d.result),
           'failed', count(d.error),
           'partial', count(*) FILTER (WHERE d.result->>'status'='partial'),
           'status', CASE WHEN r.coverage IS NULL THEN 'discovering'
                          WHEN count(d.error)>0 THEN 'failed'
                          WHEN count(i.source_id)<>count(d.result) THEN 'pending'
                          WHEN bool_or(d.result->>'status'='partial') THEN 'partial'
                          ELSE 'complete' END
         )::text
         FROM discovery_runs r LEFT JOIN discovery_items i ON r.id=i.run_id
         LEFT JOIN acquisitions c ON c.run_id=i.run_id AND c.source_id=i.source_id
         LEFT JOIN demands d ON d.assignment_id=c.assignment_id
         WHERE r.id={run}::text::uuid GROUP BY r.id"
    )
    .scalar()
    .await?
    .ok_or_else(|| Error::msg("Discovery Run not found"))
}

pub async fn acquisitions(run: &str, after: &str) -> Result<Value> {
    let rows = query!(
        "SELECT c.source_id, json_build_object(
           'source_id', c.source_id, 'id', c.transaction_id, 'assignment_id', c.assignment_id,
           'status', CASE WHEN d.error IS NOT NULL THEN 'failed' WHEN d.result IS NULL THEN 'pending'
                          ELSE d.result->>'status' END, 'result', d.result, 'error', d.error
         )::text FROM acquisitions c JOIN demands d ON d.assignment_id=c.assignment_id
         WHERE c.run_id={run}::text::uuid AND c.source_id > {after} ORDER BY c.source_id LIMIT 101"
    ).select_as::<(String, String)>().await?;
    let next = (rows.len() > 100).then(|| rows[99].0.clone());
    let items = rows
        .into_iter()
        .take(100)
        .map(|(_, receipt)| serde_json::from_str::<Value>(&receipt))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(json!({"items":items,"next":next}))
}
