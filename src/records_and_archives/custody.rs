mod capture;
mod journal;
mod legacy;
pub(crate) mod progressive;
mod progressive_publication;
mod storage;

use std::fmt;
use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use laravel::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::task::{self, JoinSet};
use uuid::Uuid;

use crate::operations::telemetry::{self, AcquisitionProgress, Activity, Disposition};

use super::{Evidence, Vault, publication_boundary};
pub(super) use capture::LINK as CAPTURE_LINK;
pub(crate) use capture::{Capture, Published};
use journal::{Event, Journal};
pub(crate) use legacy::{legacy_binding, pack_legacy};
use progressive::{Compatibility, Entry, Page, Stamp, Terminal, Update};
pub(crate) use progressive_publication::progressive_asset_id;
pub(crate) use storage::StagingAllocation;
use storage::{RECORD_LIMIT, Storage};

const MAXIMUM_BYTES: u64 = 16 * 1024 * 1024 * 1024;
pub(crate) const MAXIMUM_CAPTURE_BYTES: u64 = MAXIMUM_BYTES;
const MAXIMUM_LEASE_MS: u64 = 300_000;
const CONNECTIONS: usize = 8;
const TIMEOUT: Duration = Duration::from_secs(5);

macro_rules! custody_id {
    ($($type:ident),+ $(,)?) => {$(
        #[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
        #[serde(transparent)]
        pub(crate) struct $type(pub(crate) Uuid);

        impl fmt::Display for $type {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { self.0.fmt(f) }
        }
    )+};
}

custody_id!(ScopeId, PreparationId, AttemptKey, IncarnationId, ReceiptId);

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum FailureKind {
    Invalid,
    Busy,
    Capacity,
    UnknownScope,
    StaleAuthority,
    Cancelled,
    Settled,
    Conflict,
    LimitExceeded,
    NotDeclared,
    ResumeRequired,
    SourceIncompatible,
    Integrity,
    Uncertain,
    Unavailable,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Failure {
    pub kind: FailureKind,
    detail: String,
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.detail)
    }
}

impl std::error::Error for Failure {}

fn failure(kind: FailureKind, detail: impl Into<String>) -> Error {
    Failure {
        kind,
        detail: detail.into(),
    }
    .into()
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Binding {
    pub item: String,
    pub producer: String,
    pub source: String,
}

impl Binding {
    pub(crate) fn validate(&self) -> Result<()> {
        text(&self.item, 512)?;
        super::item_id(&self.item).map_err(|e| failure(FailureKind::Invalid, e.to_string()))?;
        text(&self.producer, 512)?;
        text(&self.source, 512)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Grant {
    pub attempt: AttemptKey,
    incarnation: IncarnationId,
    token: Uuid,
    pub epoch: u64,
    pub maximum_bytes: u64,
}

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Component {
    pub asset: String,
    pub component: String,
}

impl Component {
    fn validate(&self) -> Result<()> {
        semantic_key(&self.asset)?;
        semantic_key(&self.component)
    }
}

fn semantic_key(key: &str) -> Result<()> {
    if key.len() > 255
        || key.split('/').any(|part| {
            matches!(part, "" | "." | "..")
                || !part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
        })
    {
        return Err(failure(
            FailureKind::Invalid,
            "Invalid custody semantic key",
        ));
    }
    Ok(())
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Preparation {
    pub scope: ScopeId,
    pub grant: Grant,
    pub key: Component,
}

impl Preparation {
    fn validate(&self) -> Result<()> {
        self.key.validate()?;
        if self.grant.epoch == 0
            || self.grant.maximum_bytes > MAXIMUM_BYTES
            || self.grant.attempt.0.is_nil()
            || self.grant.incarnation.0.is_nil()
            || self.grant.token.is_nil()
        {
            return Err(failure(
                FailureKind::Invalid,
                "Invalid custody preparation grant",
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Prepared {
    pub id: PreparationId,
    request: Preparation,
    pub(crate) evidence: Evidence,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Continuation {
    Keep,
    Set(String),
    Clear,
}

impl Continuation {
    fn validate(&self) -> Result<()> {
        if let Self::Set(value) = self {
            text(value, 2048)?;
        }
        Ok(())
    }

    fn apply(&self, value: &mut Option<String>) {
        match self {
            Self::Keep => {}
            Self::Set(next) => *value = Some(next.clone()),
            Self::Clear => *value = None,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Outcome {
    Complete,
    Partial(String),
    Indeterminate(String),
}

impl Outcome {
    fn validate(&self) -> Result<()> {
        match self {
            Self::Complete => Ok(()),
            Self::Partial(evidence) | Self::Indeterminate(evidence) => text(evidence, 4096),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Receipt {
    pub id: ReceiptId,
    pub key: Component,
    pub evidence: Evidence,
    pub sequence: u64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Accepted {
    receipt: Receipt,
    prepared: Prepared,
    continuation: Continuation,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    descriptor: Option<progressive::Descriptor>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Settlement {
    watermark: u64,
    outcome: Outcome,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct ScopeFacts {
    pub epoch: u64,
    pub sequence: u64,
    pub binding: Option<Binding>,
    pub live_grant: Option<Grant>,
    last_active_grant: Option<Grant>,
    pub latest_attempt: Option<AttemptKey>,
    pub cancelled: bool,
    pub stopped: bool,
    pub accepted: usize,
    pub watermark: u64,
    continuation: Option<String>,
    pub settlement: Option<Settlement>,
    pub captured: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progressive_position: Option<progressive::Position>,
    #[serde(default)]
    pub discovery_closed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progressive_terminal: Option<Terminal>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restart_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_sequence: Option<u64>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Restart {
    pub id: Uuid,
    pub prior: Option<Uuid>,
    pub stopped_at: u64,
}

fn text(value: &str, maximum: usize) -> Result<()> {
    if value.is_empty() || value.len() > maximum {
        return Err(failure(
            FailureKind::Invalid,
            "Empty or over-limit custody value",
        ));
    }
    Ok(())
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "kebab-case", deny_unknown_fields)]
pub(crate) enum Request {
    Status,
    Changes {
        cursor: Option<(IncarnationId, u64)>,
    },
    Inspect {
        scope: ScopeId,
    },
    Receipt {
        scope: ScopeId,
        key: Component,
    },
    Activate {
        scope: ScopeId,
        binding: Binding,
        attempt: AttemptKey,
        expected_epoch: u64,
        lease_ms: u64,
        maximum_bytes: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        progressive: Option<progressive::Intent>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        restart: Option<Restart>,
    },
    Renew {
        scope: ScopeId,
        grant: Grant,
        lease_ms: u64,
    },
    Revoke {
        scope: ScopeId,
        grant: Grant,
    },
    Cancel {
        scope: ScopeId,
        expected_epoch: u64,
    },
    Stop {
        scope: ScopeId,
        binding: Binding,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        restart: Option<Restart>,
    },
    Accept {
        scope: ScopeId,
        grant: Grant,
        prepared: PreparationId,
        continuation: Continuation,
    },
    Checkpoint {
        scope: ScopeId,
        grant: Grant,
        prepared: PreparationId,
        continuation: Continuation,
        descriptor: progressive::Descriptor,
    },
    AcquisitionState {
        scope: ScopeId,
        grant: Grant,
        stamp: Option<Stamp>,
        offset: usize,
    },
    CheckComponent {
        scope: ScopeId,
        grant: Grant,
        key: Component,
    },
    CheckGrant {
        scope: ScopeId,
        grant: Grant,
        mutation: bool,
    },
    Stage {
        scope: ScopeId,
        grant: Grant,
    },
    ConfirmResume {
        scope: ScopeId,
        grant: Grant,
        capture_basis: String,
        compatibility: Compatibility,
    },
    UpdateExpectations {
        scope: ScopeId,
        grant: Grant,
        update: Update,
    },
    ImportDiscovery {
        scope: ScopeId,
        grant: Grant,
        index: usize,
        observation: Option<progressive::DiscoveryObservation>,
        closed: bool,
    },
    SeedRetry {
        scope: ScopeId,
        grant: Grant,
        parent: ScopeId,
    },
    CheckRetry {
        scope: ScopeId,
    },
    SettleAcquisition {
        scope: ScopeId,
        grant: Grant,
        terminal: Terminal,
    },
    Adopt {
        scope: ScopeId,
        grant: Grant,
        prepared: PreparationId,
        capture: Capture,
    },
    Publish {
        scope: ScopeId,
    },
    FilesystemCaptures {
        input_id: Uuid,
        after: Option<ScopeId>,
    },
    Prepare {
        preparation: Preparation,
    },
    Settle {
        scope: ScopeId,
        grant: Grant,
        watermark: u64,
        outcome: Outcome,
    },
    Collect,
}

impl Request {
    fn data(&self) -> bool {
        matches!(
            self,
            Self::Accept { .. }
                | Self::Checkpoint { .. }
                | Self::Adopt { .. }
                | Self::Publish { .. }
                | Self::Collect
        )
    }
}

struct Service {
    _leader: File,
    storage: Storage,
    vault: Vault,
    journal: Mutex<Journal>,
    admission: storage::Admission,
    recovery: journal::Recovery,
}

impl Service {
    fn journal(&self) -> Result<MutexGuard<'_, Journal>> {
        self.journal
            .lock()
            .map_err(|_| Error::msg("Custody authority stopped after an internal failure"))
    }

    fn checked_request(&self, command: Request) -> Result<Value> {
        let check = || {
            if let Err(error) = self.storage.profile.recheck(&self.vault) {
                // Do not resume writes just because an unsafe setting was restored.
                self.journal()?.uncertain = true;
                return Err(error);
            }
            Ok(())
        };
        check()?;
        let outcome = self.request(command);
        check()?;
        outcome
    }

    fn request(&self, request: Request) -> Result<Value> {
        if matches!(request, Request::Collect) {
            let _no_preparers = self.storage.preparation_lock(true)?;
            let cleanup = self.journal()?.cleanup()?;
            return Ok(json!({"removed":cleanup.collect(&self.storage)?}));
        }
        if let Request::Accept {
            scope,
            grant,
            prepared,
            continuation,
        } = request
        {
            return self.accept(scope, grant, prepared, continuation, None, None);
        }
        if let Request::Checkpoint {
            scope,
            grant,
            prepared,
            continuation,
            descriptor,
        } = request
        {
            return self.accept(scope, grant, prepared, continuation, None, Some(descriptor));
        }
        if let Request::Adopt {
            scope,
            grant,
            prepared,
            capture,
        } = request
        {
            capture.validate()?;
            return self.accept(
                scope,
                grant,
                prepared,
                Continuation::Keep,
                Some(capture),
                None,
            );
        }
        if let Request::Publish { scope } = request {
            return self.publish(scope).map(|result| json!(result));
        }
        let mut journal = self.journal()?;
        if matches!(request, Request::Status) {
            return Ok(json!({
                "profile":self.storage.profile, "incarnation":journal.incarnation,
                "operator_claim":self.admission.operator_claim(),
                "quarantined_scopes":journal.quarantined.len(), "uncertain":journal.uncertain,
                "maximum_payload_bytes":MAXIMUM_BYTES, "preparation_limits":self.storage.limits,
                "recovery":self.recovery, "backend_probe":"passed"
            }));
        }
        journal.require_healthy()?;
        let incarnation = journal.incarnation;
        let result = match request {
            Request::Changes { cursor } => journal.changes(cursor),
            Request::FilesystemCaptures { input_id, after } => {
                json!(journal.filesystem_captures(input_id, after)?)
            }
            Request::Inspect { scope } => json!(journal.scope(scope)?.inspect(incarnation)),
            Request::Receipt { scope, key } => {
                key.validate()?;
                json!(
                    journal
                        .scope(scope)?
                        .accepted
                        .get(&key)
                        .map(|entry| &entry.receipt)
                )
            }
            Request::Prepare { preparation } => {
                let current = journal.scope(preparation.scope)?;
                current.require_live(incarnation, preparation.grant)?;
                preparation.validate()?;
                if current.progressive.is_some() {
                    current
                        .require_progressive_mutation()?
                        .component(&preparation.key)?;
                }
                json!(self.storage.limits)
            }
            Request::Activate {
                scope,
                binding,
                attempt,
                expected_epoch,
                lease_ms,
                maximum_bytes,
                progressive,
                restart,
            } => {
                binding.validate()?;
                deadline(lease_ms)?;
                if attempt.0.is_nil() || maximum_bytes > MAXIMUM_BYTES {
                    return Err(failure(
                        FailureKind::Invalid,
                        "Missing Attempt identity or custody grant exceeds byte limit",
                    ));
                }
                let current = journal.open_scope(&self.storage, scope)?;
                current.check_activation(progressive, restart)?;
                if let Some(grant) = current.live(incarnation) {
                    if grant.attempt == attempt
                        && grant.epoch.checked_sub(1) == Some(expected_epoch)
                        && grant.maximum_bytes == maximum_bytes
                        && current.initial_lease_ms == lease_ms
                        && current.binding.as_ref() == Some(&binding)
                        && current.intent == progressive
                        && current.restart_id == restart.map(|restart| restart.id)
                    {
                        return Ok(json!(grant));
                    }
                    return Err(failure(
                        FailureKind::Busy,
                        "Custody scope already has a live grant",
                    ));
                }
                if current.epoch != expected_epoch || current.attempts.contains(&attempt) {
                    return Err(failure(
                        FailureKind::StaleAuthority,
                        "Stale custody activation",
                    ));
                }
                let epoch = expected_epoch
                    .checked_add(1)
                    .ok_or_else(|| failure(FailureKind::Capacity, "Custody epoch exhausted"))?;
                let grant = Grant {
                    attempt,
                    incarnation,
                    token: Uuid::new_v4(),
                    epoch,
                    maximum_bytes,
                };
                journal.commit(
                    &self.storage,
                    scope,
                    Event::Activate {
                        binding,
                        grant,
                        lease_ms,
                        progressive,
                        restart,
                    },
                )?;
                json!(grant)
            }
            Request::Renew {
                scope,
                grant,
                lease_ms,
            } => {
                journal.scope(scope)?.require_live(incarnation, grant)?;
                journal.commit(&self.storage, scope, Event::Renew { grant, lease_ms })?;
                Value::Null
            }
            Request::Revoke { scope, grant } => {
                let current = journal.scope(scope)?;
                if current.revoked == Some(grant) && grant.incarnation == incarnation {
                    return Ok(Value::Null);
                }
                current.require_open()?;
                if current.active != Some(grant) || grant.incarnation != incarnation {
                    return Err(failure(
                        FailureKind::StaleAuthority,
                        "Stale custody authority",
                    ));
                }
                journal.commit(&self.storage, scope, Event::Revoke { grant })?;
                Value::Null
            }
            Request::Cancel {
                scope,
                expected_epoch,
            } => {
                let current = journal.scope(scope)?;
                if current.epoch != expected_epoch {
                    return Err(failure(
                        FailureKind::StaleAuthority,
                        "Stale custody cancellation",
                    ));
                }
                if !current.cancelled {
                    journal.commit(&self.storage, scope, Event::Cancel { expected_epoch })?;
                }
                Value::Null
            }
            Request::Stop {
                scope,
                binding,
                restart,
            } => {
                binding.validate()?;
                let current = journal.open_scope(&self.storage, scope)?;
                if current
                    .binding
                    .as_ref()
                    .is_some_and(|current| *current != binding)
                {
                    return Err(failure(
                        FailureKind::Conflict,
                        "Custody cancellation binding differs",
                    ));
                }
                let advances = current.check_restart(restart)?;
                if (!current.stopped || advances) && current.settlement.is_none() {
                    journal.commit(&self.storage, scope, Event::Stop { binding, restart })?;
                }
                json!(journal.scope(scope)?.inspect(incarnation))
            }
            Request::Settle {
                scope,
                grant,
                watermark,
                outcome,
            } => {
                outcome.validate()?;
                let current = journal.scope(scope)?;
                if current.progressive.is_some() {
                    return Err(failure(
                        FailureKind::Invalid,
                        "Progressive scope requires a typed terminal result",
                    ));
                }
                let settlement = Settlement { watermark, outcome };
                if let Some((recorded_grant, recorded)) = &current.settlement {
                    if *recorded_grant == grant && *recorded == settlement {
                        return Ok(json!(recorded));
                    }
                    return Err(failure(
                        FailureKind::Conflict,
                        "Custody settlement conflicts",
                    ));
                }
                current.require_live(incarnation, grant)?;
                journal.commit(
                    &self.storage,
                    scope,
                    Event::Settle {
                        grant,
                        settlement: settlement.clone(),
                    },
                )?;
                json!(settlement)
            }
            Request::AcquisitionState {
                scope,
                grant,
                stamp,
                offset,
            } => {
                let current = journal.scope(scope)?;
                current.require_live(incarnation, grant)?;
                let state = current.progressive()?;
                let position = &state.position;
                let version = Stamp {
                    revision: position.revision,
                    watermark: current.watermark,
                };
                if stamp.is_some_and(|stamp| stamp != version) || (stamp.is_none() && offset != 0) {
                    return Err(failure(
                        FailureKind::Conflict,
                        "Acquisition snapshot changed",
                    ));
                }
                let entry = state.entry(offset, &current.accepted);
                json!(Page {
                    stamp: version,
                    position: position.clone(),
                    entry
                })
            }
            Request::CheckComponent { scope, grant, key } => {
                let current = journal.scope(scope)?;
                current.require_live(incarnation, grant)?;
                let state = current.require_progressive_mutation()?;
                key.validate()?;
                json!(Entry::Component {
                    expectation: state.component(&key)?.clone(),
                    receipt: current
                        .accepted
                        .get(&key)
                        .map(|saved| saved.receipt.clone()),
                })
            }
            Request::CheckGrant {
                scope,
                grant,
                mutation,
            } => {
                let current = journal.scope(scope)?;
                current.require_live(incarnation, grant)?;
                if mutation {
                    current.require_progressive_mutation()?;
                }
                Value::Null
            }
            Request::Stage { scope, grant } => {
                let current = journal.scope(scope)?;
                current.require_live(incarnation, grant)?;
                current.progressive()?;
                json!(self.storage.limits)
            }
            Request::ConfirmResume {
                scope,
                grant,
                capture_basis,
                compatibility,
            } => {
                let current = journal.scope(scope)?;
                current.require_live(incarnation, grant)?;
                current.validate_confirmation(&capture_basis, &compatibility)?;
                let compatible = compatibility.compatible();
                if current.progressive()?.confirmation.is_none() {
                    journal.commit(
                        &self.storage,
                        scope,
                        Event::ConfirmResume {
                            grant,
                            capture_basis,
                            compatibility,
                        },
                    )?;
                }
                if !compatible {
                    return Err(failure(
                        FailureKind::SourceIncompatible,
                        "Source compatibility was refused",
                    ));
                }
                Value::Null
            }
            Request::UpdateExpectations {
                scope,
                grant,
                update,
            } => {
                let current = journal.scope(scope)?;
                current.require_live(incarnation, grant)?;
                if let Some(position) = current.require_progressive_mutation()?.replay(&update)? {
                    return Ok(json!(position));
                }
                journal.commit(
                    &self.storage,
                    scope,
                    Event::UpdateExpectations { grant, update },
                )?;
                json!(journal.scope(scope)?.progressive()?.position)
            }
            Request::ImportDiscovery {
                scope,
                grant,
                index,
                observation,
                closed,
            } => {
                let current = journal.scope(scope)?;
                current.require_live(incarnation, grant)?;
                if current
                    .progressive()?
                    .check_import(index, observation.as_ref(), closed)?
                {
                    journal.commit(
                        &self.storage,
                        scope,
                        Event::ImportDiscovery {
                            grant,
                            index,
                            observation,
                            closed,
                        },
                    )?;
                }
                Value::Null
            }
            Request::SeedRetry {
                scope,
                grant,
                parent,
            } => {
                let current = journal.scope(scope)?;
                current.require_live(incarnation, grant)?;
                if let Some(retry) = &current.progressive()?.retry {
                    if retry.parent != parent {
                        return Err(failure(
                            FailureKind::Conflict,
                            "Retry Missing belongs to a different capture",
                        ));
                    }
                    return Ok(Value::Null);
                }
                let original = journal.scope(parent)?;
                if current.binding != original.binding {
                    return Err(failure(
                        FailureKind::Conflict,
                        "Retry Missing source or producer differs",
                    ));
                }
                let plan = original.retry_plan(parent)?;
                journal.commit(&self.storage, scope, Event::SeedRetry { grant, plan })?;
                Value::Null
            }
            Request::CheckRetry { scope } => {
                journal.scope(scope)?.retry_plan(scope)?;
                Value::Null
            }
            Request::SettleAcquisition {
                scope,
                grant,
                terminal,
            } => {
                let current = journal.scope(scope)?;
                if let Some(saved) = &current.progressive()?.terminal {
                    if saved == &terminal
                        && current
                            .settlement
                            .as_ref()
                            .is_some_and(|(owner, _)| *owner == grant)
                    {
                        return Ok(json!(saved));
                    }
                    return Err(failure(FailureKind::Settled, "Acquisition has settled"));
                }
                current.require_live(incarnation, grant)?;
                journal.commit(
                    &self.storage,
                    scope,
                    Event::SettleAcquisition {
                        grant,
                        terminal: terminal.clone(),
                    },
                )?;
                json!(terminal)
            }
            Request::Status
            | Request::Accept { .. }
            | Request::Checkpoint { .. }
            | Request::Adopt { .. }
            | Request::Publish { .. }
            | Request::Collect => unreachable!(),
        };
        Ok(result)
    }

    fn accept(
        &self,
        scope: ScopeId,
        grant: Grant,
        id: PreparationId,
        continuation: Continuation,
        capture: Option<Capture>,
        descriptor: Option<progressive::Descriptor>,
    ) -> Result<Value> {
        continuation.validate()?;
        let binding = {
            let journal = self.journal()?;
            journal.require_healthy()?;
            let current = journal.scope(scope)?;
            if let Some(capture) = &capture
                && let Some(saved) = current.capture_replay(grant, id, capture)
            {
                return Ok(json!(saved));
            }
            current.require_live(journal.incarnation, grant)?;
            if descriptor.is_some() {
                current.require_progressive_mutation()?;
                if let Some(saved) = current
                    .accepted
                    .values()
                    .find(|entry| entry.prepared.id == id)
                {
                    if saved.prepared.request.grant == grant
                        && saved.continuation == continuation
                        && saved.descriptor == descriptor
                    {
                        return Ok(json!(saved.receipt));
                    }
                    return Err(failure(FailureKind::Conflict, "Checkpoint replay differs"));
                }
            } else if current.progressive.is_some() {
                return Err(failure(
                    FailureKind::Invalid,
                    "Progressive scope requires a staged checkpoint",
                ));
            }
            current.binding.clone()
        };
        let _keep_prepared = self.storage.read_preparations()?;
        let (directory, prepared) = self
            .storage
            .prepared_record(id)
            .map_err(|error| failure(FailureKind::Integrity, error.to_string()))?;
        if prepared.request.scope != scope || prepared.request.grant != grant {
            return Err(failure(
                FailureKind::Conflict,
                "Prepared payload belongs to a different custody grant",
            ));
        }
        let mut file = self
            .storage
            .verify_payload(&directory, &prepared)
            .map_err(|error| failure(FailureKind::Integrity, error.to_string()))?;
        let progressive = descriptor.is_some();
        if progressive {
            telemetry::acquisition_progress(
                AcquisitionProgress::BytesVerified,
                prepared.evidence.size,
            );
        }
        if let Some(capture) = &capture {
            capture.check(binding.as_ref(), &prepared.request.key)?;
            capture.verify_payload(&mut file, scope, binding.as_ref().expect("checked binding"))?;
        }
        #[cfg(feature = "custody-fault-injection")]
        verification_gate()?;
        let mut journal = self.journal()?;
        journal.require_healthy()?;
        let current = journal.scope(scope)?;
        if let Some(capture) = &capture
            && let Some(saved) = current.capture_replay(grant, id, capture)
        {
            return Ok(json!(saved));
        }
        current.require_live(journal.incarnation, grant)?;
        let key = &prepared.request.key;
        if let Some(capture) = &capture {
            capture.check(current.binding.as_ref(), key)?;
            if !current.accepted.is_empty() {
                return Err(failure(
                    FailureKind::Conflict,
                    "Capture requires an empty acceptance scope",
                ));
            }
        }
        if let Some(saved) = current.accepted.get(key) {
            if saved.prepared == prepared && saved.continuation == continuation {
                return Ok(json!(saved.receipt));
            }
            return Err(failure(
                FailureKind::Conflict,
                "Custody component already accepted a different checkpoint",
            ));
        }
        let receipt = Receipt {
            id: ReceiptId(Uuid::new_v5(&scope.0, &serde_json::to_vec(key)?)),
            key: key.clone(),
            evidence: prepared.evidence.clone(),
            sequence: current.sequence + 1,
        };
        journal.commit(
            &self.storage,
            scope,
            Event::Accept {
                capture: capture.map(Box::new),
                accepted: Box::new(Accepted {
                    receipt: receipt.clone(),
                    prepared,
                    continuation,
                    descriptor,
                }),
            },
        )?;
        drop(journal);
        if progressive {
            telemetry::acquisition_progress(AcquisitionProgress::ComponentsAccepted, 1);
        }
        publication_boundary("custody-before-reply");
        Ok(json!(receipt))
    }

    fn publish(&self, scope: ScopeId) -> Result<Published> {
        telemetry::measure_blocking(
            Activity::PreservationPublication,
            || self.publish_to_vault(scope),
            classify_decision,
        )
    }

    fn publish_to_vault(&self, scope: ScopeId) -> Result<Published> {
        // Neither byte verification nor OCFL I/O holds the custody decision mutex.
        let _payloads = self.storage.read_preparations()?;
        let publication = self.vault.durable_publication()?;
        if self.journal()?.scope(scope)?.progressive.is_some() {
            return self.publish_progressive(&publication, scope);
        }
        let (binding, capture, accepted, released) = {
            let journal = self.journal()?;
            journal.require_healthy()?;
            journal.scope(scope)?.captured()?
        };
        let result = if let Some(released) = released {
            released.verify(&self.vault, scope, &binding, &capture, &accepted)?;
            released
        } else {
            let payload = self.storage.verified_payload(&accepted.prepared)?;
            let released = capture.publish(&publication, scope, &binding, &accepted, payload)?;
            released.verify(&self.vault, scope, &binding, &capture, &accepted)?;
            #[cfg(feature = "custody-fault-injection")]
            if std::env::var("STASHD_CUSTODY_FAIL").as_deref() == Ok("archive-sync-before-release")
            {
                return Err(failure(
                    FailureKind::Unavailable,
                    "Injected archive sync failure before custody release",
                ));
            }
            publication.sync()?;
            publication_boundary("custody-before-release-authorization");
            let mut journal = self.journal()?;
            journal.require_healthy()?;
            journal.commit(
                &self.storage,
                scope,
                Event::Release {
                    published: Box::new(released.clone()),
                },
            )?;
            drop(journal);
            publication_boundary("custody-release-authorized");
            released
        };
        if result.has_candidate() {
            self.vault
                .release_captured(&publication, &scope.to_string())?;
        }
        self.storage.release_payload(&accepted.prepared)?;
        publication_boundary("custody-after-release");
        Ok(result)
    }

    fn publish_progressive(
        &self,
        publication: &super::ocfl::Publication<'_>,
        scope: ScopeId,
    ) -> Result<Published> {
        let interrupted = self.publish_interrupted(publication, scope)?;
        let (snapshot, released, prior_watermark) = {
            let journal = self.journal()?;
            journal.require_healthy()?;
            let current = journal.scope(scope)?;
            if current.progressive()?.terminal.is_none() {
                return interrupted.ok_or_else(|| {
                    failure(FailureKind::Conflict, "No interrupted capture to publish")
                });
            }
            (
                current.progressive_capture(None)?,
                current.progressive_release.clone(),
                current
                    .snapshots
                    .last_key_value()
                    .map_or(0, |(_, snapshot)| snapshot.watermark),
            )
        };
        let released = if let Some(released) = released {
            snapshot.verify(&self.vault, scope, scope, &released)?;
            released
        } else {
            let published = snapshot.publish(publication, &self.storage, scope, scope)?;
            snapshot.verify(&self.vault, scope, scope, &published)?;
            #[cfg(feature = "custody-fault-injection")]
            if std::env::var("STASHD_CUSTODY_FAIL").as_deref() == Ok("archive-sync-before-release")
            {
                return Err(failure(
                    FailureKind::Unavailable,
                    "Injected archive sync failure before custody release",
                ));
            }
            publication.sync()?;
            publication_boundary("custody-before-release-authorization");
            let mut journal = self.journal()?;
            journal.require_healthy()?;
            journal.commit(
                &self.storage,
                scope,
                Event::ReleaseProgressive {
                    published: Box::new(published.clone()),
                },
            )?;
            drop(journal);
            telemetry::acquisition_progress(
                AcquisitionProgress::ComponentsPublished,
                snapshot
                    .accepted
                    .values()
                    .filter(|entry| entry.receipt.sequence > prior_watermark)
                    .count() as u64,
            );
            if published.status == capture::Status::Preserved {
                telemetry::acquisition_progress(AcquisitionProgress::ItemsPreserved, 1);
            }
            publication_boundary("custody-release-authorized");
            published
        };
        self.vault
            .release_captured(publication, &scope.to_string())?;
        for entry in snapshot.accepted.values() {
            self.storage.release_payload(&entry.prepared)?;
        }
        publication_boundary("custody-after-release");
        Ok(released)
    }

    fn publish_interrupted(
        &self,
        publication: &super::ocfl::Publication<'_>,
        scope: ScopeId,
    ) -> Result<Option<Published>> {
        let (sequence, capture, saved, prior_watermark) = {
            let mut journal = self.journal()?;
            journal.require_healthy()?;
            let current = journal.scope(scope)?;
            let latest = current.snapshots.last_key_value();
            let pending = latest.is_some_and(|(_, snapshot)| snapshot.published.is_none());
            let settled = current.progressive()?.terminal.is_some();
            if !pending
                && !settled
                && latest.is_none_or(|(_, snapshot)| snapshot.watermark < current.watermark)
            {
                if current.live(journal.incarnation).is_some() {
                    return Err(failure(
                        FailureKind::Busy,
                        "Acquisition still has a live grant",
                    ));
                }
                let watermark = current.watermark;
                journal.commit(
                    &self.storage,
                    scope,
                    Event::SnapshotProgressive { watermark },
                )?;
            }
            let current = journal.scope(scope)?;
            let mut snapshots = current.snapshots.iter().rev();
            let Some((&sequence, snapshot)) = snapshots.next() else {
                return Ok(None);
            };
            let prior_watermark = snapshots.next().map_or(0, |(_, prior)| prior.watermark);
            (
                sequence,
                current.progressive_capture(Some(snapshot))?,
                snapshot.published.clone(),
                prior_watermark,
            )
        };
        let transaction = progressive_publication::snapshot_id(scope, sequence);
        let published = if let Some(saved) = saved {
            capture.verify(&self.vault, scope, transaction, &saved)?;
            saved
        } else {
            let result = capture.publish(publication, &self.storage, scope, transaction)?;
            capture.verify(&self.vault, scope, transaction, &result)?;
            publication.sync()?;
            let mut journal = self.journal()?;
            journal.require_healthy()?;
            journal.commit(
                &self.storage,
                scope,
                Event::PublishProgressiveSnapshot {
                    snapshot: sequence,
                    published: Box::new(result.clone()),
                },
            )?;
            drop(journal);
            telemetry::acquisition_progress(
                AcquisitionProgress::ComponentsPublished,
                capture
                    .accepted
                    .values()
                    .filter(|entry| entry.receipt.sequence > prior_watermark)
                    .count() as u64,
            );
            result
        };
        self.vault
            .release_captured(publication, &transaction.to_string())?;
        Ok(Some(published))
    }
}

#[cfg(feature = "custody-fault-injection")]
fn verification_gate() -> Result<()> {
    use std::io::Read;

    if let Some(path) = std::env::var_os("STASHD_CUSTODY_VERIFICATION_GATE") {
        let mut gate = UnixStream::connect(path)?;
        gate.set_read_timeout(Some(TIMEOUT))?;
        gate.read_exact(&mut [0])?;
    }
    Ok(())
}

fn deadline(lease_ms: u64) -> Result<Duration> {
    if !(1..=MAXIMUM_LEASE_MS).contains(&lease_ms) {
        return Err(failure(
            FailureKind::Invalid,
            "Custody lease is outside supported limits",
        ));
    }
    Ok(storage::boottime() + Duration::from_millis(lease_ms))
}

pub(crate) fn capabilities(root: &Path) -> Result<Value> {
    let vault = Vault::open(root)?;
    Ok(
        json!({"profile":storage::profile(&vault)?, "durability":"unqualified", "backend_probe":"not-run",
              "storage_support":"experimental", "operator_claim":null,
              "proof_mode_available":cfg!(feature = "custody-fault-injection")}),
    )
}

pub(crate) fn prepare(root: &Path, request: &str, source: &Path) -> Result<Value> {
    let preparation: Preparation = storage::decode(request.as_bytes())?;
    Ok(json!(
        Client::open(root, None)?.prepare(preparation, source)?
    ))
}

pub(crate) fn request(root: &Path, command: &str) -> Result<Value> {
    let client = Client::open(root, None)?;
    let message: Request = storage::decode(command.as_bytes())?;
    send(&client.storage, message.data(), command)
}

pub(crate) struct Client {
    storage: Storage,
}

impl Client {
    pub(crate) fn finish_filesystem_captures(vault: &Vault, input_id: Uuid) -> Result<()> {
        if !storage::exists(vault)? {
            return Ok(());
        }
        let client = Self {
            storage: Storage::open(vault)?,
        };
        client.require_deployment()?;
        let mut after = None;
        loop {
            let scopes: Vec<ScopeId> =
                client.call(Request::FilesystemCaptures { input_id, after })?;
            let Some(last) = scopes.last().copied() else {
                return Ok(());
            };
            for scope in scopes {
                client.call::<Published>(Request::Publish { scope })?;
            }
            after = Some(last);
        }
    }

    pub(crate) fn require_deployment(&self) -> Result<()> {
        telemetry::measure_blocking(
            Activity::CustodyStatus,
            || self.check_deployment(),
            classify_decision,
        )
    }

    fn check_deployment(&self) -> Result<()> {
        let reply = send(&self.storage, false, r#"{"op":"status"}"#)?;
        let label = reply.get("durability").and_then(Value::as_str);
        let supported = label == Some(storage::SYNCHRONIZED)
            || cfg!(feature = "custody-fault-injection") && label == Some(storage::PROOF);
        if supported
            && reply["ok"]["backend_probe"] == "passed"
            && reply["ok"]["uncertain"] == false
        {
            return Ok(());
        }
        Err(failure(
            FailureKind::Unavailable,
            "Acquisition requires a healthy, synchronized custody authority",
        ))
    }

    pub(crate) fn open(root: &Path, expected_vault: Option<&str>) -> Result<Self> {
        let vault = Vault::open(root)?;
        if expected_vault.is_some_and(|expected| expected != vault.identity().urn()) {
            return Err(failure(
                FailureKind::Conflict,
                "Custody offer belongs to a different Vault",
            ));
        }
        let storage = Storage::open(&vault)
            .map_err(|error| failure(FailureKind::Unavailable, error.to_string()))?;
        Ok(Self { storage })
    }

    pub(crate) fn call<T: serde::de::DeserializeOwned>(&self, request: Request) -> Result<T> {
        let activity = match request {
            Request::Status => Activity::CustodyStatus,
            Request::Activate { .. } => Activity::CustodyActivate,
            Request::Renew { .. } => Activity::CustodyRenew,
            Request::Prepare { .. } => Activity::CustodyPrepareDecision,
            Request::Accept { .. } | Request::Adopt { .. } | Request::Checkpoint { .. } => {
                Activity::CustodyAccept
            }
            Request::Publish { .. } => Activity::CustodyPublish,
            _ => Activity::CustodyControl,
        };
        telemetry::measure_blocking(activity, || self.exchange(request), classify_decision)
    }

    fn exchange<T: serde::de::DeserializeOwned>(&self, request: Request) -> Result<T> {
        let reply = send(
            &self.storage,
            request.data(),
            &serde_json::to_string(&request)?,
        )?;
        let invalid = || {
            failure(
                FailureKind::Uncertain,
                "Custody outcome uncertain: invalid authority reply",
            )
        };
        match (reply.get("ok"), reply.get("failure")) {
            (Some(value), None) => serde_json::from_value(value.clone()).map_err(|_| invalid()),
            (None, Some(fault)) => Err(serde_json::from_value::<Failure>(fault.clone())
                .map_err(|_| invalid())?
                .into()),
            _ => Err(invalid()),
        }
    }

    pub(crate) fn prepare(&self, request: Preparation, source: &Path) -> Result<Prepared> {
        let limits = self.call(Request::Prepare {
            preparation: request.clone(),
        })?;
        telemetry::measure_blocking(
            Activity::CustodyPrepare,
            || self.storage.prepare(request, source, limits),
            classify_decision,
        )
    }

    pub(crate) fn prepare_bundle(&self, request: Preparation, file: File) -> Result<Prepared> {
        let limits = self.call(Request::Prepare {
            preparation: request.clone(),
        })?;
        telemetry::measure_blocking(
            Activity::CustodyPrepare,
            || self.storage.prepare_file(request, file, None, limits),
            classify_decision,
        )
    }

    pub(crate) fn staging(
        &self,
        scope: ScopeId,
        grant: Grant,
        bytes: u64,
    ) -> Result<StagingAllocation> {
        if bytes > grant.maximum_bytes {
            return Err(failure(FailureKind::Capacity, "Staging exceeds grant"));
        }
        let limits = self.call(Request::Stage { scope, grant })?;
        self.storage.staging(bytes, limits)
    }
}

fn classify_decision<T>(result: &Result<T>) -> Disposition {
    match result {
        Ok(_) => Disposition::Accepted,
        Err(error) => match error.downcast_ref::<Failure>().map(|failure| failure.kind) {
            Some(FailureKind::Busy) => Disposition::Busy,
            Some(FailureKind::Capacity) => Disposition::Capacity,
            Some(FailureKind::Cancelled) => Disposition::Cancelled,
            Some(FailureKind::UnknownScope) => Disposition::NoWork,
            Some(FailureKind::Uncertain | FailureKind::Unavailable) => Disposition::Unconfirmed,
            _ => Disposition::Failed,
        },
    }
}

fn send(storage: &Storage, data: bool, command: &str) -> Result<Value> {
    if command.len() > RECORD_LIMIT || command.bytes().any(|byte| byte == b'\n') {
        return Err(Error::msg("Custody command exceeds frame limits"));
    }
    let mut stream = UnixStream::connect(storage.socket(data))
        .map_err(|e| failure(FailureKind::Unavailable, e.to_string()))?;
    let timeout = if data {
        Duration::from_secs(1800)
    } else {
        Duration::from_secs(60)
    };
    stream.set_write_timeout(Some(TIMEOUT))?;
    let received = || {
        failure(
            FailureKind::Uncertain,
            "Custody outcome uncertain: authority reply frame lost",
        )
    };
    writeln!(stream, "{command}").map_err(|_| received())?;
    storage::decode(&read_line(&stream, timeout).map_err(|_| received())?).map_err(|_| received())
}

pub(crate) async fn serve(
    root: PathBuf,
    qualification: Option<PathBuf>,
    proof: bool,
) -> Result<()> {
    let (service, control, data) = task::spawn_blocking(move || {
        let vault = Vault::open(&root)?;
        let profile = storage::profile(&vault)?;
        let admission = profile.admit(qualification.as_deref(), proof)?;
        let (storage, leader) = Storage::start(&vault)?;
        if storage.profile != profile {
            return Err(Error::msg("Custody mount changed during startup"));
        }
        storage::sync_vault(&vault, &root)?;
        storage.probe()?;
        let start = Instant::now();
        let journal = Journal::recover(&storage, &vault, admission)?;
        storage.profile.recheck(&vault)?;
        let recovery = journal.recovery(start.elapsed());
        let control = bind_socket(&storage.socket(false))?;
        let data = bind_socket(&storage.socket(true))?;
        let service = Service {
            _leader: leader,
            storage,
            vault,
            journal: Mutex::new(journal),
            admission,
            recovery,
        };
        Ok::<_, Error>((Arc::new(service), control, data))
    })
    .await??;
    let control = tokio::net::UnixListener::from_std(control)?;
    let data = tokio::net::UnixListener::from_std(data)?;
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    let mut requests = JoinSet::new();
    let mut payloads = JoinSet::new();
    println!(
        "{}",
        json!({"ready":true, "durability":service.admission.durability()})
    );
    loop {
        tokio::select! {
            _ = terminate.recv() => break,
            _ = interrupt.recv() => break,
            Some(result) = requests.join_next(), if !requests.is_empty() => result?,
            Some(result) = payloads.join_next(), if !payloads.is_empty() => result?,
            incoming = control.accept(), if requests.len() < CONNECTIONS => {
                start_connection(&mut requests, &service, incoming?.0, false)?;
            }
            incoming = data.accept(), if payloads.len() < service.storage.limits.verifications => {
                start_connection(&mut payloads, &service, incoming?.0, true)?;
            }
        }
    }
    drop((control, data));
    while let Some(result) = requests.join_next().await {
        result?;
    }
    while let Some(result) = payloads.join_next().await {
        result?;
    }
    std::fs::remove_file(service.storage.socket(false))?;
    std::fs::remove_file(service.storage.socket(true))?;
    Ok(())
}

fn bind_socket(path: &Path) -> Result<UnixListener> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_socket() => std::fs::remove_file(path)?,
        Ok(_) => return Err(Error::msg("Invalid custody socket evidence")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let listener = UnixListener::bind(path)?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

fn start_connection(
    tasks: &mut JoinSet<()>,
    service: &Arc<Service>,
    stream: tokio::net::UnixStream,
    data: bool,
) -> Result<()> {
    let stream = stream.into_std()?;
    let service = service.clone();
    tasks.spawn_blocking(move || {
        if let Err(error) = serve_one(&service, stream, data) {
            tracing::debug!(%error, "Custody connection closed");
        }
    });
    Ok(())
}

fn read_line(mut stream: &UnixStream, timeout: Duration) -> Result<Vec<u8>> {
    let deadline = Instant::now() + timeout;
    let mut bytes = Vec::new();
    let mut chunk = [0; 4096];
    while bytes.len() <= RECORD_LIMIT {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        stream.set_read_timeout(Some(remaining))?;
        let count = stream.read(&mut chunk)?;
        if count == 0 {
            break;
        }
        if let Some(end) = chunk[..count].iter().position(|byte| *byte == b'\n') {
            if bytes.len() + end > RECORD_LIMIT {
                break;
            }
            bytes.extend_from_slice(&chunk[..end]);
            return Ok(bytes);
        }
        bytes.extend_from_slice(&chunk[..count]);
    }
    Err(failure(
        FailureKind::Invalid,
        "Invalid custody command frame",
    ))
}

fn serve_one(service: &Service, mut stream: UnixStream, data: bool) -> Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    let result = storage::decode::<Request>(&read_line(&stream, TIMEOUT)?)
        .map_err(|e| failure(FailureKind::Invalid, e.to_string()))
        .and_then(|command| {
            if command.data() != data {
                return Err(failure(
                    FailureKind::Invalid,
                    "Wrong custody socket for request",
                ));
            }
            service.checked_request(command)
        });
    let reply = match result {
        Ok(value) => json!({"durability":service.admission.durability(),"ok":value}),
        Err(error) => {
            let detail = error.to_string();
            let fault = error.downcast_ref::<Failure>().cloned().unwrap_or(Failure {
                kind: FailureKind::Unavailable,
                detail: detail.clone(),
            });
            json!({"durability":service.admission.durability(),"error":detail,"failure":fault})
        }
    };
    let encoded = serde_json::to_string(&reply)?;
    if encoded.len() >= RECORD_LIMIT {
        return Err(Error::msg("Custody reply exceeds frame limit"));
    }
    writeln!(stream, "{encoded}")?;
    Ok(())
}
