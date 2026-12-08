use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;

use laravel::{Error, Result, task};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use stashd_protocol::input_world::{input_host as wire, io_host::PluginMetadata};
use stashd_protocol::rpc::{DecimalU64, Outcome};
use uuid::Uuid;

use super::rpc::record;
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

const INPUT: &str = "stashd:plugin/input-host.";
const RESERVATION: &str = "stashd:plugin/input-host.acquisition-reservation";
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

    pub(crate) fn launch(intent: Intent, position: &Position) -> Result<Value> {
        Ok(json!({
            "intent":intent, "position": wire_position(position)?,
            "maximum-changes-per-update":MAX_CHANGES, "maximum-entries-per-page":MAX_ENTRIES,
        }))
    }

    pub(crate) fn terminal(value: &Value) -> Result<Terminal> {
        let fields = record(value, &["scope-revision", "outcome"])?;
        Ok(Terminal {
            revision: staging::size(&fields["scope-revision"])?,
            outcome: variant(&fields["outcome"])?,
        })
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

    pub(super) fn handles(method: &str, params: &Value) -> bool {
        matches!(
            method.strip_prefix(INPUT),
            Some(
                "acquisition-state"
                    | "confirm-resume"
                    | "reserve"
                    | "acquisition-reservation.extend"
                    | "acquisition-reservation.open-writer"
                    | "acquisition-reservation.checkpoint"
            )
        ) || method == "stashd:plugin/rpc.resource-drop"
            && params["resource"]["$resource"]["type"] == RESERVATION
    }

    pub(super) async fn call(
        &mut self,
        method: &str,
        params: Value,
        response_bytes: usize,
    ) -> Result<Value> {
        let result = self.dispatch(method, params).await;
        let mut value = match result {
            Ok(result) => result,
            Err(error) => refused(acquisition_error(error)?),
        };
        if serde_json::to_vec(&value)?.len() > response_bytes {
            if method == "stashd:plugin/input-host.acquisition-state" {
                value = refused(wire::AcquisitionError::LimitExceeded);
            } else {
                // A durable mutation may already have won. Closing the
                // channel preserves uncertainty for the peer to reconcile.
                return Err(Error::msg(
                    "Acquisition response exceeds the negotiated frame",
                ));
            }
        }
        Ok(value)
    }

    async fn dispatch(&mut self, method: &str, params: Value) -> Result<Value> {
        let scope = self.scope;
        let grant = self.grant;
        if method == "stashd:plugin/rpc.resource-drop" {
            let fields = record(&params, &["resource"])?;
            let id = reservation_handle(&fields["resource"])?;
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
            task::spawn_blocking(move || reservation.allocation.resize(used)).await??;
            return Ok(Value::Null);
        }
        let mut method = method
            .strip_prefix(INPUT)
            .expect("registered progressive callback");
        let response = match method {
            "acquisition-state" => self.state(&params).await?,
            "confirm-resume" => {
                let fields = record(&params, &["capture-basis", "compatibility"])?;
                let capture_basis = string(&fields["capture-basis"])?.to_owned();
                let compatibility: Compatibility = variant(&fields["compatibility"])?;
                crate::records_and_archives::publication_boundary(
                    "acquisition-before-confirmation",
                );
                self.request::<()>(Request::ConfirmResume {
                    scope,
                    grant,
                    capture_basis,
                    compatibility,
                })
                .await?;
                crate::records_and_archives::publication_boundary(
                    "acquisition-before-confirmation-reply",
                );
                json!({"ok":null})
            }
            "reserve" => {
                let key = component(&record(&params, &["key"])?["key"])?;
                self.reserve(key).await?
            }
            _ => {
                self.request::<()>(Request::CheckGrant {
                    scope,
                    grant,
                    mutation: true,
                })
                .await?;
                method = method
                    .strip_prefix("acquisition-reservation.")
                    .expect("registered reservation method");
                self.reservation_call(method, &params).await?
            }
        };
        Ok(response)
    }

    pub(super) async fn update_expectations(
        &mut self,
        params: wire::UpdateExpectationsParams,
    ) -> Result<wire::UpdateExpectationsReply> {
        let changed = async {
            self.discovery
                .sync(&self.client, self.scope, self.grant)
                .await?;
            self.request::<Position>(Request::UpdateExpectations {
                scope: self.scope,
                grant: self.grant,
                update: params.update.into(),
            })
            .await
        }
        .await;
        match changed {
            Ok(position) => {
                self.discovery.basis.clone_from(&position.capture_basis);
                Ok(Outcome::Ok(position.into()))
            }
            Err(error) => Ok(Outcome::Error(acquisition_error(error)?)),
        }
    }

    async fn state(&mut self, params: &Value) -> Result<Value> {
        self.require_live().await?;
        let fields = record(params, &["cursor", "maximum"])?;
        let maximum: u32 = serde_json::from_value(fields["maximum"].clone())?;
        if maximum == 0 || maximum > MAX_ENTRIES {
            return Ok(refused(wire::AcquisitionError::LimitExceeded));
        }
        let (stamp, offset) = if fields["cursor"].is_null() {
            self.discovery
                .sync(&self.client, self.scope, self.grant)
                .await?;
            (None, 0)
        } else {
            let cursor = string(&fields["cursor"])?;
            let Some((_, stamp, offset)) =
                self.cursor.as_ref().filter(|(token, _, _)| token == cursor)
            else {
                return Ok(refused(wire::AcquisitionError::Conflict));
            };
            (Some(*stamp), *offset)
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
        Ok(
            json!({"ok":{"position":wire_position(&page.position)?, "entries":entries, "next":next}}),
        )
    }

    fn entry(&self, entry: Entry) -> Result<Value> {
        Ok(match entry {
            Entry::Asset { state } => json!({"tag":"asset","value":{
                "expectation":{"asset-key":state.expectation.asset,"size":wire_size(&state.expectation.size)?},
                "coverage":state.coverage.as_ref().map(wire_variant).transpose()?,
            }}),
            Entry::Component {
                expectation,
                receipt,
            } => json!({"tag":"component","value":{
                "expectation":{"key":wire_component(&expectation.key),"exact-bytes":expectation.exact_bytes.map(|size| size.to_string())},
                "receipt":receipt.as_ref().map(|receipt| self.wire_receipt(receipt)).transpose()?,
            }}),
        })
    }

    fn wire_receipt(&self, receipt: &Receipt) -> Result<Value> {
        Ok(json!({
            "id":receipt.id, "asset-id":progressive_asset_id(&self.binding, &receipt.key.asset)?,
            "key":wire_component(&receipt.key), "size-bytes":receipt.evidence.size.to_string(),
            "sha512":receipt.evidence.digest,
        }))
    }

    async fn reserve(&mut self, key: Component) -> Result<Value> {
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
            return Ok(
                json!({"ok":{"tag":"already-accepted","value":self.wire_receipt(&receipt)?}}),
            );
        }
        if self
            .reservations
            .values()
            .any(|reservation| reservation.key == key)
        {
            return Ok(refused(wire::AcquisitionError::Busy));
        }
        if self.reservations.len() >= MAX_RESERVATIONS {
            return Ok(refused(wire::AcquisitionError::LimitExceeded));
        }
        let desired = expectation.exact_bytes.unwrap_or(INITIAL_BYTES);
        if desired > self.grant.maximum_bytes {
            return Ok(refused(wire::AcquisitionError::Capacity));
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
        Ok(json!({"ok":{"tag":"reserved","value":{
            "reservation":{"$resource":{"type":RESERVATION,"id":id}},
            "authorised-bytes":authorised.to_string(),
        }}}))
    }

    async fn reservation_call(&mut self, method: &str, params: &Value) -> Result<Value> {
        let fields = record(
            params,
            match method {
                "extend" => &["self", "additional-bytes"],
                "open-writer" => &["self", "media-type", "metadata"],
                "checkpoint" => &["self", "artifact", "continuation"],
                _ => unreachable!(),
            },
        )?;
        let id = reservation_handle(&fields["self"])?;
        let reservation = self
            .reservations
            .get_mut(id)
            .ok_or_else(invalid_reservation)?;
        match method {
            "extend" => {
                let additional = staging::size(&fields["additional-bytes"])?;
                if additional == 0 {
                    return Err(Error::msg("Reservation extension must be positive"));
                }
                if reservation.prepared.is_some() {
                    return Ok(refused(wire::AcquisitionError::Closed));
                }
                let Some(total) = reservation
                    .authorised
                    .checked_add(additional)
                    .filter(|total| *total <= self.grant.maximum_bytes)
                else {
                    return Ok(refused(wire::AcquisitionError::Capacity));
                };
                let allocation = reservation.allocation.clone();
                task::spawn_blocking(move || allocation.resize(total)).await??;
                reservation.authorised = total;
                let mut remaining = reservation.remaining.lock().await;
                *remaining.as_mut().expect("live reservation") += additional;
                Ok(json!({"ok":total.to_string()}))
            }
            "open-writer" => {
                if reservation.opened {
                    return Ok(refused(wire::AcquisitionError::Busy));
                }
                let binding = WriterBinding {
                    id: id.to_owned(),
                    exact: reservation.exact,
                    remaining: Arc::downgrade(&reservation.remaining),
                    allocation: reservation.allocation.clone(),
                };
                let Some(writer) = self
                    .staging
                    .create_writer(&fields["media-type"], &fields["metadata"], Some(binding))
                    .await?
                else {
                    return Ok(refused(wire::AcquisitionError::LimitExceeded));
                };
                reservation.opened = true;
                Ok(json!({"ok":writer}))
            }
            "checkpoint" => {
                let (file, charged) = self.staging.checkpoint_file(&fields["artifact"], id)?;
                let descriptor = staged_descriptor(&fields["artifact"])?;
                let continuation: Continuation = variant(&fields["continuation"])?;
                if reservation
                    .exact
                    .is_some_and(|exact| exact != descriptor.size_bytes)
                {
                    return Ok(refused(wire::AcquisitionError::Conflict));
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
                        continuation,
                        descriptor,
                    })
                    .await?;
                crate::records_and_archives::publication_boundary(
                    "acquisition-before-checkpoint-reply",
                );
                Ok(json!({"ok":self.wire_receipt(&receipt)?}))
            }
            _ => unreachable!(),
        }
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

fn refused(tag: wire::AcquisitionError) -> Value {
    json!({"error":tag})
}

fn reservation_handle(value: &Value) -> Result<&str> {
    let (kind, id) = staging::handle(value)?;
    if kind != RESERVATION {
        return Err(invalid_reservation());
    }
    Ok(id)
}

fn invalid_reservation() -> Error {
    Error::msg("Unknown acquisition reservation")
}

fn staged_descriptor(value: &Value) -> Result<Descriptor> {
    let fields = record(
        value,
        &["reference", "media-type", "size-bytes", "metadata"],
    )?;
    Ok(Descriptor {
        reference: string(&fields["reference"])?.to_owned(),
        media_type: serde_json::from_value(fields["media-type"].clone())?,
        size_bytes: staging::size(&fields["size-bytes"])?,
        metadata: serde_json::from_value(fields["metadata"].clone())?,
    })
}

impl From<wire::ExpectationUpdate> for Update {
    fn from(update: wire::ExpectationUpdate) -> Self {
        Self {
            base_revision: update.base_revision.0,
            capture_basis: update.capture_basis,
            changes: update.changes.into_iter().map(Change::from).collect(),
            continuation: match update.continuation {
                wire::ContinuationUpdate::Keep => Continuation::Keep,
                wire::ContinuationUpdate::Set(value) => Continuation::Set(value),
                wire::ContinuationUpdate::Clear => Continuation::Clear,
            },
        }
    }
}

impl From<wire::ExpectationChange> for Change {
    fn from(change: wire::ExpectationChange) -> Self {
        use wire::ExpectationChange as E;
        match change {
            E::DeclareAsset(expectation) => Self::DeclareAsset(expectation.into()),
            E::DeclareComponent(expectation) => Self::DeclareComponent(ComponentExpectation {
                key: Component {
                    asset: expectation.key.asset_key,
                    component: expectation.key.component_key,
                },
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
            evidence: diagnostic
                .evidence
                .into_iter()
                .map(|facet| Facet {
                    schema: facet.schema,
                    json: facet.json,
                })
                .collect(),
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

fn component(value: &Value) -> Result<Component> {
    let fields = record(value, &["asset-key", "component-key"])?;
    Ok(Component {
        asset: string(&fields["asset-key"])?.to_owned(),
        component: string(&fields["component-key"])?.to_owned(),
    })
}

fn wire_component(key: &Component) -> Value {
    json!({"asset-key":key.asset,"component-key":key.component})
}

fn wire_position(position: &Position) -> Result<Value> {
    Ok(json!({
        "scope-revision":position.revision.to_string(),"capture-basis":position.capture_basis,
        "coverage":position.coverage.as_ref().map(wire_variant).transpose()?,
        "continuation":position.continuation,
    }))
}

fn wire_size(value: &impl Serialize) -> Result<Value> {
    let mut value = wire_variant(value)?;
    if matches!(value["tag"].as_str(), Some("exact" | "estimated")) {
        value["value"] = json!(
            value["value"]
                .as_u64()
                .expect("typed byte count")
                .to_string()
        );
    }
    Ok(value)
}

fn variant<T: DeserializeOwned>(value: &Value) -> Result<T> {
    if value.is_string() {
        return Ok(serde_json::from_value(value.clone())?);
    }
    let fields = record(value, &["tag", "value"])?;
    // Acquisition variants have no nullable payloads. Serde accepts a tagged null for unit cases.
    if fields["value"].is_null() {
        return Err(Error::msg("Invalid null acquisition variant payload"));
    }
    let tag = string(&fields["tag"])?;
    Ok(serde_json::from_value(json!({tag:fields["value"]}))?)
}

fn wire_variant(value: &impl Serialize) -> Result<Value> {
    let value = serde_json::to_value(value)?;
    match value.as_object().and_then(|object| object.iter().next()) {
        Some((tag, payload)) => Ok(json!({"tag":tag,"value":payload})),
        None => Ok(value),
    }
}

fn string(value: &Value) -> Result<&str> {
    value
        .as_str()
        .ok_or_else(|| Error::msg("Expected WIT string"))
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(Session::terminal(&wire)?.outcome, Coverage::Complete);
        wire["outcome"] = json!({"tag":"complete","value":null});
        assert!(Session::terminal(&wire).is_err());
        wire["outcome"] = json!("complete");
        wire["artifacts"] = json!([]);
        assert!(Session::terminal(&wire).is_err());
        assert!(Session::terminal(&json!({"scope-revision":"3","outcome":"interrupted"})).is_err());
        Ok(())
    }
}
