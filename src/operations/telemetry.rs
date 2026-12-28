//! Process-local Operations observations. No telemetry is on the authority path.

mod linux;

use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use laravel::Result;
use serde::Serialize;
use tracing::Instrument;

pub use super::capacity::{Bundle, CapacityAdjustment, CapacityReason, CapacityStatus};
use super::models::AttemptOutcome;
pub use linux::{
    ByteRate, CgroupResources, Pressure, ResourceSampler, Resources, Storage, VisibleLimit,
};

#[derive(Debug, Clone, Copy, Ord, PartialOrd, Eq, PartialEq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Workload {
    FilesystemDiscovery,
    ExternalDiscovery,
    FilesystemAcquisition,
    ExternalAcquisition,
    Fixity,
    Broadcast,
    CustodyProof,
    Other,
}

impl Workload {
    pub(super) const ORDINARY: [(Self, &'static str); 6] = [
        (Self::FilesystemDiscovery, crate::integration::DISCOVERY),
        (
            Self::ExternalDiscovery,
            crate::integration::EXTERNAL_DISCOVERY,
        ),
        (Self::FilesystemAcquisition, crate::integration::ACQUISITION),
        (
            Self::ExternalAcquisition,
            crate::integration::EXTERNAL_ACQUISITION,
        ),
        (Self::Fixity, crate::console::VERIFY_OBJECT),
        (Self::Broadcast, crate::integration::BROADCAST),
    ];

    pub(crate) fn for_job(job: &str) -> Self {
        if job == super::custody::JOB {
            return Self::CustodyProof;
        }
        Self::ORDINARY
            .into_iter()
            .find(|(_, name)| *name == job)
            .map_or(Self::Other, |(workload, _)| workload)
    }
}

#[derive(Debug, Clone, Copy, Ord, PartialOrd, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Activity {
    Claim,
    SchedulingProbe,
    Renew,
    Cancel,
    DatabaseCheckout,
    CustodyControl,
    CustodyStatus,
    CustodyActivate,
    CustodyRenew,
    CustodyPrepareDecision,
    CustodyPrepare,
    CustodyAccept,
    CustodyPublish,
    PreservationPublication,
    PluginAdmission,
    PluginTeardown,
    ExternalAcquire,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Disposition {
    Accepted,
    NoWork,
    Busy,
    Capacity,
    NotConfigured,
    Deferred,
    ProviderWait,
    Failed,
    Cancelled,
    Paused,
    AlreadyProjected,
    Unconfirmed,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct Timing {
    pub elapsed_micros: u64,
    pub disposition: Disposition,
    #[serde(skip)]
    at: Instant,
}

#[derive(Debug, Default, Clone, Copy, Serialize)]
pub struct WorkloadTotals {
    pub active: u64,
    pub finished: u64,
    pub succeeded: u64,
    pub last: Option<Timing>,
}

#[derive(Debug, Clone, Copy, Ord, PartialOrd, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AcquisitionPhase {
    ExternalStaging,
    FilesystemPreparation,
    ExternalPreparation,
}

#[derive(Debug, Clone, Copy, Ord, PartialOrd, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AcquisitionProgress {
    BytesReceived,
    BytesVerified,
    ComponentsAccepted,
    ComponentsPublished,
    ItemsPreserved,
}

impl AcquisitionPhase {
    pub(super) fn workload(self) -> Workload {
        match self {
            Self::FilesystemPreparation => Workload::FilesystemAcquisition,
            Self::ExternalStaging | Self::ExternalPreparation => Workload::ExternalAcquisition,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct LiveSnapshot {
    pub observed_at: jiff::Timestamp,
    /// Process-lifetime counters; difference successive samples to calculate throughput.
    pub workloads: BTreeMap<Workload, WorkloadTotals>,
    /// Most recent completed measurement of each activity; absent until observed.
    pub activities: BTreeMap<Activity, Timing>,
    pub acquisition_bytes: BTreeMap<AcquisitionPhase, u64>,
    pub(crate) acquisition_progress: BTreeMap<AcquisitionProgress, u64>,
    pub capacity: Option<CapacityStatus>,
}

#[derive(Debug, Serialize)]
pub struct ResourceSample {
    pub operations: LiveSnapshot,
    pub resources: Resources,
    /// Confirmed successes per workload since the preceding sample in this process.
    pub successes_per_second: Option<BTreeMap<Workload, f64>>,
}

// Work IDs stay out of metric labels. Retain only a short, process-local
// diagnostic window; these transfer counts are not custody receipts.
tokio::task_local! { static ASSIGNMENT: super::AssignmentId; }
static REVISION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub(crate) fn changed() {
    REVISION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}
pub(crate) fn revision() -> u64 {
    REVISION.load(std::sync::atomic::Ordering::Relaxed)
}
pub(crate) async fn track<T>(id: super::AssignmentId, work: impl Future<Output = T>) -> T {
    changed();
    let result = ASSIGNMENT.scope(id, work).await;
    changed();
    result
}
pub(crate) fn transferred(id: super::AssignmentId) -> Option<u64> {
    local()
        .transfers
        .iter()
        .find(|(key, _)| *key == id)
        .map(|(_, n)| *n)
}

const HISTORY_SAMPLES: usize = 60;
static LOCAL: LazyLock<Mutex<State>> = LazyLock::new(|| Mutex::new(State::default()));

#[derive(Default)]
struct State {
    workloads: BTreeMap<Workload, WorkloadTotals>,
    activities: BTreeMap<Activity, Timing>,
    acquisition_bytes: BTreeMap<AcquisitionPhase, u64>,
    acquisition_progress: BTreeMap<AcquisitionProgress, u64>,
    transfers: VecDeque<(super::AssignmentId, u64)>,
    history: VecDeque<Arc<ResourceSample>>,
    last_sample_at: Option<Instant>,
    capacity: Option<CapacityStatus>,
}

fn local() -> std::sync::MutexGuard<'static, State> {
    LOCAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl State {
    fn snapshot(&self) -> LiveSnapshot {
        LiveSnapshot {
            observed_at: jiff::Timestamp::now(),
            workloads: self.workloads.clone(),
            activities: self.activities.clone(),
            acquisition_bytes: self.acquisition_bytes.clone(),
            acquisition_progress: self.acquisition_progress.clone(),
            capacity: self.capacity.clone(),
        }
    }

    fn record(&mut self, resources: Resources) -> Arc<ResourceSample> {
        let now = Instant::now();
        let previous = self.history.back().zip(self.last_sample_at.replace(now));
        let successes_per_second = previous.and_then(|(sample, at)| {
            let seconds = now.duration_since(at).as_secs_f64();
            if seconds == 0.0 {
                return None;
            }
            Some(
                self.workloads
                    .iter()
                    .map(|(&workload, totals)| {
                        let prior = sample
                            .operations
                            .workloads
                            .get(&workload)
                            .map_or(0, |work| work.succeeded);
                        (workload, (totals.succeeded - prior) as f64 / seconds)
                    })
                    .collect(),
            )
        });
        let sample = Arc::new(ResourceSample {
            operations: self.snapshot(),
            resources,
            successes_per_second,
        });
        if self.history.len() == HISTORY_SAMPLES {
            self.history.pop_front();
        }
        self.history.push_back(sample.clone());
        sample
    }
}

/// Current counters for the Operations process calling this function.
pub fn snapshot() -> LiveSnapshot {
    local().snapshot()
}

pub(crate) fn acquisition_bytes(phase: AcquisitionPhase, bytes: u64) {
    if bytes != 0 {
        let mut state = local();
        if !matches!(phase, AcquisitionPhase::ExternalPreparation) {
            let _ = ASSIGNMENT.try_with(|id| {
                if let Some((_, n)) = state.transfers.iter_mut().find(|(key, _)| key == id) {
                    *n = n.saturating_add(bytes);
                } else {
                    if state.transfers.len() >= 256 {
                        state.transfers.pop_front();
                    }
                    state.transfers.push_back((*id, bytes));
                }
            });
        }
        let count = state.acquisition_bytes.entry(phase).or_default();
        *count = count.saturating_add(bytes);
    }
}

pub(crate) fn acquisition_progress(progress: AcquisitionProgress, increase: u64) {
    if increase != 0 {
        let mut state = local();
        let total = state.acquisition_progress.entry(progress).or_default();
        *total = total.saturating_add(increase);
        tracing::debug!(?progress, increase, "Progressive acquisition progress");
    }
}
/// Publish a local observation after sampling. The exporter and reader do not drive sampling.
pub fn record_resources(resources: Resources) -> Arc<ResourceSample> {
    local().record(resources)
}

/// A bounded process-local history. The reader can resynchronize after missing an update.
pub fn history() -> Vec<Arc<ResourceSample>> {
    local().history.iter().cloned().collect()
}

pub(super) fn capacity(mut status: CapacityStatus) {
    let changed = {
        let mut state = local();
        let previous = state.capacity.as_ref();
        let changed = previous.is_none_or(|prior| prior.target != status.target);
        status.latest_adjustment = if changed {
            Some(CapacityAdjustment {
                observed_at: jiff::Timestamp::now(),
                previous: previous.map(|prior| prior.target),
                target: status.target,
                reason: status.reason,
            })
        } else {
            previous.and_then(|prior| prior.latest_adjustment)
        };
        state.capacity = Some(status.clone());
        changed
    };
    if changed {
        let span = tracing::info_span!(
            parent: None,
            "operations.capacity.adjustment",
            target_concurrency = status.target,
            active_attempts = status.active,
            reason = ?status.reason,
        );
        span.in_scope(|| {
            tracing::info!(
                target_concurrency = status.target,
                active_attempts = status.active,
                reason = ?status.reason,
                "Operations capacity adjusted"
            )
        });
    }
}

pub(super) fn recent_slow(activity: Activity, age: Duration, limit: Duration) -> bool {
    local().activities.get(&activity).is_some_and(|timing| {
        timing.at.elapsed() <= age && timing.elapsed_micros as u128 > limit.as_micros()
    })
}

fn timing(start: Instant, disposition: Disposition) -> Timing {
    Timing {
        elapsed_micros: start.elapsed().as_micros() as u64,
        disposition,
        at: Instant::now(),
    }
}

fn record(span: &tracing::Span, timing: Timing) {
    span.record("elapsed_micros", timing.elapsed_micros);
    span.record("disposition", tracing::field::debug(timing.disposition));
}

pub(crate) async fn measure<T>(
    activity: Activity,
    future: impl Future<Output = Result<T>>,
    classify: impl FnOnce(&Result<T>) -> Disposition,
) -> Result<T> {
    let span = activity_span(activity);
    let start = Instant::now();
    let result = future.instrument(span.clone()).await;
    record_activity(activity, &span, timing(start, classify(&result)));
    result
}

pub(crate) fn measure_blocking<T>(
    activity: Activity,
    work: impl FnOnce() -> Result<T>,
    classify: impl FnOnce(&Result<T>) -> Disposition,
) -> Result<T> {
    let span = activity_span(activity);
    let start = Instant::now();
    let result = span.in_scope(work);
    record_activity(activity, &span, timing(start, classify(&result)));
    result
}

fn activity_span(activity: Activity) -> tracing::Span {
    tracing::debug_span!(
        "operations.activity",
        activity = ?activity,
        elapsed_micros = tracing::field::Empty,
        disposition = tracing::field::Empty,
    )
}

fn record_activity(activity: Activity, span: &tracing::Span, measurement: Timing) {
    local().activities.insert(activity, measurement);
    record(span, measurement);
}

pub(crate) async fn checkout() -> Result<()> {
    let laravel::db::AnyConnection::Postgres(connection) = laravel::db::default_connection()?
    else {
        return Err(laravel::Error::msg("Operations requires PostgreSQL"));
    };
    let lease = connection.acquire().await?;
    drop(lease);
    Ok(())
}

pub(crate) fn classify<T>(result: &Result<T>) -> Disposition {
    if result.is_ok() {
        Disposition::Accepted
    } else {
        Disposition::Failed
    }
}

pub(crate) async fn run_attempt(
    workload: Workload,
    execution: impl Future<Output = Result<Option<AttemptOutcome>>>,
) -> Result<()> {
    let span = tracing::info_span!(
        parent: None,
        "operations.attempt",
        workload = ?workload,
        elapsed_micros = tracing::field::Empty,
        disposition = tracing::field::Empty,
    );
    let mut active = Active::begin(workload);
    let result = execution.instrument(span.clone()).await;
    active.outcome = result.as_ref().ok().copied().flatten();
    let disposition = match active.outcome {
        Some(AttemptOutcome::Succeeded) => Disposition::Accepted,
        Some(AttemptOutcome::Failed) => Disposition::Failed,
        Some(AttemptOutcome::Deferred) => Disposition::Deferred,
        Some(AttemptOutcome::ProviderWait) => Disposition::ProviderWait,
        Some(AttemptOutcome::Paused) => Disposition::Paused,
        Some(AttemptOutcome::Cancelled) => Disposition::Cancelled,
        None if result.is_ok() => Disposition::AlreadyProjected,
        Some(AttemptOutcome::Interrupted) | None => Disposition::Unconfirmed,
    };
    let measurement = timing(active.started, disposition);
    active.measurement = Some(measurement);
    record(&span, measurement);
    result.map(|_| ())
}

struct Active {
    workload: Workload,
    started: Instant,
    outcome: Option<AttemptOutcome>,
    measurement: Option<Timing>,
}

impl Active {
    fn begin(workload: Workload) -> Self {
        local().workloads.entry(workload).or_default().active += 1;
        Self {
            workload,
            started: Instant::now(),
            outcome: None,
            measurement: None,
        }
    }
}

impl Drop for Active {
    fn drop(&mut self) {
        let measurement = self
            .measurement
            .unwrap_or_else(|| timing(self.started, Disposition::Unconfirmed));
        let mut state = local();
        let work = state.workloads.entry(self.workload).or_default();
        work.active -= 1;
        work.finished += u64::from(self.outcome.is_some());
        work.succeeded += u64::from(self.outcome == Some(AttemptOutcome::Succeeded));
        work.last = Some(measurement);
    }
}

pub(crate) async fn observe_resources(
    vault: Option<std::path::PathBuf>,
) -> Result<Arc<ResourceSample>> {
    let (mut sampler, vault) = laravel::task::spawn_blocking(move || {
        let mut sampler = ResourceSampler::default();
        sampler.observe(None);
        (sampler, vault)
    })
    .await?;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let resources =
        laravel::task::spawn_blocking(move || sampler.observe(vault.as_deref())).await?;
    Ok(record_resources(resources))
}

pub(crate) async fn sample_while_watching(
    vault: Option<std::path::PathBuf>,
) -> std::convert::Infallible {
    let mut sampler = ResourceSampler::default();
    let mut timer = tokio::time::interval(Duration::from_secs(5));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        timer.tick().await;
        let vault = vault.clone();
        match laravel::task::spawn_blocking(move || {
            let resources = sampler.observe(vault.as_deref());
            (sampler, resources)
        })
        .await
        {
            Ok((returned, resources)) => {
                sampler = returned;
                record_resources(resources);
            }
            Err(_) => sampler = ResourceSampler::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_keeps_only_the_latest_samples() {
        let mut state = State::default();
        for count in 0..=HISTORY_SAMPLES {
            state
                .workloads
                .entry(Workload::Fixity)
                .or_default()
                .succeeded = count as u64;
            state.record(Resources::default());
        }
        assert_eq!(state.history.len(), HISTORY_SAMPLES);
        assert_eq!(
            state.history[0].operations.workloads[&Workload::Fixity].succeeded,
            1
        );
        assert_eq!(
            state.snapshot().workloads[&Workload::Fixity].succeeded,
            HISTORY_SAMPLES as u64
        );
    }

    #[tokio::test]
    async fn only_confirmed_successes_contribute_to_throughput() {
        let workload = Workload::Other;
        run_attempt(workload, async {
            assert_eq!(snapshot().workloads[&workload].active, 1);
            Ok(Some(AttemptOutcome::Succeeded))
        })
        .await
        .unwrap();
        run_attempt(workload, async { Ok(None) }).await.unwrap();
        assert!(
            run_attempt(workload, async { Err(laravel::Error::msg("interrupted")) })
                .await
                .is_err()
        );
        let totals = snapshot().workloads[&workload];
        assert_eq!(
            (totals.active, totals.succeeded, totals.finished),
            (0, 1, 1)
        );
        assert_eq!(totals.last.unwrap().disposition, Disposition::Unconfirmed);
    }
}
