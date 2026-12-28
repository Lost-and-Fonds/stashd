use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::time::Duration;

use laravel::{Error, Result};
use rustix::fs::Mode;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::progressive::{
    Compatibility, Coverage, DiscoveryObservation, Intent, Progressive, RetryPlan, Terminal, Update,
};
use super::progressive_publication::{ProgressiveCapture, Snapshot, snapshot_id};
use super::storage::{Install, Storage, boottime, directory, entries, install, names, read_record};
use super::{
    Accepted, AttemptKey, Binding, Capture, Component, Failure, FailureKind, Grant, IncarnationId,
    MAXIMUM_BYTES, MAXIMUM_LEASE_MS, Outcome, PreparationId, Published, Receipt, ReceiptId,
    Restart, ScopeFacts, ScopeId, Settlement, Vault, deadline, failure, publication_boundary,
};

const FORMAT: u8 = 1;
// shortcut: bounded eager replay; measure before increasing these limits.
const MAX_RECORDS: u64 = 4096;
const COLLECTION_BATCH: usize = 128;

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub(super) enum Event {
    Activate {
        binding: Binding,
        grant: Grant,
        lease_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        progressive: Option<Intent>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        restart: Option<Restart>,
    },
    Renew {
        grant: Grant,
        lease_ms: u64,
    },
    Revoke {
        grant: Grant,
    },
    Cancel {
        expected_epoch: u64,
    },
    Stop {
        binding: Binding,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        restart: Option<Restart>,
    },
    Accept {
        accepted: Box<Accepted>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        capture: Option<Box<Capture>>,
    },
    Settle {
        grant: Grant,
        settlement: Settlement,
    },
    ConfirmResume {
        grant: Grant,
        capture_basis: String,
        compatibility: Compatibility,
    },
    UpdateExpectations {
        grant: Grant,
        update: Update,
    },
    ImportDiscovery {
        grant: Grant,
        index: usize,
        observation: Option<DiscoveryObservation>,
        closed: bool,
    },
    SeedRetry {
        grant: Grant,
        plan: RetryPlan,
    },
    SettleAcquisition {
        grant: Grant,
        terminal: Terminal,
    },
    Release {
        published: Box<Published>,
    },
    ReleaseProgressive {
        published: Box<Published>,
    },
    SnapshotProgressive {
        watermark: u64,
    },
    PublishProgressiveSnapshot {
        snapshot: u64,
        published: Box<Published>,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Record {
    format: u8,
    vault: String,
    scope: ScopeId,
    writer: IncarnationId,
    sequence: u64,
    previous: Option<String>,
    event: Event,
}

impl Event {
    fn grant(&self) -> Option<Grant> {
        match self {
            Self::Activate { grant, .. }
            | Self::Renew { grant, .. }
            | Self::Revoke { grant }
            | Self::Settle { grant, .. }
            | Self::ConfirmResume { grant, .. }
            | Self::UpdateExpectations { grant, .. }
            | Self::ImportDiscovery { grant, .. }
            | Self::SeedRetry { grant, .. }
            | Self::SettleAcquisition { grant, .. } => Some(*grant),
            Self::Accept { accepted, .. } => Some(accepted.prepared.request.grant),
            Self::Cancel { .. }
            | Self::Stop { .. }
            | Self::Release { .. }
            | Self::SnapshotProgressive { .. }
            | Self::PublishProgressiveSnapshot { .. }
            | Self::ReleaseProgressive { .. } => None,
        }
    }
}

#[derive(Clone, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Head {
    sequence: u64,
    sha512: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Incarnation {
    format: u8,
    vault: String,
    host: String,
    durability: String,
    id: IncarnationId,
}

pub(super) struct Scope {
    id: ScopeId,
    sha512: Option<String>,
    pub(super) sequence: u64,
    revision: u64,
    pub(super) binding: Option<Binding>,
    pub(super) epoch: u64,
    pub(super) active: Option<Grant>,
    pub(super) revoked: Option<Grant>,
    pub(super) attempts: BTreeSet<AttemptKey>,
    latest_attempt: Option<AttemptKey>,
    pub(super) initial_lease_ms: u64,
    deadline: Option<Duration>,
    pub(super) cancelled: bool,
    pub(super) stopped: bool,
    pub(super) restart_id: Option<Uuid>,
    stop_sequence: u64,
    pub(super) accepted: BTreeMap<Component, Accepted>,
    pub(super) watermark: u64,
    continuation: Option<String>,
    pub(super) settlement: Option<(Grant, Settlement)>,
    pub(super) progressive: Option<Progressive>,
    pub(super) intent: Option<Intent>,
    capture: Option<Capture>,
    released: Option<Published>,
    pub(super) progressive_release: Option<Published>,
    pub(super) snapshots: BTreeMap<u64, Snapshot>,
}

impl Scope {
    pub(super) fn retry_plan(&self, id: ScopeId) -> Result<RetryPlan> {
        let published = self.progressive_release.as_ref().ok_or_else(|| {
            failure(
                FailureKind::Conflict,
                "Retry Missing requires verified prior publication",
            )
        })?;
        self.progressive()?
            .retry_plan(id, published.item.clone(), &self.accepted)
    }

    fn empty(id: ScopeId) -> Self {
        Self {
            id,
            sha512: None,
            sequence: 0,
            revision: 0,
            binding: None,
            epoch: 0,
            active: None,
            revoked: None,
            attempts: BTreeSet::new(),
            latest_attempt: None,
            initial_lease_ms: 0,
            deadline: None,
            cancelled: false,
            stopped: false,
            restart_id: None,
            stop_sequence: 0,
            accepted: BTreeMap::new(),
            watermark: 0,
            continuation: None,
            settlement: None,
            progressive: None,
            intent: None,
            capture: None,
            released: None,
            progressive_release: None,
            snapshots: BTreeMap::new(),
        }
    }

    pub(super) fn live(&self, incarnation: IncarnationId) -> Option<Grant> {
        self.active.filter(|grant| {
            grant.incarnation == incarnation && self.deadline.is_some_and(|time| time > boottime())
        })
    }

    pub(super) fn require_open(&self) -> Result<()> {
        if self.settlement.is_some() {
            return Err(failure(FailureKind::Settled, "Custody scope is settled"));
        }
        if self.stopped {
            return Err(failure(FailureKind::Cancelled, "Custody scope is stopped"));
        }
        Ok(())
    }

    pub(super) fn require_live(&self, incarnation: IncarnationId, grant: Grant) -> Result<()> {
        self.require_open()?;
        if self.cancelled {
            return Err(failure(
                FailureKind::Cancelled,
                "Custody grant is cancelled",
            ));
        }
        if self.live(incarnation) != Some(grant) {
            return Err(failure(
                FailureKind::StaleAuthority,
                "Stale custody authority",
            ));
        }
        Ok(())
    }

    pub(super) fn inspect(&self, incarnation: IncarnationId) -> ScopeFacts {
        ScopeFacts {
            epoch: self.epoch,
            sequence: self.sequence,
            binding: self.binding.clone(),
            live_grant: self.live(incarnation),
            last_active_grant: self.active,
            latest_attempt: self.latest_attempt,
            cancelled: self.cancelled,
            stopped: self.stopped,
            restart_id: self.restart_id,
            stop_sequence: self.stopped.then_some(self.stop_sequence),
            accepted: self.accepted.len(),
            watermark: self.watermark,
            continuation: self.continuation.clone(),
            settlement: self.settlement.as_ref().map(|(_, outcome)| outcome.clone()),
            captured: self.capture.is_some(),
            progressive_position: self
                .progressive
                .as_ref()
                .map(|state| state.position.clone()),
            discovery_closed: self
                .progressive
                .as_ref()
                .is_some_and(|state| state.discovery_closed),
            progressive_terminal: self
                .progressive
                .as_ref()
                .and_then(|state| state.terminal.clone()),
        }
    }

    pub(super) fn progressive(&self) -> Result<&Progressive> {
        self.progressive.as_ref().ok_or_else(|| {
            failure(
                FailureKind::Invalid,
                "Scope does not use progressive acquisition",
            )
        })
    }

    pub(super) fn check_restart(&self, restart: Option<Restart>) -> Result<bool> {
        if restart.map(|restart| restart.id) == self.restart_id {
            return Ok(false);
        }
        if let Some(restart) = restart
            && self.stopped
            && !restart.id.is_nil()
            && restart.prior == self.restart_id
            && restart.stopped_at == self.stop_sequence
            && self.progressive()?.position.capture_basis.is_some()
        {
            return Ok(true);
        }
        Err(failure(
            FailureKind::StaleAuthority,
            "Stale acquisition restart or cancellation",
        ))
    }

    pub(super) fn check_activation(
        &self,
        progressive: Option<Intent>,
        restart: Option<Restart>,
    ) -> Result<()> {
        if self.check_restart(restart)?
            && progressive == Some(Intent::Resume)
            && self.settlement.is_none()
        {
            return Ok(());
        }
        self.require_open()
    }

    pub(super) fn require_progressive_mutation(&self) -> Result<&Progressive> {
        self.progressive_mutation(false)
    }

    fn progressive_mutation(&self, recovering: bool) -> Result<&Progressive> {
        let progressive = self.progressive()?;
        // Earlier Retry Missing journals could accept before the basis echo.
        let needs_confirmation = self.intent == Some(Intent::Resume)
            || (self.intent == Some(Intent::RetryMissing) && !recovering);
        progressive.check_mutation(needs_confirmation)?;
        if self.intent == Some(Intent::RetryMissing) && progressive.retry.is_none() {
            return Err(failure(
                FailureKind::Conflict,
                "Retry Missing selection has not been bound",
            ));
        }
        Ok(progressive)
    }

    pub(super) fn validate_confirmation(
        &self,
        basis: &str,
        compatibility: &Compatibility,
    ) -> Result<()> {
        let state = self.progressive()?;
        if !matches!(self.intent, Some(Intent::Resume | Intent::RetryMissing)) {
            return Err(failure(
                FailureKind::Invalid,
                "Confirmation requires Resume or Retry Missing",
            ));
        }
        if state.position.capture_basis.as_deref() != Some(basis)
            || state
                .confirmation
                .as_ref()
                .is_some_and(|prior| prior != compatibility)
        {
            return Err(failure(
                FailureKind::Conflict,
                "Resume confirmation differs",
            ));
        }
        compatibility.validate()
    }

    pub(super) fn capture_replay(
        &self,
        grant: Grant,
        id: PreparationId,
        capture: &Capture,
    ) -> Option<&Receipt> {
        self.accepted
            .values()
            .next()
            .filter(|accepted| {
                self.capture.as_ref() == Some(capture)
                    && accepted.prepared.request.grant == grant
                    && accepted.prepared.id == id
            })
            .map(|accepted| &accepted.receipt)
    }

    pub(super) fn captured(&self) -> Result<(Binding, Capture, Accepted, Option<Published>)> {
        match (&self.binding, &self.capture, self.accepted.values().next()) {
            (Some(binding), Some(capture), Some(accepted)) => Ok((
                binding.clone(),
                capture.clone(),
                accepted.clone(),
                self.released.clone(),
            )),
            _ => Err(failure(
                FailureKind::Conflict,
                "No complete capture to publish",
            )),
        }
    }

    pub(super) fn progressive_capture(
        &self,
        snapshot: Option<&Snapshot>,
    ) -> Result<ProgressiveCapture> {
        let state = self.progressive()?;
        let (position, watermark, terminal) = if let Some(snapshot) = snapshot {
            (&snapshot.position, snapshot.watermark, None)
        } else {
            let terminal = state.terminal.as_ref().ok_or_else(|| {
                failure(
                    FailureKind::Conflict,
                    "Progressive acquisition has not settled",
                )
            })?;
            (&state.position, self.watermark, Some(terminal.clone()))
        };
        Ok(ProgressiveCapture {
            binding: self.binding.clone().expect("active scope has a binding"),
            position: position.clone(),
            terminal,
            retry: state.retry.clone().filter(|_| state.retry_compatible),
            watermark,
            accepted: self
                .accepted
                .iter()
                .filter(|(_, entry)| entry.receipt.sequence <= watermark)
                .map(|(key, entry)| (key.clone(), entry.clone()))
                .collect(),
        })
    }

    fn require_recorded_grant(&self, grant: Grant) -> Result<()> {
        if self.active != Some(grant) {
            return Err(Error::msg("Custody record contradicts the active grant"));
        }
        Ok(())
    }

    fn apply(&mut self, event: &Event, sequence: u64, recovering: bool) -> Result<()> {
        if let Event::Release { published } = event {
            if self.capture.is_none() || self.released.is_some() {
                return Err(failure(
                    FailureKind::Integrity,
                    "Unexpected custody release",
                ));
            }
            self.released = Some((**published).clone());
            return Ok(());
        }
        if let Event::ReleaseProgressive { published } = event {
            if self.progressive()?.terminal.is_none()
                || self.progressive_release.is_some()
                || self
                    .snapshots
                    .values()
                    .any(|snapshot| snapshot.published.is_none())
            {
                return Err(failure(
                    FailureKind::Integrity,
                    "Unexpected progressive custody release",
                ));
            }
            self.progressive_release = Some((**published).clone());
            return Ok(());
        }
        if let Event::SnapshotProgressive { watermark } = event {
            let state = self.progressive()?;
            if state.terminal.is_some()
                || *watermark == 0
                || *watermark != self.watermark
                || self.snapshots.last_key_value().is_some_and(|(_, latest)| {
                    latest.watermark >= *watermark || latest.published.is_none()
                })
            {
                return Err(failure(
                    FailureKind::Conflict,
                    "Invalid progressive publication snapshot",
                ));
            }
            self.snapshots.insert(
                sequence,
                Snapshot {
                    position: state.position.clone(),
                    watermark: *watermark,
                    published: None,
                },
            );
            return Ok(());
        }
        if let Event::PublishProgressiveSnapshot {
            snapshot,
            published,
        } = event
        {
            let saved = self.snapshots.get_mut(snapshot).ok_or_else(|| {
                failure(
                    FailureKind::Integrity,
                    "Missing progressive publication snapshot",
                )
            })?;
            if saved.published.is_some()
                || published.transaction_id != snapshot_id(self.id, *snapshot)
            {
                return Err(failure(
                    FailureKind::Integrity,
                    "Conflicting progressive publication snapshot",
                ));
            }
            saved.published = Some((**published).clone());
            return Ok(());
        }
        match event {
            Event::Activate {
                progressive,
                restart,
                ..
            } => self.check_activation(*progressive, *restart)?,
            Event::Stop { restart, .. } if self.check_restart(*restart)? => {}
            _ => self.require_open()?,
        }
        match event {
            Event::Activate {
                binding,
                grant,
                lease_ms,
                progressive,
                restart,
            } => {
                binding.validate()?;
                if self.epoch.checked_add(1) != Some(grant.epoch)
                    || self.attempts.contains(&grant.attempt)
                    || grant.attempt.0.is_nil()
                    || grant.token.is_nil()
                    || self.binding.as_ref().is_some_and(|prior| prior != binding)
                    || grant.maximum_bytes > MAXIMUM_BYTES
                    || !(1..=MAXIMUM_LEASE_MS).contains(lease_ms)
                {
                    return Err(failure(
                        FailureKind::Conflict,
                        "Conflicting custody activation binding or epoch",
                    ));
                }
                match (self.epoch, progressive, &mut self.progressive) {
                    (0, Some(Intent::New | Intent::RetryMissing), None) => {
                        self.progressive = Some(Progressive::default())
                    }
                    (_, Some(Intent::New | Intent::RetryMissing), Some(state))
                        if state.position.revision == 0
                            && self.accepted.is_empty()
                            && (recovering || state.position.capture_basis.is_none()) =>
                    {
                        state.confirmation = None;
                    }
                    (_, Some(Intent::Resume), Some(state))
                        if state.position.capture_basis.is_some() =>
                    {
                        state.confirmation = None;
                    }
                    (_, None, None) => {}
                    _ => {
                        return Err(failure(
                            FailureKind::Conflict,
                            "Activation intent is incompatible with the custody scope",
                        ));
                    }
                }
                self.intent = *progressive;
                self.restart_id = restart.map(|restart| restart.id);
                self.attempts.insert(grant.attempt);
                self.latest_attempt = Some(grant.attempt);
                self.binding = Some(binding.clone());
                self.epoch = grant.epoch;
                self.active = Some(*grant);
                self.revoked = None;
                self.cancelled = false;
                self.stopped = false;
                self.initial_lease_ms = *lease_ms;
            }
            Event::Renew { grant, lease_ms } => {
                self.require_recorded_grant(*grant)?;
                if !(1..=MAXIMUM_LEASE_MS).contains(lease_ms) {
                    return Err(Error::msg("Invalid recorded custody renewal"));
                }
            }
            Event::Revoke { grant } => {
                self.require_recorded_grant(*grant)?;
                self.active = None;
                self.revoked = Some(*grant);
            }
            Event::Cancel { expected_epoch } => {
                if self.cancelled || self.epoch == 0 || self.epoch != *expected_epoch {
                    return Err(Error::msg(
                        "Custody cancellation refers to a different epoch",
                    ));
                }
                self.cancelled = true;
                self.active = None;
            }
            Event::Stop { binding, restart } => {
                binding.validate()?;
                if self
                    .binding
                    .as_ref()
                    .is_some_and(|current| current != binding)
                {
                    return Err(failure(
                        FailureKind::Conflict,
                        "Custody cancellation binding differs",
                    ));
                }
                self.binding = Some(binding.clone());
                self.stopped = true;
                self.stop_sequence = sequence;
                self.restart_id = restart.map(|restart| restart.id);
                self.cancelled = true;
                self.active = None;
            }
            Event::Accept { accepted, capture } => {
                let request = &accepted.prepared.request;
                self.require_recorded_grant(request.grant)?;
                request.validate()?;
                accepted.continuation.validate()?;
                let receipt = &accepted.receipt;
                if request.scope != self.id
                    || receipt.sequence != sequence
                    || receipt.evidence != accepted.prepared.evidence
                    || receipt.key != request.key
                    || receipt.id
                        != ReceiptId(Uuid::new_v5(&self.id.0, &serde_json::to_vec(&request.key)?))
                    || self.accepted.contains_key(&request.key)
                {
                    return Err(Error::msg("Contradictory custody acceptance"));
                }
                match &accepted.descriptor {
                    Some(descriptor) if capture.is_none() => {
                        let state = self.progressive_mutation(recovering)?;
                        descriptor.validate()?;
                        if descriptor.size_bytes != receipt.evidence.size {
                            return Err(failure(
                                FailureKind::Conflict,
                                "Staged descriptor differs from verified length",
                            ));
                        }
                        state.check_size(&request.key, receipt.evidence.size)?;
                    }
                    None if self.progressive.is_none() => {}
                    _ => {
                        return Err(failure(
                            FailureKind::Invalid,
                            "Invalid acceptance for this custody scope",
                        ));
                    }
                }
                if let Some(capture) = capture {
                    capture.check(self.binding.as_ref(), &request.key)?;
                    if !self.accepted.is_empty() {
                        return Err(failure(
                            FailureKind::Integrity,
                            "Capture contradicts earlier accepted components",
                        ));
                    }
                    self.capture = Some((**capture).clone());
                    self.settlement = Some((
                        request.grant,
                        Settlement {
                            watermark: sequence,
                            outcome: capture.outcome(&receipt.evidence),
                        },
                    ));
                    self.active = None;
                }
                self.accepted
                    .insert(request.key.clone(), (**accepted).clone());
                self.watermark = sequence;
                if let Some(state) = &mut self.progressive {
                    accepted
                        .continuation
                        .apply(&mut state.position.continuation);
                } else {
                    accepted.continuation.apply(&mut self.continuation);
                }
            }
            Event::Settle { grant, settlement } => {
                self.require_recorded_grant(*grant)?;
                settlement.outcome.validate()?;
                if self.progressive.is_some() || settlement.watermark != self.watermark {
                    return Err(failure(
                        FailureKind::Conflict,
                        "Custody settlement watermark differs",
                    ));
                }
                self.settlement = Some((*grant, settlement.clone()));
                self.continuation = None;
                self.active = None;
            }
            Event::ConfirmResume {
                grant,
                capture_basis,
                compatibility,
            } => {
                self.require_recorded_grant(*grant)?;
                self.validate_confirmation(capture_basis, compatibility)?;
                let state = self
                    .progressive
                    .as_mut()
                    .expect("validated progressive scope");
                if state.confirmation.is_some() {
                    return Err(failure(
                        FailureKind::Integrity,
                        "Duplicate confirmation decision in journal",
                    ));
                }
                state.retry_compatible |= state.retry.is_some() && compatibility.compatible();
                state.confirmation = Some(compatibility.clone());
            }
            Event::UpdateExpectations { grant, update } => {
                self.require_recorded_grant(*grant)?;
                self.progressive_mutation(recovering)?;
                self.progressive
                    .as_mut()
                    .expect("validated progressive scope")
                    .update(update, recovering)?;
            }
            Event::ImportDiscovery {
                grant,
                index,
                observation,
                closed,
            } => {
                self.require_recorded_grant(*grant)?;
                self.progressive()?;
                self.progressive
                    .as_mut()
                    .expect("validated progressive scope")
                    .import(*index, observation.as_ref(), *closed)?;
            }
            Event::SeedRetry { grant, plan } => {
                self.require_recorded_grant(*grant)?;
                if self.intent != Some(Intent::RetryMissing) || plan.parent == self.id {
                    return Err(failure(
                        FailureKind::Conflict,
                        "Retry Missing requires an independent capture",
                    ));
                }
                self.progressive()?;
                self.progressive
                    .as_mut()
                    .expect("validated progressive scope")
                    .seed_retry(plan)?;
            }
            Event::SettleAcquisition { grant, terminal } => {
                self.require_recorded_grant(*grant)?;
                let state = self.progressive_mutation(recovering)?;
                state.validate_terminal(terminal, |key| {
                    self.accepted
                        .get(key)
                        .map(|entry| entry.receipt.evidence.size)
                })?;
                let summary = match terminal.outcome {
                    Coverage::Complete => Outcome::Complete,
                    Coverage::Partial(_) => {
                        Outcome::Partial("progressive acquisition deficiencies".into())
                    }
                    Coverage::Indeterminate(_) => {
                        Outcome::Indeterminate("progressive acquisition uncertainty".into())
                    }
                };
                let state = self
                    .progressive
                    .as_mut()
                    .expect("validated progressive scope");
                state.terminal = Some(terminal.clone());
                state.position.continuation = None;
                self.settlement = Some((
                    *grant,
                    Settlement {
                        watermark: self.watermark,
                        outcome: summary,
                    },
                ));
                self.active = None;
            }
            Event::Release { .. }
            | Event::ReleaseProgressive { .. }
            | Event::SnapshotProgressive { .. }
            | Event::PublishProgressiveSnapshot { .. } => unreachable!(),
        }
        Ok(())
    }

    fn recover(
        storage: &Storage,
        vault: &Vault,
        id: ScopeId,
        directory: File,
        has_head: bool,
    ) -> Result<Self> {
        let mut scope = Self::empty(id);
        let entries = names(&directory, MAX_RECORDS as usize + 64)?;
        let saved_head: Option<Head> = if has_head {
            let (head, _): (Head, _) = read_record(&storage.scopes, &head_name(id))?;
            if head.sequence == 0 {
                return Err(Error::msg("Invalid custody acknowledgement head"));
            }
            Some(head)
        } else {
            None
        };
        let acknowledged = saved_head.as_ref().map_or(0, |head| head.sequence);
        let mut matched_head = saved_head.is_none();
        for name in entries {
            if name.starts_with(".write-") {
                continue;
            }
            let sequence = scope.sequence + 1;
            if name != record_name(sequence)
                || sequence > MAX_RECORDS
                || sequence > acknowledged.saturating_add(1)
            {
                return Err(Error::msg(
                    "Custody journal has a gap or contradictory decision tail",
                ));
            }
            let (record, hash): (Record, _) = read_record(&directory, &name)?;
            if record.format != FORMAT
                || record.vault != storage.profile.vault()
                || record.scope != id
                || record.writer.0.is_nil()
                || record
                    .event
                    .grant()
                    .is_some_and(|grant| grant.incarnation != record.writer)
                || record.sequence != sequence
                || record.previous != scope.sha512
            {
                return Err(Error::msg("Custody journal record binding differs"));
            }
            scope.apply(&record.event, sequence, true)?;
            scope.sequence = sequence;
            if sequence == acknowledged {
                matched_head = saved_head.as_ref().is_some_and(|head| head.sha512 == hash);
            }
            scope.sha512 = Some(hash);
        }
        if !matched_head {
            return Err(Error::msg(
                "Custody acknowledgement head is missing or contradictory",
            ));
        }
        for (sequence, snapshot) in &scope.snapshots {
            if let Some(published) = &snapshot.published {
                scope.progressive_capture(Some(snapshot))?.verify(
                    vault,
                    id,
                    snapshot_id(id, *sequence),
                    published,
                )?;
            }
        }
        if let Some(released) = &scope.released {
            let (binding, capture, accepted, _) = scope.captured()?;
            released.verify(vault, id, &binding, &capture, &accepted)?;
        } else if let Some(released) = &scope.progressive_release {
            scope
                .progressive_capture(None)?
                .verify(vault, id, id, released)?;
        } else {
            for accepted in scope.accepted.values() {
                if storage.verify_prepared(accepted.prepared.id)? != accepted.prepared {
                    return Err(failure(
                        FailureKind::Integrity,
                        "Custody receipt does not match retained preparation",
                    ));
                }
            }
        }
        // Complete a surviving decision's durability before permitting any later effect.
        directory.sync_all()?;
        if scope.sequence > acknowledged {
            scope.save_head(
                storage,
                scope.sequence,
                scope.sha512.as_deref().expect("replayed decision"),
            )?;
        }
        Ok(scope)
    }

    fn save_head(&self, storage: &Storage, sequence: u64, hash: &str) -> Result<()> {
        install(
            &storage.scopes,
            &head_name(self.id),
            &Head {
                sequence,
                sha512: hash.into(),
            },
            Install::Replace,
        )?;
        Ok(())
    }
}

fn record_name(sequence: u64) -> String {
    format!("{sequence:020}.json")
}

fn head_name(id: ScopeId) -> String {
    format!("{id}.head.json")
}

pub(super) fn canonical_id(name: &str) -> Result<Uuid> {
    let id = Uuid::try_parse(name)?;
    if id.to_string() != name || id.is_nil() {
        return Err(Error::msg("Invalid custody directory identity"));
    }
    Ok(id)
}

pub(super) struct Journal {
    pub(super) incarnation: IncarnationId,
    pub(super) quarantined: BTreeMap<ScopeId, Failure>,
    pub(super) uncertain: bool,
    scopes: BTreeMap<ScopeId, Scope>,
    // Ephemeral, coalesced invalidations. Replay seeds all scopes in a new incarnation.
    changes: BTreeSet<(u64, ScopeId)>,
    revision: u64,
}

#[derive(Serialize)]
pub(super) struct Recovery {
    scopes: usize,
    records: u64,
    payload_bytes: u64,
    milliseconds: u128,
}

impl Journal {
    pub(super) fn changes(&self, cursor: Option<(IncarnationId, u64)>) -> serde_json::Value {
        let mut after = cursor
            .filter(|(id, _)| *id == self.incarnation)
            .map_or(0, |(_, n)| n);
        let mut rows = Vec::new();
        for &(revision, id) in self
            .changes
            .range((after.saturating_add(1), ScopeId(Uuid::nil()))..)
            .take(32)
        {
            after = revision;
            let scope = &self.scopes[&id];
            let terminal = scope.capture.is_some()
                || scope
                    .progressive
                    .as_ref()
                    .is_some_and(|p| p.terminal.is_some());
            let released = scope
                .released
                .as_ref()
                .or(scope.progressive_release.as_ref());
            let published = released.or_else(|| {
                scope
                    .snapshots
                    .values()
                    .rev()
                    .find_map(|s| s.published.as_ref())
            });
            rows.push(serde_json::json!({
                "scope":id, "accepted":scope.accepted.len(),
                "bytes":scope.accepted.values().map(|a| a.receipt.evidence.size).sum::<u64>(),
                "stopped":scope.stopped, "terminal":terminal,"released":released.is_some(),
                "published":published.map(|p| &p.item), "status":published.map(|p| &p.status),
                "resumable":scope.stopped && !terminal && scope.progressive.as_ref().is_some_and(|p| p.position.capture_basis.is_some()),
                "retry_missing":scope.progressive_release.is_some() && scope.retry_plan(id).is_ok()
            }));
        }
        serde_json::json!({"cursor":(self.incarnation, after),"rows":rows,"quarantined":self.quarantined.len()})
    }

    pub(super) fn filesystem_captures(
        &self,
        input: Uuid,
        after: Option<ScopeId>,
    ) -> Result<Vec<ScopeId>> {
        if !self.quarantined.is_empty() {
            return Err(failure(
                FailureKind::Integrity,
                "Unresolved custody scope may own Filesystem source claims",
            ));
        }
        use std::ops::Bound::{Excluded, Unbounded};
        Ok(self.scopes.range((after.map_or(Unbounded, Excluded), Unbounded)).filter_map(|(scope, state)| {
            matches!(&state.capture, Some(Capture::Filesystem { input_id, .. }) if *input_id == input)
                .then_some(*scope)
        }).take(128).collect())
    }

    pub(super) fn recovery(&self, elapsed: Duration) -> Recovery {
        Recovery {
            scopes: self.scopes.len(),
            records: self.scopes.values().map(|scope| scope.sequence).sum(),
            payload_bytes: self
                .scopes
                .values()
                .flat_map(|scope| scope.accepted.values())
                .map(|accepted| accepted.receipt.evidence.size)
                .sum(),
            milliseconds: elapsed.as_millis(),
        }
    }

    pub(super) fn recover(
        storage: &Storage,
        vault: &Vault,
        admission: super::storage::Admission,
    ) -> Result<Self> {
        let entries = names(
            &storage.scopes,
            2 * super::storage::MAX_RETAINED_SCOPES + 64,
        )?;
        if names(&storage.root, 64)?
            .iter()
            .any(|name| name == "incarnation.json")
        {
            let (previous, _): (Incarnation, _) = read_record(&storage.root, "incarnation.json")?;
            if previous.format != FORMAT
                || previous.vault != storage.profile.vault()
                || !storage
                    .profile
                    .owns_journal(admission, &previous.host, &previous.durability)
            {
                return Err(Error::msg(
                    "Custody writer host or durability profile differs from journal ownership",
                ));
            }
        } else if !entries.is_empty() {
            return Err(Error::msg("Custody journal lacks its writer identity"));
        }
        let mut journal = Self {
            incarnation: IncarnationId(Uuid::new_v4()),
            quarantined: BTreeMap::new(),
            uncertain: false,
            scopes: BTreeMap::new(),
            changes: BTreeSet::new(),
            revision: 0,
        };
        let mut scopes = BTreeMap::new();
        for name in entries {
            if name.starts_with(".write-") {
                continue;
            }
            if let Some(scope) = name.strip_suffix(".head.json") {
                scopes.insert(ScopeId(canonical_id(scope)?), true);
            } else {
                scopes.entry(ScopeId(canonical_id(&name)?)).or_insert(false);
            }
        }
        if scopes.len() > super::storage::MAX_RETAINED_SCOPES {
            return Err(Error::msg("Custody scope limit exceeded"));
        }
        for (id, has_head) in scopes {
            match directory(&storage.scopes, &id.to_string(), false, true)
                .and_then(|dir| Scope::recover(storage, vault, id, dir, has_head))
            {
                Ok(mut scope) => {
                    journal.revision += 1;
                    scope.revision = journal.revision;
                    journal.changes.insert((scope.revision, id));
                    journal.scopes.insert(id, scope);
                }
                Err(error) => {
                    journal.quarantined.insert(
                        id,
                        Failure {
                            kind: FailureKind::Integrity,
                            detail: error.to_string(),
                        },
                    );
                }
            }
        }
        publication_boundary("custody-startup-before-invalidation");
        install(
            &storage.root,
            "incarnation.json",
            &Incarnation {
                format: FORMAT,
                vault: storage.profile.vault().into(),
                host: storage.profile.writer_identity(admission),
                durability: admission.durability().into(),
                id: journal.incarnation,
            },
            Install::Replace,
        )?;
        publication_boundary("custody-startup-invalidated");
        Ok(journal)
    }

    pub(super) fn require_healthy(&self) -> Result<()> {
        if self.uncertain {
            return Err(failure(
                FailureKind::Uncertain,
                "Custody outcome uncertain; restart and reconcile before further operations",
            ));
        }
        Ok(())
    }

    fn check_scope(&self, id: ScopeId) -> Result<()> {
        if id.0.is_nil() {
            return Err(failure(
                FailureKind::Invalid,
                "Missing custody scope identity",
            ));
        }
        if let Some(reason) = self.quarantined.get(&id) {
            return Err(failure(
                FailureKind::Integrity,
                format!("Custody scope quarantined: {reason}"),
            ));
        }
        Ok(())
    }

    pub(super) fn scope(&self, id: ScopeId) -> Result<&Scope> {
        self.check_scope(id)?;
        self.scopes
            .get(&id)
            .ok_or_else(|| failure(FailureKind::UnknownScope, "Unknown custody scope"))
    }

    pub(super) fn open_scope(&mut self, storage: &Storage, id: ScopeId) -> Result<&Scope> {
        self.check_scope(id)?;
        if !self.scopes.contains_key(&id) {
            if self.scopes.len() + self.quarantined.len() >= storage.limits.retained_scopes {
                return Err(failure(
                    FailureKind::Capacity,
                    "Custody scope limit exceeded",
                ));
            }
            let name = id.to_string();
            rustix::fs::mkdirat(&storage.scopes, name.as_str(), Mode::RWXU)?;
            if let Err(error) = storage.scopes.sync_all() {
                self.uncertain = true;
                return Err(failure(
                    FailureKind::Uncertain,
                    format!("Custody scope creation uncertain: {error}"),
                ));
            }
            self.scopes.insert(id, Scope::empty(id));
        }
        self.scope(id)
    }

    pub(super) fn commit(&mut self, storage: &Storage, id: ScopeId, event: Event) -> Result<()> {
        self.check_scope(id)?;
        let scope = self
            .scopes
            .get_mut(&id)
            .ok_or_else(|| failure(FailureKind::UnknownScope, "Unknown custody scope"))?;
        let lease = match &event {
            Event::Activate { lease_ms, .. } | Event::Renew { lease_ms, .. } => {
                Some(deadline(*lease_ms)?)
            }
            _ => None,
        };
        let sequence = scope.sequence + 1;
        if sequence > MAX_RECORDS {
            return Err(failure(
                FailureKind::Capacity,
                "Custody decision limit exceeded",
            ));
        }
        let directory = directory(&storage.scopes, &id.to_string(), false, true)?;
        // Apply only in memory first. If either persistence barrier fails, no
        // reader or mutator may use this in-memory state ahead of recovery.
        scope.apply(&event, sequence, false)?;
        let record = Record {
            format: FORMAT,
            vault: storage.profile.vault().into(),
            scope: id,
            writer: self.incarnation,
            sequence,
            previous: scope.sha512.clone(),
            event,
        };
        let mode = if matches!(record.event, Event::Accept { .. }) {
            Install::Accept
        } else {
            Install::Append
        };
        let saved = install(&directory, &record_name(sequence), &record, mode).and_then(|hash| {
            scope.save_head(storage, sequence, &hash)?;
            Ok(hash)
        });
        match saved {
            Ok(hash) => {
                scope.sequence = sequence;
                scope.sha512 = Some(hash);
                if !matches!(record.event, Event::Renew { .. }) {
                    self.changes.remove(&(scope.revision, id));
                    self.revision += 1;
                    scope.revision = self.revision;
                    self.changes.insert((scope.revision, id));
                }
                if let Some(lease) = lease {
                    scope.deadline = Some(lease);
                }
                Ok(())
            }
            Err(error) => {
                self.uncertain = true;
                Err(failure(
                    FailureKind::Uncertain,
                    format!("Custody outcome uncertain; restart and reconcile: {error}"),
                ))
            }
        }
    }

    pub(super) fn cleanup(&self) -> Result<Cleanup> {
        self.require_healthy()?;
        if !self.quarantined.is_empty() {
            return Err(failure(
                FailureKind::Integrity,
                "Custody cleanup requires every accepted prefix to be known",
            ));
        }
        let retained = self
            .scopes
            .values()
            .flat_map(|scope| scope.accepted.values().map(|accepted| accepted.prepared.id))
            .collect();
        let grants = self
            .scopes
            .iter()
            .map(|(id, scope)| (*id, scope.live(self.incarnation)))
            .collect();
        Ok(Cleanup { retained, grants })
    }
}

pub(super) struct Cleanup {
    retained: BTreeSet<PreparationId>,
    grants: BTreeMap<ScopeId, Option<Grant>>,
}

impl Cleanup {
    // The caller holds the exclusive preparation lock through this scan.
    // No later decision can take custody of any payload while we collect.
    pub(super) fn collect(self, storage: &Storage) -> Result<usize> {
        let mut removable = Vec::new();
        for name in entries(&storage.prepared)? {
            if removable.len() == COLLECTION_BATCH {
                break;
            }
            let name = name?;
            if let Some(suffix) = name
                .strip_prefix(".partial-")
                .or_else(|| name.strip_prefix(".discard-"))
            {
                if !self
                    .retained
                    .contains(&PreparationId(canonical_id(suffix)?))
                {
                    removable.push(name);
                }
                continue;
            }
            let id = PreparationId(canonical_id(&name)?);
            if self.retained.contains(&id) {
                continue;
            }
            let (_, prepared) = storage.prepared_record(id)?;
            let live = self
                .grants
                .get(&prepared.request.scope)
                .ok_or_else(|| Error::msg("Preparation belongs to an unknown custody scope"))?;
            if *live != Some(prepared.request.grant) {
                removable.push(name);
            }
        }
        for name in &removable {
            storage.remove_preparation(name)?;
        }
        Ok(removable.len())
    }
}
