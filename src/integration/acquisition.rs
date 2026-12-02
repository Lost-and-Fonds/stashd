use std::path::PathBuf;

use laravel::db::{self, query};
use laravel::{Error, Result, task};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::operations::{self, Attempt, Priority, WorkKey};
use crate::records_and_archives::Vault;

use super::{filesystem, separate};

pub const ACQUISITION: &str = "acquisition.filesystem-file.v1";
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
        let input = query!(tx,
            "SELECT i.id::text FROM inputs i JOIN discovery_runs r ON r.input_id=i.id
             WHERE r.id={run}::text::uuid AND r.coverage IS NOT NULL AND i.component='filesystem'
             FOR NO KEY UPDATE OF i"
        ).scalar::<String>().await?.ok_or_else(|| Error::msg("Finish Filesystem discovery before admitting acquisition"))?;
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
            let assignment = operations::admit(tx, ACQUISITION, &key, &job, priority).await?;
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
    let assignment = attempt.assignment();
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
    let mut preservation = task::spawn_blocking(move || {
        let root_path = PathBuf::from(&root);
        let vault_path = filesystem::root_path(vault, false)?;
        separate(&root_path, &vault_path)?;
        let archive = Vault::open(&vault_path)?;
        if archive.identity().urn() != job.vault {
            return Err(Error::msg(
                "Configured Vault changed since acquisition admission",
            ));
        }
        let provenance =
            json!({"version":1,"input_id":input,"path":path,"root":root,"outcome":"complete"});
        archive.preserve_filesystem(
            &job.transaction,
            uri,
            || {
                let root = filesystem::root_path(root_path, false)?;
                Ok(root.join(path))
            },
            provenance,
        )
    });
    loop {
        tokio::select! {
            result = &mut preservation => return result?,
            _ = tokio::time::sleep(operations::ATTEMPT_LEASE / 3) => {
                if let Err(error) = operations::renew(attempt, operations::ATTEMPT_LEASE).await {
                    // The immutable Vault transaction has its own authority.
                    // Revocation prevents SQL acceptance; recovery can adopt
                    // any completed physical evidence from this same journal.
                    let _ = preservation.await;
                    return Err(error);
                }
            }
        }
    }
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
           'status', CASE WHEN r.coverage IS NULL THEN 'discovering'
                          WHEN count(d.error)>0 THEN 'failed'
                          WHEN count(i.source_id)=count(d.result) THEN 'complete' ELSE 'pending' END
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
