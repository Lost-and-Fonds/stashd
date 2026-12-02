use std::path::PathBuf;
use std::sync::Arc;

mod persistence;

use laravel::db;
use laravel::{Error, Result, task};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::operations::{self, Attempt, Outcome, Priority, WorkKey};
use crate::plugins::{Packages, invoke_acquire};
use crate::records_and_archives::{FilesystemPreparation, PreparedCustody, Vault};

use super::{external, filesystem, separate};
use persistence::{Component, RunId, SourceId, TransactionId};
use uuid::Uuid;

pub const ACQUISITION: &str = "acquisition.filesystem-file.v1";
pub const EXTERNAL_ACQUISITION: &str = "acquisition.external.v1";
const MAX_OUTSTANDING: i64 = 100;

#[derive(Deserialize, Serialize)]
struct Acquisition {
    run: RunId,
    source: SourceId,
    transaction: TransactionId,
    vault: String,
}

pub async fn admit_acquisition(run: &str, root: PathBuf, priority: Priority) -> Result<Value> {
    let run = RunId(Uuid::parse_str(run)?);
    let vault = task::spawn_blocking(move || {
        Ok::<_, Error>(Vault::open(&root)?.identity().urn().to_owned())
    })
    .await??;
    db::transaction(async |tx| {
        let (admission, rows) = persistence::admission(tx, run, &vault).await?;
        let kind = match admission.component { Component::Filesystem => ACQUISITION, Component::External => EXTERNAL_ACQUISITION };
        let mut admitted = 0;
        for row in rows {
            let transaction = row.transaction_id.unwrap_or_else(|| TransactionId(Uuid::new_v4()));
            let job = Acquisition { run, source: row.source_id, transaction, vault: vault.clone() };
            let key = WorkKey::new(format!("{}/{}", job.run, row.item_uri))?;
            let assignment = operations::admit(tx, kind, &key, &job, priority).await?;
            persistence::save(tx, &job, Uuid::parse_str(&assignment)?.into()).await?;
            if row.assignment_id.is_none() {
                admitted += 1;
            }
        }
        let first = persistence::first(tx, run).await?;
        Ok(json!({"run_id":run,"assignment_id":first,"first_assignment_id":first,"new_sources":admitted}))
    }).await
}

pub async fn acquire(attempt: &Attempt, vault: PathBuf) -> Result<Value> {
    let job: Acquisition = serde_json::from_str(attempt.input())?;
    let persistence::Filesystem {
        input_id,
        root,
        item_uri: uri,
        relative_path: path,
    } = persistence::filesystem(&job, attempt.assignment()).await?;
    if format!("{:x}", Sha256::digest(path.as_bytes())) != job.source.0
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
            json!({"version":1,"input_id":input_id,"path":path,"root":root,"outcome":"complete"});
        let transaction = job.transaction.to_string();
        let prepared = archive.prepare_filesystem(
            &transaction,
            uri,
            || {
                let root = filesystem::root_path(root_path, false)?;
                Ok(root.join(path))
            },
            provenance,
        )?;
        Ok((archive, prepared, transaction))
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
    let persistence::External {
        discovery,
        observation,
        item_uri: uri,
    } = persistence::external(&job, attempt.assignment()).await?;
    let discovered: external::Job = serde_json::from_str(discovery.0.get())?;
    let observation = observation.0.get();
    let item: Value = crate::json::decode(observation.as_bytes())?;
    let source = item["id"]
        .as_str()
        .ok_or_else(|| Error::msg("Missing discovered Item identity"))?;
    if format!("{:x}", Sha256::digest(source.as_bytes())) != job.source.0
        || Uuid::parse_str(&discovered.run)? != job.run.0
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
    let transaction = job.transaction.to_string();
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
    persistence::status(RunId(Uuid::parse_str(run)?)).await
}

pub async fn acquisitions(run: &str, after: &str) -> Result<Value> {
    persistence::acquisitions(RunId(Uuid::parse_str(run)?), after).await
}
