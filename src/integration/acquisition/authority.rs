use std::fs::File;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use laravel::{Error, Result, task};
use serde_json::Value;

use super::Acquisition;
use crate::operations::telemetry::{self, AcquisitionPhase};
use crate::operations::{self, Attempt};
use crate::records_and_archives::custody::progressive::Intent;
use crate::records_and_archives::custody::{
    Binding, Capture, Client, Component, Failure, FailureKind, Grant, MAXIMUM_CAPTURE_BYTES,
    Preparation, PreparationId, Published, Receipt, Request, Restart, ScopeFacts, ScopeId,
};

const LEASE_MS: u64 = 30_000;

pub(super) struct Authority {
    pub scope: ScopeId,
    pub(super) client: Arc<Client>,
}

impl Authority {
    pub(super) async fn open(root: &Path, job: &Acquisition) -> Result<Self> {
        let root = root.to_owned();
        let vault = job.vault.clone();
        let client = task::spawn_blocking(move || {
            let client = Client::open(&root, Some(&vault))?;
            client.require_deployment()?;
            Ok::<_, Error>(client)
        })
        .await??;
        Ok(Self {
            scope: ScopeId(job.transaction.0),
            client: Arc::new(client),
        })
    }

    pub(super) async fn inspect(&self) -> Result<Option<ScopeFacts>> {
        match self.request(Request::Inspect { scope: self.scope }).await {
            Ok(facts) => Ok(Some(facts)),
            Err(error) if kind(&error) == Some(FailureKind::UnknownScope) => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub(super) async fn start(
        &self,
        attempt: &Attempt,
        binding: Binding,
        epoch: u64,
        progressive: Option<Intent>,
        restart: Option<Restart>,
    ) -> Result<Grant> {
        let attempt = operations::custody_offer(attempt).await?;
        self.request(Request::Activate {
            scope: self.scope,
            binding,
            attempt,
            expected_epoch: epoch,
            lease_ms: LEASE_MS,
            maximum_bytes: MAXIMUM_CAPTURE_BYTES,
            progressive,
            restart,
        })
        .await
    }

    pub(super) async fn prepare(
        &self,
        grant: Grant,
        key: Component,
        source: std::path::PathBuf,
    ) -> Result<PreparationId> {
        let request = Preparation {
            scope: self.scope,
            grant,
            key,
        };
        let client = self.client.clone();
        let work = task::spawn_blocking(move || client.prepare(request, &source));
        self.while_preparing(grant, work, AcquisitionPhase::FilesystemPreparation)
            .await
    }

    pub(super) async fn prepare_bundle(&self, grant: Grant, file: File) -> Result<PreparationId> {
        let request = Preparation {
            scope: self.scope,
            grant,
            key: Component {
                asset: "legacy-result".into(),
                component: "bundle".into(),
            },
        };
        let client = self.client.clone();
        let work = task::spawn_blocking(move || client.prepare_bundle(request, file));
        self.while_preparing(grant, work, AcquisitionPhase::ExternalPreparation)
            .await
    }

    async fn while_preparing(
        &self,
        grant: Grant,
        mut work: tokio::task::JoinHandle<Result<crate::records_and_archives::custody::Prepared>>,
        phase: AcquisitionPhase,
    ) -> Result<PreparationId> {
        loop {
            tokio::select! {
                result = &mut work => {
                    let prepared = result??;
                    telemetry::acquisition_bytes(phase, prepared.evidence.size);
                    return Ok(prepared.id);
                },
                _ = tokio::time::sleep(Duration::from_millis(LEASE_MS / 3)) => {
                    if let Err(error) = self.renew(grant).await {
                        let _ = work.await;
                        return Err(error);
                    }
                }
            }
        }
    }

    pub(super) async fn maintain_grant(&self, grant: Grant) -> Result<()> {
        loop {
            tokio::time::sleep(Duration::from_millis(LEASE_MS / 3)).await;
            self.renew(grant).await?;
        }
    }

    async fn renew(&self, grant: Grant) -> Result<()> {
        self.request(Request::Renew {
            scope: self.scope,
            grant,
            lease_ms: LEASE_MS,
        })
        .await
    }

    pub(super) async fn revoke_on_failure(&self, grant: Grant, error: &Error) {
        if kind(error) != Some(FailureKind::Uncertain) {
            self.revoke(grant).await;
        }
    }

    pub(super) async fn revoke(&self, grant: Grant) {
        let _ = self
            .request::<()>(Request::Revoke {
                scope: self.scope,
                grant,
            })
            .await;
    }

    pub(super) async fn adopt(
        &self,
        grant: Grant,
        prepared: PreparationId,
        capture: Capture,
    ) -> Result<()> {
        let request = self.request::<Receipt>(Request::Adopt {
            scope: self.scope,
            grant,
            prepared,
            capture,
        });
        tokio::pin!(request);
        tokio::select! {
            result = &mut request => { result?; }
            // A renewal can lose to a settled capture; the adoption reply
            // determines the outcome.
            _ = self.maintain_grant(grant) => { request.await?; }
        }
        Ok(())
    }

    pub(super) async fn publish(&self) -> Result<Published> {
        self.request(Request::Publish { scope: self.scope }).await
    }

    pub(super) async fn stop(
        &self,
        binding: Binding,
        restart: Option<Restart>,
    ) -> Result<ScopeFacts> {
        self.request(Request::Stop {
            scope: self.scope,
            binding,
            restart,
        })
        .await
    }

    pub(super) async fn request<T: serde::de::DeserializeOwned + Send + 'static>(
        &self,
        request: Request,
    ) -> Result<T> {
        let client = self.client.clone();
        task::spawn_blocking(move || client.call(request)).await?
    }
}

pub(crate) fn kind(error: &Error) -> Option<FailureKind> {
    error.downcast_ref::<Failure>().map(|failure| failure.kind)
}

pub(super) fn check_binding(facts: Option<&ScopeFacts>, binding: &Binding) -> Result<()> {
    if facts
        .and_then(|facts| facts.binding.as_ref())
        .is_some_and(|prior| prior != binding)
    {
        return Err(Error::msg(
            "Saved acquisition disagrees with the Vault custody scope",
        ));
    }
    Ok(())
}

pub(super) fn published_json(published: Published) -> Result<Value> {
    Ok(serde_json::to_value(published)?)
}
