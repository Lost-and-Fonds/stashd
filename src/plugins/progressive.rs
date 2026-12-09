use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;

use laravel::{Error, Result, task};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::value::RawValue;
use stashd_protocol::Method;
use stashd_protocol::input_world::{input_host as wire, input_plugin, io_host::PluginMetadata};
use stashd_protocol::rpc::{DecimalU64, Outcome, Payload};
use uuid::Uuid;

use super::staging::{self, Disk, Staging, WriterBinding};
use crate::records_and_archives::custody::progressive::{
    AssetExpectation, AssetSeal, Change, Compatibility, ComponentExpectation, Coverage, Deficiency,
    Descriptor, Diagnostic, Disposition, Entry, ExpectedSize, Facet, Intent, MAX_CHANGES, Page,
    Position, Stamp, Terminal, Update,
};
use crate::records_and_archives::custody::{
    Binding, Client, Component, Continuation, Failure, FailureKind, Grant, Preparation,
    PreparationId, Receipt, Request, ScopeId, StagingAllocation, progressive_asset_id,
};

// One entry is enough for a conforming paged reader. Short replies protect
// peers with small receive frames and let the authority bound its replies.
const MAX_ENTRIES: u32 = 1;
const MAX_RESERVATIONS: usize = 64;
const INITIAL_BYTES: u64 = 64 * 1024;

pub(crate) struct Session {
    client: Arc<Client>,
    scope: ScopeId,
    grant: Grant,
    binding: Binding,
    pub(super) staging: Staging,
    reservations: HashMap<String, Reservation>,
    cursor: Option<(String, Stamp, usize)>,
    pub(crate) discovery: crate::integration::DiscoveryImport,
}

struct Reservation {
    key: Component,
    exact: Option<u64>,
    remaining: Arc<Mutex<Option<u64>>>,
    allocation: Arc<StagingAllocation>,
    authorised: u64,
    opened: bool,
    prepared: Option<PreparationId>,
}

impl Session {
    pub(crate) async fn open(
        client: Arc<Client>,
        scope: ScopeId,
        grant: Grant,
        binding: Binding,
        discovery: crate::integration::DiscoveryImport,
    ) -> Result<Self> {
        let storage = client.clone();
        let allocation = task::spawn_blocking(move || {
            storage.staging(scope, grant, staging::MAX_BYTES.min(grant.maximum_bytes))
        })
        .await??;
        let staging = Staging::progressive(
            allocation,
            Disk {
                client: client.clone(),
                scope,
                grant,
            },
        );
        Ok(Self {
            client,
            scope,
            grant,
            binding,
            staging,
            reservations: HashMap::new(),
            cursor: None,
            discovery,
        })
    }

    pub(crate) fn launch(intent: Intent, position: Position) -> input_plugin::AcquisitionRequest {
        input_plugin::AcquisitionRequest {
            intent: match intent {
                Intent::New => input_plugin::AcquisitionIntent::New,
                Intent::Resume => input_plugin::AcquisitionIntent::Resume,
                Intent::RetryMissing => input_plugin::AcquisitionIntent::RetryMissing,
            },
            position: position.into(),
            maximum_changes_per_update: u32::try_from(MAX_CHANGES)
                .expect("WIT acquisition change limit"),
            maximum_entries_per_page: MAX_ENTRIES,
        }
    }

    async fn request<T: DeserializeOwned + Send + 'static>(&self, request: Request) -> Result<T> {
        let client = self.client.clone();
        task::spawn_blocking(move || client.call(request)).await?
    }

    pub(super) async fn require_live(&self) -> Result<()> {
        self.request(Request::CheckGrant {
            scope: self.scope,
            grant: self.grant,
            mutation: false,
        })
        .await
    }

    pub(super) async fn cancel_requested(&self) -> Result<bool> {
        match self.require_live().await {
            Ok(()) => Ok(false),
            Err(error)
                if error
                    .downcast_ref::<Failure>()
                    .is_some_and(|failure| failure.kind == FailureKind::Cancelled) =>
            {
                Ok(true)
            }
            Err(error) => Err(error),
        }
    }

    pub(super) async fn helper_storage(&self, bytes: u64) -> Result<StagingAllocation> {
        let client = self.client.clone();
        let (scope, grant) = (self.scope, self.grant);
        task::spawn_blocking(move || client.staging(scope, grant, bytes)).await?
    }

    pub(super) fn handles(method: Method) -> bool {
        matches!(
            method,
            Method::InputHostAcquisitionState
                | Method::InputHostConfirmResume
                | Method::InputHostUpdateExpectations
                | Method::InputHostReserve
                | Method::InputHostAcquisitionReservationExtend
                | Method::InputHostAcquisitionReservationOpenWriter
                | Method::InputHostAcquisitionReservationCheckpoint
        )
    }

    pub(super) async fn call(
        &mut self,
        method: Method,
        params: Payload<'_>,
        response_bytes: usize,
    ) -> Result<Box<RawValue>> {
        use Method::*;
        let reply = match method {
            InputHostAcquisitionState => encode_reply(self.state(params).await)?,
            InputHostConfirmResume => encode_reply(self.confirm_resume(params.decode()?).await)?,
            InputHostUpdateExpectations => {
                encode_reply(self.update_expectations(params.decode()?).await)?
            }
            InputHostReserve => {
                let params: wire::ReserveParams = params.decode()?;
                encode_reply(self.reserve(params.key.into()).await)?
            }
            InputHostAcquisitionReservationExtend => encode_reply(
                async {
                    self.require_mutation().await?;
                    self.extend(params.decode()?).await
                }
                .await,
            )?,
            InputHostAcquisitionReservationOpenWriter => encode_reply(
                async {
                    self.require_mutation().await?;
                    self.open_writer(params.decode()?).await
                }
                .await,
            )?,
            InputHostAcquisitionReservationCheckpoint => encode_reply(
                async {
                    self.require_mutation().await?;
                    self.checkpoint(params.decode()?).await
                }
                .await,
            )?,
            _ => return Err(Error::msg("Unknown progressive acquisition callback")),
        };
        if reply.get().len() <= response_bytes {
            return Ok(reply);
        }
        if method == InputHostAcquisitionState {
            return encode_reply::<wire::AcquisitionPage>(Ok(Outcome::Error(
                wire::AcquisitionError::LimitExceeded,
            )));
        }
        // A durable mutation may already have won. Closing the channel
        // preserves uncertainty for the peer to reconcile.
        Err(Error::msg(
            "Acquisition response exceeds the negotiated frame",
        ))
    }

    async fn require_mutation(&self) -> Result<()> {
        self.request(Request::CheckGrant {
            scope: self.scope,
            grant: self.grant,
            mutation: true,
        })
        .await
    }

    pub(super) async fn drop_reservation(&mut self, id: &str) -> Result<Box<RawValue>> {
        let reservation = self
            .reservations
            .remove(id)
            .ok_or_else(invalid_reservation)?;
        let remaining = reservation
            .remaining
            .lock()
            .await
            .take()
            .expect("live reservation");
        let used = reservation.authorised - remaining;
        match task::spawn_blocking(move || reservation.allocation.resize(used)).await? {
            Ok(()) => Ok(serde_json::value::to_raw_value(&())?),
            Err(error) => encode_reply::<()>(Err(error)),
        }
    }

    async fn confirm_resume(
        &self,
        params: wire::ConfirmResumeParams,
    ) -> Result<wire::ConfirmResumeReply> {
        use wire::SourceCompatibility as Source;
        let compatibility = match params.compatibility {
            Source::Compatible(diagnostic) => Compatibility::Compatible(diagnostic.into()),
            Source::Changed(diagnostic) => Compatibility::Changed(diagnostic.into()),
            Source::Unverifiable(diagnostic) => Compatibility::Unverifiable(diagnostic.into()),
        };
        crate::records_and_archives::publication_boundary("acquisition-before-confirmation");
        self.request::<()>(Request::ConfirmResume {
            scope: self.scope,
            grant: self.grant,
            capture_basis: params.capture_basis,
            compatibility,
        })
        .await?;
        crate::records_and_archives::publication_boundary("acquisition-before-confirmation-reply");
        Ok(Outcome::Ok(()))
    }

    async fn update_expectations(
        &mut self,
        params: wire::UpdateExpectationsParams,
    ) -> Result<wire::UpdateExpectationsReply> {
        self.discovery
            .sync(&self.client, self.scope, self.grant)
            .await?;
        let position = self
            .request::<Position>(Request::UpdateExpectations {
                scope: self.scope,
                grant: self.grant,
                update: params.update.into(),
            })
            .await?;
        self.discovery.basis.clone_from(&position.capture_basis);
        Ok(Outcome::Ok(position.into()))
    }

    async fn state(&mut self, payload: Payload<'_>) -> Result<wire::AcquisitionStateReply> {
        self.require_live().await?;
        let params: wire::AcquisitionStateParams = payload.decode()?;
        if params.maximum == 0 || params.maximum > MAX_ENTRIES {
            return Ok(Outcome::Error(wire::AcquisitionError::LimitExceeded));
        }
        let (stamp, offset) = if let Some(cursor) = params.cursor {
            let Some((_, stamp, offset)) = self
                .cursor
                .as_ref()
                .filter(|(token, _, _)| *token == cursor)
            else {
                return Ok(Outcome::Error(wire::AcquisitionError::Conflict));
            };
            (Some(*stamp), *offset)
        } else {
            self.discovery
                .sync(&self.client, self.scope, self.grant)
                .await?;
            (None, 0)
        };
        let page: Page = self
            .request(Request::AcquisitionState {
                scope: self.scope,
                grant: self.grant,
                stamp,
                offset,
            })
            .await?;
        let mut entries = Vec::new();
        let mut next = None;
        if let Some(entry) = page.entry {
            entries.push(self.entry(entry)?);
            let after: Page = self
                .request(Request::AcquisitionState {
                    scope: self.scope,
                    grant: self.grant,
                    stamp: Some(page.stamp),
                    offset: offset + 1,
                })
                .await?;
            if after.entry.is_some() {
                let token = Uuid::new_v4().simple().to_string();
                self.cursor = Some((token.clone(), page.stamp, offset + 1));
                next = Some(token);
            }
        }
        if next.is_none() {
            self.cursor = None;
        }
        Ok(Outcome::Ok(wire::AcquisitionPage {
            position: page.position.into(),
            entries,
            next,
        }))
    }

    fn entry(&self, entry: Entry) -> Result<wire::AcquisitionEntry> {
        Ok(match entry {
            Entry::Asset { state } => wire::AcquisitionEntry::Asset(wire::AssetState {
                expectation: wire::AssetExpectation {
                    asset_key: state.expectation.asset,
                    size: match state.expectation.size {
                        ExpectedSize::Exact(bytes) => wire::ExpectedSize::Exact(DecimalU64(bytes)),
                        ExpectedSize::Estimated(bytes) => {
                            wire::ExpectedSize::Estimated(DecimalU64(bytes))
                        }
                        ExpectedSize::Unknown(diagnostic) => {
                            wire::ExpectedSize::Unknown(diagnostic.into())
                        }
                    },
                },
                coverage: state.coverage.map(Into::into),
            }),
            Entry::Component {
                expectation,
                receipt,
            } => wire::AcquisitionEntry::Component(wire::ComponentState {
                expectation: wire::ComponentExpectation {
                    key: expectation.key.into(),
                    exact_bytes: expectation.exact_bytes.map(DecimalU64),
                },
                receipt: receipt
                    .map(|receipt| self.wire_receipt(receipt))
                    .transpose()?,
            }),
        })
    }

    fn wire_receipt(&self, receipt: Receipt) -> Result<wire::CustodyReceipt> {
        Ok(wire::CustodyReceipt {
            id: receipt.id.to_string(),
            asset_id: progressive_asset_id(&self.binding, &receipt.key.asset)?.to_string(),
            key: receipt.key.into(),
            size_bytes: DecimalU64(receipt.evidence.size),
            sha512: receipt.evidence.digest,
        })
    }

    async fn reserve(&mut self, key: Component) -> Result<wire::ReserveReply> {
        crate::records_and_archives::publication_boundary("acquisition-before-reserve");
        let Entry::Component {
            expectation,
            receipt,
        } = self
            .request(Request::CheckComponent {
                scope: self.scope,
                grant: self.grant,
                key: key.clone(),
            })
            .await?
        else {
            return Err(Error::msg("Custody returned the wrong expectation"));
        };
        if let Some(receipt) = receipt {
            return Ok(Outcome::Ok(wire::ReservationResult::AlreadyAccepted(
                self.wire_receipt(receipt)?,
            )));
        }
        if self
            .reservations
            .values()
            .any(|reservation| reservation.key == key)
        {
            return Ok(Outcome::Error(wire::AcquisitionError::Busy));
        }
        if self.reservations.len() >= MAX_RESERVATIONS {
            return Ok(Outcome::Error(wire::AcquisitionError::LimitExceeded));
        }
        let desired = expectation.exact_bytes.unwrap_or(INITIAL_BYTES);
        if desired > self.grant.maximum_bytes {
            return Ok(Outcome::Error(wire::AcquisitionError::Capacity));
        }
        let authorised = desired;
        let client = self.client.clone();
        let (scope, grant) = (self.scope, self.grant);
        let allocation =
            task::spawn_blocking(move || client.staging(scope, grant, authorised)).await??;
        let id = Uuid::new_v4().simple().to_string();
        self.reservations.insert(
            id.clone(),
            Reservation {
                key,
                exact: expectation.exact_bytes,
                remaining: Arc::new(Mutex::new(Some(authorised))),
                allocation: Arc::new(allocation),
                authorised,
                opened: false,
                prepared: None,
            },
        );
        Ok(Outcome::Ok(wire::ReservationResult::Reserved(
            wire::ReservedComponent {
                reservation: wire::AcquisitionReservation::new(id)
                    .expect("generated reservation ID"),
                authorised_bytes: DecimalU64(authorised),
            },
        )))
    }

    async fn extend(
        &mut self,
        params: wire::AcquisitionReservationExtendParams,
    ) -> Result<wire::AcquisitionReservationExtendReply> {
        let reservation = self
            .reservations
            .get_mut(params.receiver.0.id())
            .ok_or_else(invalid_reservation)?;
        let additional = params.additional_bytes.0;
        if additional == 0 {
            return Err(Error::msg("Reservation extension must be positive"));
        }
        if reservation.prepared.is_some() {
            return Ok(Outcome::Error(wire::AcquisitionError::Closed));
        }
        let Some(total) = reservation
            .authorised
            .checked_add(additional)
            .filter(|total| *total <= self.grant.maximum_bytes)
        else {
            return Ok(Outcome::Error(wire::AcquisitionError::Capacity));
        };
        let allocation = reservation.allocation.clone();
        task::spawn_blocking(move || allocation.resize(total)).await??;
        reservation.authorised = total;
        let mut remaining = reservation.remaining.lock().await;
        *remaining.as_mut().expect("live reservation") += additional;
        Ok(Outcome::Ok(DecimalU64(total)))
    }

    async fn open_writer(
        &mut self,
        params: wire::AcquisitionReservationOpenWriterParams,
    ) -> Result<wire::AcquisitionReservationOpenWriterReply> {
        let handle = params.receiver.0;
        let reservation = self
            .reservations
            .get_mut(handle.id())
            .ok_or_else(invalid_reservation)?;
        if reservation.opened {
            return Ok(Outcome::Error(wire::AcquisitionError::Busy));
        }
        let binding = WriterBinding {
            reservation: handle,
            exact: reservation.exact,
            remaining: Arc::downgrade(&reservation.remaining),
            allocation: reservation.allocation.clone(),
        };
        let Some(writer) = self
            .staging
            .open_reserved_writer(params.media_type, params.metadata, binding)
            .await?
        else {
            return Ok(Outcome::Error(wire::AcquisitionError::LimitExceeded));
        };
        reservation.opened = true;
        Ok(Outcome::Ok(writer))
    }

    async fn checkpoint(
        &mut self,
        params: wire::AcquisitionReservationCheckpointParams,
    ) -> Result<wire::AcquisitionReservationCheckpointReply> {
        let id = params.receiver.0.id();
        let reservation = self
            .reservations
            .get_mut(id)
            .ok_or_else(invalid_reservation)?;
        let (file, charged) = self
            .staging
            .checkpoint_file(&params.artifact, &params.receiver.0)?;
        let descriptor = Descriptor {
            reference: params.artifact.reference,
            media_type: params.artifact.media_type,
            size_bytes: params.artifact.size_bytes.0,
            metadata: params
                .artifact
                .metadata
                .into_iter()
                .map(Facet::from)
                .collect(),
        };
        if reservation
            .exact
            .is_some_and(|exact| exact != descriptor.size_bytes)
        {
            return Ok(Outcome::Error(wire::AcquisitionError::Conflict));
        }
        let prepared = match reservation.prepared {
            Some(prepared) => prepared,
            None => {
                let binding = Preparation {
                    scope: self.scope,
                    grant: self.grant,
                    key: reservation.key.clone(),
                };
                let client = self.client.clone();
                let prepared = task::spawn_blocking(move || {
                    let result = client.prepare_bundle(binding, file);
                    drop(charged);
                    result
                })
                .await??;
                use crate::operations::telemetry::{self, AcquisitionPhase};
                telemetry::acquisition_bytes(
                    AcquisitionPhase::ExternalPreparation,
                    prepared.evidence.size,
                );
                reservation.prepared = Some(prepared.id);
                prepared.id
            }
        };
        let receipt: Receipt = self
            .request(Request::Checkpoint {
                scope: self.scope,
                grant: self.grant,
                prepared,
                continuation: params.continuation.into(),
                descriptor,
            })
            .await?;
        crate::records_and_archives::publication_boundary("acquisition-before-checkpoint-reply");
        Ok(Outcome::Ok(self.wire_receipt(receipt)?))
    }
}

fn acquisition_error(error: Error) -> Result<wire::AcquisitionError> {
    use wire::AcquisitionError as Refusal;
    let Some(failure) = error.downcast_ref::<Failure>() else {
        return Err(error);
    };
    Ok(match failure.kind {
        FailureKind::StaleAuthority => Refusal::StaleAuthority,
        FailureKind::Cancelled => Refusal::Cancelled,
        FailureKind::Settled => Refusal::Closed,
        FailureKind::Conflict => Refusal::Conflict,
        FailureKind::LimitExceeded => Refusal::LimitExceeded,
        FailureKind::Capacity => Refusal::Capacity,
        FailureKind::Busy => Refusal::Busy,
        FailureKind::NotDeclared => Refusal::NotDeclared,
        FailureKind::ResumeRequired => Refusal::ResumeRequired,
        FailureKind::SourceIncompatible => Refusal::SourceIncompatible,
        _ => return Err(error),
    })
}

fn encode_reply<T: Serialize>(
    reply: Result<Outcome<T, wire::AcquisitionError>>,
) -> Result<Box<RawValue>> {
    let reply = match reply {
        Ok(reply) => reply,
        Err(error) => Outcome::Error(acquisition_error(error)?),
    };
    Ok(serde_json::value::to_raw_value(&reply)?)
}

fn invalid_reservation() -> Error {
    Error::msg("Unknown acquisition reservation")
}

impl From<wire::ExpectationUpdate> for Update {
    fn from(update: wire::ExpectationUpdate) -> Self {
        Self {
            base_revision: update.base_revision.0,
            capture_basis: update.capture_basis,
            changes: update.changes.into_iter().map(Change::from).collect(),
            continuation: update.continuation.into(),
        }
    }
}

impl From<wire::ContinuationUpdate> for Continuation {
    fn from(value: wire::ContinuationUpdate) -> Self {
        match value {
            wire::ContinuationUpdate::Keep => Self::Keep,
            wire::ContinuationUpdate::Set(value) => Self::Set(value),
            wire::ContinuationUpdate::Clear => Self::Clear,
        }
    }
}

impl From<wire::ComponentKey> for Component {
    fn from(key: wire::ComponentKey) -> Self {
        Self {
            asset: key.asset_key,
            component: key.component_key,
        }
    }
}

impl From<Component> for wire::ComponentKey {
    fn from(key: Component) -> Self {
        Self {
            asset_key: key.asset,
            component_key: key.component,
        }
    }
}

impl From<PluginMetadata> for Facet {
    fn from(facet: PluginMetadata) -> Self {
        Self {
            schema: facet.schema,
            json: facet.json,
        }
    }
}

impl From<wire::ExpectationChange> for Change {
    fn from(change: wire::ExpectationChange) -> Self {
        use wire::ExpectationChange as E;
        match change {
            E::DeclareAsset(expectation) => Self::DeclareAsset(expectation.into()),
            E::DeclareComponent(expectation) => Self::DeclareComponent(ComponentExpectation {
                key: expectation.key.into(),
                exact_bytes: expectation.exact_bytes.map(|bytes| bytes.0),
            }),
            E::ReviseSize(expectation) => Self::ReviseSize(expectation.into()),
            E::SealAsset(seal) => Self::SealAsset(AssetSeal {
                asset: seal.asset_key,
                coverage: seal.coverage.into(),
            }),
            E::SealScope(coverage) => Self::SealScope(coverage.into()),
        }
    }
}

impl From<wire::AssetExpectation> for AssetExpectation {
    fn from(expectation: wire::AssetExpectation) -> Self {
        Self {
            asset: expectation.asset_key,
            size: match expectation.size {
                wire::ExpectedSize::Exact(bytes) => ExpectedSize::Exact(bytes.0),
                wire::ExpectedSize::Estimated(bytes) => ExpectedSize::Estimated(bytes.0),
                wire::ExpectedSize::Unknown(diagnostic) => ExpectedSize::Unknown(diagnostic.into()),
            },
        }
    }
}

impl From<wire::ScopeCoverage> for Coverage {
    fn from(coverage: wire::ScopeCoverage) -> Self {
        match coverage {
            wire::ScopeCoverage::Complete => Self::Complete,
            wire::ScopeCoverage::Partial(gaps) => Self::Partial(
                gaps.into_iter()
                    .map(|gap| Deficiency {
                        disposition: match gap.disposition {
                            wire::DeficiencyDisposition::Retryable => Disposition::Retryable,
                            wire::DeficiencyDisposition::Terminal => Disposition::Terminal,
                            wire::DeficiencyDisposition::Unknown => Disposition::Unknown,
                        },
                        diagnostic: gap.diagnostic.into(),
                    })
                    .collect(),
            ),
            wire::ScopeCoverage::Indeterminate(diagnostic) => {
                Self::Indeterminate(diagnostic.into())
            }
        }
    }
}

impl From<wire::OutcomeDiagnostic> for Diagnostic {
    fn from(diagnostic: wire::OutcomeDiagnostic) -> Self {
        Self {
            message: diagnostic.message,
            evidence: diagnostic.evidence.into_iter().map(Facet::from).collect(),
        }
    }
}

impl From<Position> for wire::AcquisitionPosition {
    fn from(position: Position) -> Self {
        Self {
            scope_revision: DecimalU64(position.revision),
            capture_basis: position.capture_basis,
            continuation: position.continuation,
            coverage: position.coverage.map(wire::ScopeCoverage::from),
        }
    }
}

impl From<Coverage> for wire::ScopeCoverage {
    fn from(coverage: Coverage) -> Self {
        match coverage {
            Coverage::Complete => Self::Complete,
            Coverage::Partial(gaps) => Self::Partial(
                gaps.into_iter()
                    .map(|gap| wire::Deficiency {
                        disposition: match gap.disposition {
                            Disposition::Retryable => wire::DeficiencyDisposition::Retryable,
                            Disposition::Terminal => wire::DeficiencyDisposition::Terminal,
                            Disposition::Unknown => wire::DeficiencyDisposition::Unknown,
                        },
                        diagnostic: gap.diagnostic.into(),
                    })
                    .collect(),
            ),
            Coverage::Indeterminate(diagnostic) => Self::Indeterminate(diagnostic.into()),
        }
    }
}

impl From<Diagnostic> for wire::OutcomeDiagnostic {
    fn from(diagnostic: Diagnostic) -> Self {
        Self {
            message: diagnostic.message,
            evidence: diagnostic
                .evidence
                .into_iter()
                .map(|facet| PluginMetadata {
                    schema: facet.schema,
                    json: facet.json,
                })
                .collect(),
        }
    }
}

impl From<input_plugin::AcquisitionResult> for Terminal {
    fn from(result: input_plugin::AcquisitionResult) -> Self {
        Self {
            revision: result.scope_revision.0,
            outcome: result.outcome.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugins::discovery::decode;
    use serde_json::json;

    #[test]
    fn canonical_wire_integer_and_terminal_shapes() -> Result<()> {
        // The ratified update/terminal vector encodes u64 fields as strings.
        let mut wire = json!({
            "base-revision":"2", "capture-basis":null,
            "changes":[
                {"tag":"revise-size","value":{"asset-key":"book","size":{"tag":"exact","value":"3"}}},
                {"tag":"seal-asset","value":{"asset-key":"book","coverage":"complete"}},
                {"tag":"seal-scope","value":"complete"},
            ],
            "continuation":"clear"
        });
        let decoded = Update::from(stashd_protocol::rpc::decode::<wire::ExpectationUpdate>(
            &serde_json::to_vec(&wire)?,
        )?);
        assert_eq!(decoded.base_revision, 2);
        assert_eq!(decoded.changes.len(), 3);
        assert_eq!(decoded.continuation, Continuation::Clear);
        wire["changes"][0]["value"]["size"]["value"] = json!(3);
        assert!(
            stashd_protocol::rpc::decode::<wire::ExpectationUpdate>(&serde_json::to_vec(&wire)?)
                .is_err()
        );
        wire["changes"][0]["value"]["size"]["value"] = json!("3");
        wire["continuation"] = json!({"tag":"clear","value":null});
        assert!(
            stashd_protocol::rpc::decode::<wire::ExpectationUpdate>(&serde_json::to_vec(&wire)?)
                .is_err()
        );

        let mut wire = json!({"scope-revision":"3", "outcome":"complete"});
        let terminal = decode::<input_plugin::AcquisitionResult>(&wire)?;
        assert_eq!(Terminal::from(terminal).outcome, Coverage::Complete);
        wire["outcome"] = json!({"tag":"complete","value":null});
        assert!(decode::<input_plugin::AcquisitionResult>(&wire).is_err());
        wire["outcome"] = json!("complete");
        wire["artifacts"] = json!([]);
        assert!(decode::<input_plugin::AcquisitionResult>(&wire).is_err());
        assert!(
            decode::<input_plugin::AcquisitionResult>(
                &json!({"scope-revision":"3","outcome":"interrupted"})
            )
            .is_err()
        );
        Ok(())
    }
}
