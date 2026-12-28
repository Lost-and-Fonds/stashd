use std::path::PathBuf;

mod authority;
mod persistence;

use laravel::db;
use laravel::{Error, Result, task};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use stashd_protocol::rpc::Outcome as WireOutcome;

use crate::operations::{self, Attempt, Outcome, Priority, WorkKey};
use crate::plugins::{Packages, ProgressiveSession, invoke_acquire, invoke_progressive};
use crate::records_and_archives::custody::progressive::{Intent, Page, Terminal};
use crate::records_and_archives::custody::{
    Binding, Capture, Component as AssetComponent, Request, Restart, ScopeId, legacy_binding,
    pack_legacy,
};
use crate::records_and_archives::{Vault, publication_boundary};

use super::models::{Component, RunId, SourceId, TransactionId};
use super::{external, filesystem, separate};
use uuid::Uuid;

pub const ACQUISITION: &str = "acquisition.filesystem-file.v1";
pub const EXTERNAL_ACQUISITION: &str = "acquisition.external.v1";
pub(crate) fn custody_backed(job_type: &str) -> bool {
    matches!(job_type, ACQUISITION | EXTERNAL_ACQUISITION)
}
const MAX_OUTSTANDING: i64 = 100;
pub(crate) use authority::kind as custody_failure_kind;

#[derive(Deserialize, Serialize)]
struct Acquisition {
    run: RunId,
    source: SourceId,
    transaction: TransactionId,
    vault: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    restart: Option<Restart>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retry_of: Option<ScopeId>,
}

pub async fn admit_acquisition(
    run: &str,
    root: PathBuf,
    priority: Priority,
    source_id: Option<String>,
) -> Result<Value> {
    let run = RunId(Uuid::parse_str(run)?);
    let selected = source_id.map(SourceId);
    let vault = task::spawn_blocking(move || {
        Ok::<_, Error>(Vault::open(&root)?.identity().urn().to_owned())
    })
    .await??;
    db::transaction(async |tx| {
        let (admission, rows) = persistence::admission(tx, run, &vault, selected.as_ref()).await?;
        let kind = match admission.component { Component::Filesystem => ACQUISITION, Component::External => EXTERNAL_ACQUISITION };
        let mut admitted = 0;
        for row in rows {
            let transaction = row.transaction_id.unwrap_or_else(|| TransactionId(Uuid::new_v4()));
            let job = if let Some(saved) = row.previous_input {
                serde_json::from_str(saved.0.get())?
            } else {
                Acquisition { run, source: row.source_id, transaction, vault: vault.clone(), restart: None, retry_of: None }
            };
            let key = WorkKey::new(format!("{}/{}", job.run, row.item_uri))?;
            let assignment = operations::admit(tx, kind, &key, &job, priority).await?;
            persistence::save(tx, &job, Uuid::parse_str(&assignment)?.into()).await?;
            if row.assignment_id.is_none() {
                admitted += 1;
            }
        }
        let first = persistence::first(tx, run, selected.as_ref()).await?;
        if selected.is_some() && first.is_none() {
            return Err(Error::msg("Source not observed in this Run or no acquisition capacity available"));
        }
        Ok(json!({"run_id":run,"assignment_id":first,"first_assignment_id":first,"new_sources":admitted}))
    }).await
}

pub async fn acquire(attempt: &Attempt, vault: PathBuf) -> Result<Value> {
    let job: Acquisition = serde_json::from_str(attempt.input())?;
    let vault = filesystem::root_path(vault, false)?;
    let source = persistence::filesystem(&job, attempt.assignment()).await?;
    let binding = filesystem_binding(&job, &source)?;
    if let Some(historical) = historical_filesystem(vault.clone(), &job, &source).await? {
        return Ok(historical);
    }
    let authority = authority::Authority::open(&vault, &job).await?;
    let facts = authority.inspect().await?;
    authority::check_binding(facts.as_ref(), &binding)?;
    if facts.as_ref().is_some_and(|facts| facts.captured) {
        return authority::published_json(authority.publish().await?);
    }
    let grant = authority
        .start(
            attempt,
            binding,
            facts.map_or(0, |facts| facts.epoch),
            None,
            None,
        )
        .await?;
    let result = async {
        let root_path = filesystem::root_path(PathBuf::from(&source.root), false)?;
        separate(&root_path, &vault)?;
        let prepared = authority
            .prepare(
                grant,
                AssetComponent {
                    asset: "original".into(),
                    component: "data.bin".into(),
                },
                root_path.join(&source.relative_path),
            )
            .await?;
        authority
            .adopt(
                grant,
                prepared,
                Capture::Filesystem {
                    input_id: source.input_id.0,
                    root: source.root,
                    path: source.relative_path,
                },
            )
            .await?;
        publication_boundary("acquisition-custody-accepted");
        authority::published_json(authority.publish().await?)
    }
    .await;
    if let Err(error) = &result {
        authority.revoke_on_failure(grant, error).await;
    }
    result
}

fn filesystem_binding(job: &Acquisition, source: &persistence::Filesystem) -> Result<Binding> {
    let path = &source.relative_path;
    if format!("{:x}", Sha256::digest(path.as_bytes())) != job.source.0
        || !filesystem::valid_relative(path)
    {
        return Err(Error::msg(
            "Saved Filesystem locator does not match the discovered path",
        ));
    }
    Ok(Binding {
        item: source.item_uri.clone(),
        producer: format!("filesystem/{}", source.input_id),
        source: job.source.0.clone(),
    })
}

async fn historical_filesystem(
    root: PathBuf,
    job: &Acquisition,
    source: &persistence::Filesystem,
) -> Result<Option<Value>> {
    let transaction = job.transaction.to_string();
    let uri = source.item_uri.clone();
    let expected = job.vault.clone();
    let provenance = json!({"version":1,"input_id":source.input_id,"path":source.relative_path,
        "root":source.root,"outcome":"complete"});
    task::spawn_blocking(move || {
        let archive = Vault::open(&root)?;
        if archive.identity().urn() != expected {
            return Err(Error::msg(
                "Configured Vault changed since acquisition admission",
            ));
        }
        archive.historical_filesystem(&transaction, &uri, &provenance)
    })
    .await?
}

pub(crate) async fn reconcile_acquisition(
    assignment: operations::AssignmentId,
    root: PathBuf,
    cancel: bool,
) -> Result<bool> {
    let (job, binding, historical) = if let Some(job) =
        persistence::for_assignment(assignment, ACQUISITION).await?
    {
        let source = persistence::filesystem(&job, assignment).await?;
        let binding = filesystem_binding(&job, &source)?;
        let historical = historical_filesystem(root.clone(), &job, &source).await?;
        (job, binding, historical)
    } else if let Some(job) = persistence::for_assignment(assignment, EXTERNAL_ACQUISITION).await? {
        let source = external_source(&job, assignment).await?;
        let (binding, historical) = match source.progressive_binding()? {
            Some(binding) => (binding, None),
            None => (
                legacy_binding(source.uri.clone(), &source.provenance)?,
                historical_external(root.clone(), &job, &source).await?,
            ),
        };
        (job, binding, historical)
    } else {
        return Ok(false);
    };
    if let Some(historical) = historical {
        operations::reconcile_publication(assignment, &historical).await?;
        return Ok(true);
    }
    if cancel {
        operations::request_custody_stop(assignment).await?;
    }
    let authority = authority::Authority::open(&root, &job).await?;
    let facts = if operations::custody_stop_requested(assignment).await? {
        Some(authority.stop(binding.clone(), job.restart).await?)
    } else {
        authority.inspect().await?
    };
    authority::check_binding(facts.as_ref(), &binding)?;
    if let Some(facts) = facts {
        if facts.captured || facts.progressive_terminal.is_some() {
            operations::reconcile_publication(assignment, &authority.publish().await?).await?;
        } else if facts.stopped {
            operations::record_custody_stop(assignment).await?;
        }
    }
    Ok(true)
}

pub async fn acquire_external(
    attempt: &Attempt,
    root: PathBuf,
    store: impl FnOnce() -> Result<PathBuf>,
) -> Result<Outcome<Value>> {
    let job: Acquisition = serde_json::from_str(attempt.input())?;
    let source = external_source(&job, attempt.assignment()).await?;
    if let Some(binding) = source.progressive_binding()? {
        return acquire_progressive(attempt, &job, root, store, source, binding).await;
    }
    if let Some(result) = historical_external(root.clone(), &job, &source).await? {
        return Ok(Outcome::Succeeded(result));
    }
    let binding = legacy_binding(source.uri, &source.provenance)?;
    let authority = authority::Authority::open(&root, &job).await?;
    let facts = authority.inspect().await?;
    authority::check_binding(facts.as_ref(), &binding)?;
    if facts.as_ref().is_some_and(|facts| facts.captured) {
        return Ok(Outcome::Succeeded(authority::published_json(
            authority.publish().await?,
        )?));
    }
    let grant = authority
        .start(
            attempt,
            binding,
            facts.map_or(0, |facts| facts.epoch),
            None,
            None,
        )
        .await?;
    let result = async {
        let discovered = source.discovered;
        use crate::operations::telemetry::{self, Activity, Disposition};

        let invocation = invoke_acquire(
            Packages::open(&store()?)?,
            (discovered.plugin, discovered.revision, discovered.component),
            source.item,
            external::DEADLINE,
            authority.maintain_grant(grant),
        );
        let reply = telemetry::measure(
            Activity::ExternalAcquire,
            invocation,
            |result| match result {
                Ok(WireOutcome::Ok(_)) => Disposition::Accepted,
                Err(error)
                    if error
                        .downcast_ref::<crate::plugins::ProviderWait>()
                        .is_some() =>
                {
                    Disposition::ProviderWait
                }
                Err(error)
                    if error
                        .downcast_ref::<crate::plugins::CapacityBusy>()
                        .is_some() =>
                {
                    Disposition::Busy
                }
                _ => Disposition::Failed,
            },
        )
        .await?;
        let (outcome, artifacts) = match reply {
            WireOutcome::Ok(result) => result,
            WireOutcome::Error(error) => {
                authority.revoke(grant).await;
                return Ok(external::invocation_failure(error, "acquisition"));
            }
        };
        let partial = outcome.as_str() != Some("complete");
        let scope = authority.scope;
        let bundle = task::spawn_blocking(move || {
            let files = artifacts
                .into_iter()
                .map(|artifact| (artifact.file, artifact.details))
                .collect();
            pack_legacy(scope, source.provenance, outcome, files)
        })
        .await??;
        let prepared = authority.prepare_bundle(grant, bundle).await?;
        authority
            .adopt(grant, prepared, Capture::LegacyV019 { partial })
            .await?;
        publication_boundary("acquisition-custody-accepted");
        Ok(Outcome::Succeeded(authority::published_json(
            authority.publish().await?,
        )?))
    }
    .await;
    if let Err(error) = &result {
        authority.revoke_on_failure(grant, error).await;
    }
    result
}

struct ExternalSource {
    uri: String,
    discovered: external::Job,
    item: Value,
    provenance: Value,
}

impl ExternalSource {
    fn progressive_binding(&self) -> Result<Option<Binding>> {
        let discovered = &self.discovered;
        let Some(namespace) = &discovered.producer_namespace else {
            return Ok(None);
        };
        let producer = serde_json::to_vec(&(&discovered.plugin, &discovered.component, namespace))?;
        let selection = serde_json::to_vec(&(
            discovered.input,
            &discovered.resolved,
            &self.provenance["source_id"],
            &self.provenance["observation_sha256"],
        ))?;
        Ok(Some(Binding {
            item: self.uri.clone(),
            producer: format!("external/v0.20/{:x}", Sha256::digest(producer)),
            source: format!("{:x}", Sha256::digest(selection)),
        }))
    }
}

async fn acquire_progressive(
    attempt: &Attempt,
    job: &Acquisition,
    root: PathBuf,
    store: impl FnOnce() -> Result<PathBuf>,
    source: ExternalSource,
    binding: Binding,
) -> Result<Outcome<Value>> {
    use crate::operations::telemetry::{self, Activity, Disposition};

    let authority = authority::Authority::open(&root, job).await?;
    let facts = authority.inspect().await?;
    authority::check_binding(facts.as_ref(), &binding)?;
    if facts
        .as_ref()
        .is_some_and(|facts| facts.progressive_terminal.is_some())
    {
        return Ok(Outcome::Succeeded(authority::published_json(
            authority.publish().await?,
        )?));
    }
    let epoch = facts.as_ref().map_or(0, |facts| facts.epoch);
    let discovery_closed = facts.as_ref().is_some_and(|facts| facts.discovery_closed);
    let position = facts
        .and_then(|facts| facts.progressive_position)
        .unwrap_or_default();
    let intent = if position.capture_basis.is_some() {
        Intent::Resume
    } else if job.retry_of.is_some() {
        Intent::RetryMissing
    } else {
        Intent::New
    };
    let packages = Packages::open(&store()?)?;
    let discovered = source.discovered;
    let grant = authority
        .start(attempt, binding.clone(), epoch, Some(intent), job.restart)
        .await?;
    publication_boundary("acquisition-progressive-grant-active");
    let result = async {
        let mut discovery = super::DiscoveryImport {
            run: job.run,
            source: job.source.clone(),
            imported: 0,
            closed: job.retry_of.is_some() || discovery_closed,
            basis: position.capture_basis,
        };
        if let Some(parent) = job.retry_of {
            authority
                .request::<()>(Request::SeedRetry {
                    scope: authority.scope,
                    grant,
                    parent,
                })
                .await?;
        }
        discovery
            .sync(&authority.client, authority.scope, grant)
            .await?;
        let launch: Page = authority
            .request(Request::AcquisitionState {
                scope: authority.scope,
                grant,
                stamp: None,
                offset: 0,
            })
            .await?;
        let request = ProgressiveSession::launch(intent, launch.position);
        let session = ProgressiveSession::open(
            authority.client.clone(),
            authority.scope,
            grant,
            binding,
            discovery,
        )
        .await?;
        let invocation = invoke_progressive(
            packages,
            (discovered.plugin, discovered.revision, discovered.component),
            source.item,
            request,
            session,
            authority.maintain_grant(grant),
        );
        let reply = telemetry::measure(
            Activity::ExternalAcquire,
            invocation,
            |result| match result {
                Ok(WireOutcome::Ok(_)) => Disposition::Accepted,
                Err(error)
                    if error
                        .downcast_ref::<crate::plugins::ProviderWait>()
                        .is_some() =>
                {
                    Disposition::ProviderWait
                }
                Err(error)
                    if error
                        .downcast_ref::<crate::plugins::CapacityBusy>()
                        .is_some() =>
                {
                    Disposition::Busy
                }
                _ => Disposition::Failed,
            },
        )
        .await;
        let reply = match reply {
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|cause| cause.kind() == std::io::ErrorKind::UnexpectedEof) =>
            {
                authority.revoke(grant).await;
                return Ok(Outcome::Retryable(
                    "External acquisition process closed its RPC channel".into(),
                ));
            }
            result => result?,
        };
        let terminal = match reply {
            WireOutcome::Ok(result) => Terminal::from(result),
            WireOutcome::Error(error) => {
                authority.revoke(grant).await;
                return Ok(external::invocation_failure(error, "acquisition"));
            }
        };
        authority
            .request::<Terminal>(Request::SettleAcquisition {
                scope: authority.scope,
                grant,
                terminal,
            })
            .await?;
        publication_boundary("acquisition-progressive-settled");
        Ok(Outcome::Succeeded(authority::published_json(
            authority.publish().await?,
        )?))
    }
    .await;
    if let Err(error) = &result {
        authority.revoke_on_failure(grant, error).await;
    }
    result
}

pub(crate) async fn resume_stopped(
    prior: operations::AssignmentId,
    root: PathBuf,
) -> Result<Value> {
    if let Some(assignment) = persistence::successor(prior).await? {
        return Ok(json!({"assignment_id":assignment}));
    }
    let mut job = persistence::for_assignment(prior, EXTERNAL_ACQUISITION)
        .await?
        .ok_or_else(|| Error::msg("Unknown external acquisition Assignment"))?;
    let source = external_source(&job, prior).await?;
    let binding = source
        .progressive_binding()?
        .ok_or_else(|| Error::msg("Explicit Resume requires Plugin API v0.20"))?;
    let authority = authority::Authority::open(&root, &job).await?;
    let facts = authority.inspect().await?;
    authority::check_binding(facts.as_ref(), &binding)?;
    let facts = facts
        .filter(|facts| {
            facts.progressive_terminal.is_none()
                && facts
                    .progressive_position
                    .as_ref()
                    .is_some_and(|position| position.capture_basis.is_some())
        })
        .ok_or_else(|| Error::msg("Scope is settled or lacks a saved capture basis"))?;
    let stopped_at = facts
        .stop_sequence
        .ok_or_else(|| Error::msg("Custody scope was not stopped"))?;
    job.restart = Some(Restart {
        id: Uuid::new_v4(),
        prior: facts.restart_id,
        stopped_at,
    });
    let assignment = persistence::follow_up(prior, &job, &source.uri, true).await?;
    Ok(json!({"assignment_id":assignment}))
}

pub(crate) async fn retry_missing(prior: operations::AssignmentId, root: PathBuf) -> Result<Value> {
    if let Some(assignment) = persistence::successor(prior).await? {
        return Ok(json!({"assignment_id":assignment}));
    }
    let mut job = persistence::for_assignment(prior, EXTERNAL_ACQUISITION)
        .await?
        .ok_or_else(|| Error::msg("Unknown external acquisition Assignment"))?;
    let source = external_source(&job, prior).await?;
    let binding = source
        .progressive_binding()?
        .ok_or_else(|| Error::msg("Retry Missing requires Plugin API v0.20"))?;
    let authority = authority::Authority::open(&root, &job).await?;
    let facts = authority.inspect().await?;
    authority::check_binding(facts.as_ref(), &binding)?;
    authority
        .request::<()>(Request::CheckRetry {
            scope: authority.scope,
        })
        .await?;
    job.retry_of = Some(authority.scope);
    job.restart = None;
    job.transaction = TransactionId(Uuid::new_v4());
    let assignment = persistence::follow_up(prior, &job, &source.uri, false).await?;
    Ok(json!({"assignment_id":assignment}))
}

async fn external_source(
    job: &Acquisition,
    assignment: operations::AssignmentId,
) -> Result<ExternalSource> {
    let persistence::External {
        discovery,
        observation,
        item_uri: uri,
    } = persistence::external(job, assignment).await?;
    let discovered: external::Job = serde_json::from_str(discovery.0.get())?;
    let observation = observation.0.get();
    let item: Value = crate::json::decode(observation.as_bytes())?;
    let source = item["id"]
        .as_str()
        .ok_or_else(|| Error::msg("Missing discovered Item identity"))?;
    if format!("{:x}", Sha256::digest(source.as_bytes())) != job.source.0
        || discovered.run != job.run
    {
        return Err(Error::msg(
            "External acquisition does not match the discovery observation",
        ));
    }
    let provenance = json!({
        "input_id": discovered.input, "run_id":job.run, "source_id":source,
        "observation_sha256":format!("{:x}", Sha256::digest(observation.as_bytes())),
        "plugin":discovered.plugin,"revision":discovered.revision,"component":discovered.component,
    });
    Ok(ExternalSource {
        uri,
        discovered,
        item,
        provenance,
    })
}

async fn historical_external(
    root: PathBuf,
    job: &Acquisition,
    source: &ExternalSource,
) -> Result<Option<Value>> {
    let transaction = job.transaction.to_string();
    let expected = job.vault.clone();
    let uri = source.uri.clone();
    let provenance = source.provenance.clone();
    task::spawn_blocking(move || {
        let vault = Vault::open(&root)?;
        if vault.identity().urn() != expected {
            return Err(Error::msg(
                "Configured Vault changed since acquisition admission",
            ));
        }
        vault.historical_external(&transaction, &uri, &provenance)
    })
    .await?
}

pub async fn acquisition_status(run: &str) -> Result<String> {
    persistence::status(RunId(Uuid::parse_str(run)?)).await
}

pub async fn acquisitions(run: &str, after: &str) -> Result<Value> {
    persistence::acquisitions(RunId(Uuid::parse_str(run)?), after).await
}
