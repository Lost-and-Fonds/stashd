use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use laravel::{Error, Result, db, task};
use tokio::task::JoinSet;

use super::capacity::{Bundle, CapacityReason as Reason, Policy, Pool};
use super::execution::{Claim, ClaimLane, claim_reserved, next_workload};
use super::models::JobType;
use super::operating_points::OperatingPoints;
use super::telemetry::{
    self, AcquisitionPhase, Activity, Disposition, ResourceSampler, Resources, Workload,
};
use super::{ATTEMPT_LEASE, AssignmentId, Attempt, WorkerId};
use crate::plugins::{CapacityBusy, CapacityConfig};

const WINDOW: Duration = Duration::from_secs(2);
const DEDICATED_WINDOW: Duration = Duration::from_secs(1);
const IDLE_POLL: Duration = Duration::from_millis(250);
const QUIET_POLL: Duration = Duration::from_secs(1);
const QUIET_SAMPLE: Duration = Duration::from_secs(10);
const MAX_BYPASSES: u8 = 3;

pub(crate) struct Settings {
    pub worker: WorkerId,
    pub limit: u32,
    pub watch: bool,
    pub fixed: Option<u32>,
    pub vault: PathBuf,
}

pub(crate) async fn run<F, Run>(
    settings: Settings,
    stopping: &AtomicBool,
    execute: F,
    mut report: impl FnMut(AssignmentId),
) -> Result<()>
where
    F: Fn(Attempt) -> Run,
    Run: Future<Output = Result<()>> + Send + 'static,
{
    let context = laravel::context::Context::current()
        .ok_or_else(|| Error::msg("Operations supervisor requires the application context"))?;
    let policy = laravel::config().section::<Policy>().clone();
    let plugins = laravel::config().section::<CapacityConfig>().clone();
    let database = db::default_connection()?.configuration().max_connections;
    policy.validate(settings.fixed, database)?;
    let external = plugins.configured();
    let pool = Pool::default();
    while !stopping.load(Ordering::Relaxed) {
        let plugins = plugins.clone();
        match task::spawn_blocking(move || plugins.has_survivors()).await? {
            Ok(false) => break,
            Ok(true) => {}
            Err(error) if error.downcast_ref::<CapacityBusy>().is_some() => {}
            Err(error) => return Err(error),
        }
        telemetry::capacity(pool.status(
            0,
            Bundle::default(),
            external,
            Reason::ExternalReconciliation,
        ));
        if !settings.watch {
            return Err(Error::msg(
                "Waiting for physical plugin capacity reconciliation",
            ));
        }
        tokio::time::sleep(IDLE_POLL).await;
    }

    let mut tasks = JoinSet::new();
    let mut error = None;
    let mut launched = 0;
    let mut next_claim = Instant::now();
    let mut next_sample = Instant::now();
    let mut sampler = ResourceSampler::default();
    let mut governor = Governor::new(settings.fixed, policy.maximum());
    let mut budget = Bundle::default();
    let mut inhibit = Some(Reason::Starting);
    let mut reason = Reason::Starting;
    let mut held_turn = None;
    let mut bypasses = 0;
    let mut excluded = Vec::new();
    let mut reached_target = false;
    let mut progress = Progress::new();
    let mut idle = settings.fixed.is_none();
    let mut waking = None;
    let hint_directory = policy
        .hint_directory
        .clone()
        .filter(|_| settings.fixed.is_none());
    let mut saved = if let Some(directory) = hint_directory.clone() {
        match task::spawn_blocking(move || OperatingPoints::read(&directory)).await {
            Ok(Ok(hint)) => hint,
            _ => {
                tracing::warn!("Ignoring unreadable Operations hint");
                None
            }
        }
    } else {
        None
    };
    let mut static_budget = None;
    if idle {
        governor.target = 0;
    }

    loop {
        while let Some(result) = tasks.try_join_next() {
            match result {
                Ok(Ok(assignment)) => report(assignment),
                Ok(Err(failure)) => {
                    error.get_or_insert(failure);
                }
                Err(failure) => {
                    error.get_or_insert(failure.into());
                }
            }
            next_claim = Instant::now();
        }
        let draining =
            error.is_some() || stopping.load(Ordering::Relaxed) || launched == settings.limit;
        if draining {
            let drain_reason = || {
                if pool.quarantined() {
                    Reason::ExternalReconciliation
                } else {
                    Reason::Draining
                }
            };
            telemetry::capacity(pool.status(0, budget, external, drain_reason()));
            // Do not drop the JoinSet until every started Attempt has torn down.
            while let Some(result) = tasks.join_next().await {
                match result {
                    Ok(Ok(assignment)) => report(assignment),
                    Ok(Err(failure)) => {
                        error.get_or_insert(failure);
                    }
                    Err(failure) => {
                        error.get_or_insert(failure.into());
                    }
                }
            }
            telemetry::capacity(pool.status(0, budget, external, drain_reason()));
            if error.is_none()
                && governor.hint_changed
                && let (Some(directory), Some(envelope)) = (hint_directory, static_budget)
            {
                let hint = OperatingPoints::new(envelope, governor.retained);
                if !matches!(
                    task::spawn_blocking(move || hint.save(&directory)).await,
                    Ok(Ok(()))
                ) {
                    tracing::warn!("Could not save Operations hint");
                }
            }
            return error.map_or(Ok(()), Err);
        }
        if idle && Instant::now() >= next_claim {
            match tokio::time::timeout(
                Duration::from_millis(policy.responsiveness_ms),
                next_workload(ClaimLane::Ordinary(&excluded), None),
            )
            .await
            {
                Ok(Ok(Some(workload))) => {
                    waking = Some(workload);
                    idle = false;
                    next_sample = Instant::now();
                }
                Ok(Ok(None)) if !settings.watch => return Ok(()),
                Err(failure) if !settings.watch => return Err(failure.into()),
                Ok(Ok(None)) | Err(_) => next_claim = Instant::now() + QUIET_POLL,
                Ok(Err(failure)) => {
                    error = Some(failure);
                    continue;
                }
            }
        }
        if idle && Instant::now() < next_sample {
            tokio::time::sleep(
                next_sample
                    .min(next_claim)
                    .saturating_duration_since(Instant::now()),
            )
            .await;
            continue;
        }
        if Instant::now() >= next_sample {
            let sampled = sample(sampler, &settings.vault).await;
            let resources;
            match sampled {
                Ok((returned, measured)) => {
                    sampler = returned;
                    resources = measured;
                }
                Err(failure) => {
                    error = Some(failure);
                    sampler = ResourceSampler::default();
                    continue;
                }
            }
            let ceiling = policy.budget(&resources, database);
            if static_budget != Some(ceiling) {
                governor.hint_changed |= !governor.retained.is_empty();
                governor.retained = saved
                    .take()
                    .filter(|hint| hint.envelope == ceiling)
                    .map_or_else(Default::default, |hint| hint.targets);
                static_budget = Some(ceiling);
            }
            let mut constraints = std::collections::BTreeMap::new();
            excluded.clear();
            for (workload, job) in Workload::ORDINARY {
                let missing_containment = !external
                    && matches!(
                        workload,
                        Workload::ExternalDiscovery | Workload::ExternalAcquisition
                    );
                if let Some(reason) = missing_containment
                    .then_some(Reason::External)
                    .or_else(|| ceiling.single_constraint(workload))
                {
                    constraints.insert(workload, reason);
                    excluded.push(JobType(job.into()));
                }
            }
            pool.exclude(constraints);
            let lane = ClaimLane::Ordinary(&excluded);
            budget = policy.observed_budget(ceiling, &resources, pool.reserved_memory());
            inhibit = policy.stop(&resources);
            let rate = progress.window(governor.trial.as_ref().map(|trial| trial.before));
            let dedicated = settings.fixed.is_none() && policy.dedicated_envelope(&resources);
            let window = if dedicated { DEDICATED_WINDOW } else { WINDOW };
            if let Some(workload) = waking.take() {
                let healthy = inhibit.is_none()
                    && policy.pressure(&resources).is_none()
                    && !telemetry::recent_slow(
                        Activity::Claim,
                        WINDOW * 2,
                        Duration::from_millis(policy.responsiveness_ms),
                    );
                reason = governor.begin_burst(dedicated && healthy, workload, budget);
            } else if idle {
                reason = Reason::NoEligibleWork;
            } else if settings.fixed.is_none() {
                let limit = Duration::from_millis(policy.responsiveness_ms);
                let full = reached_target || tasks.len() >= governor.target as usize;
                let probe = if full || governor.target > 1 {
                    Some(
                        telemetry::measure(
                            Activity::SchedulingProbe,
                            async {
                                tokio::time::timeout(limit, async {
                                    let waiting = next_workload(lane, None).await?;
                                    if let Some((current, preferred)) = rate.zip(waiting)
                                        && governor.target == 1
                                        && budget
                                            .pair_constraint(current.workload, preferred)
                                            .is_some()
                                    {
                                        let fitting = Workload::ORDINARY
                                            .into_iter()
                                            .filter(|(work, _)| {
                                                budget
                                                    .pair_constraint(current.workload, *work)
                                                    .is_none()
                                            })
                                            .map(|(_, job)| JobType(job.into()))
                                            .collect::<Vec<_>>();
                                        if !fitting.is_empty()
                                            && let Some(other) =
                                                next_workload(lane, Some(&fitting)).await?
                                        {
                                            return Ok(Some(other));
                                        }
                                    }
                                    Ok(waiting)
                                })
                                .await?
                            },
                            |result| match result {
                                Ok(Some(_)) => Disposition::Accepted,
                                Ok(None) => Disposition::NoWork,
                                Err(_) => Disposition::Unconfirmed,
                            },
                        )
                        .await,
                    )
                } else {
                    None
                };
                let waiting = match &probe {
                    Some(Ok(workload)) => *workload,
                    _ => None,
                };
                let ready = waiting.is_some();
                let no_backlog = matches!(probe, Some(Ok(None))) && tasks.is_empty();
                let pair_constraint = if governor.target == 1 {
                    rate.zip(waiting).and_then(|(current, waiting)| {
                        budget.pair_constraint(current.workload, waiting)
                    })
                } else {
                    None
                };
                let slow = probe.is_some_and(|result| result.is_err())
                    || [Activity::Claim, Activity::Renew, Activity::CustodyRenew]
                        .into_iter()
                        .any(|activity| telemetry::recent_slow(activity, window * 2, limit));
                let pressure = inhibit
                    .or_else(|| policy.pressure(&resources))
                    .or(slow.then_some(Reason::ControlLatency));
                governor.dedicated = dedicated;
                reason = governor.observe(
                    ready,
                    no_backlog,
                    full && pair_constraint.is_none(),
                    pressure,
                    policy.can_grow(&resources),
                    rate,
                );
                if let Some(constraint) = pair_constraint
                    && reason == Reason::Target
                {
                    reason = constraint;
                }
            } else {
                reason = Reason::Fixed;
            }
            reached_target = false;
            telemetry::capacity(pool.status(
                governor.target,
                budget,
                external,
                inhibit.unwrap_or(reason),
            ));
            telemetry::record_resources(resources);
            next_sample = Instant::now() + if idle { QUIET_SAMPLE } else { window };
            // Recheck SIGTERM and completed tasks before starting a durable claim.
            continue;
        }

        if inhibit.is_none()
            && Instant::now() >= next_claim
            && tasks.len() < governor.target as usize
        {
            let claim = claim_reserved(
                settings.worker,
                ATTEMPT_LEASE,
                ClaimLane::Ordinary(&excluded),
                held_turn,
                || {
                    if bypasses < MAX_BYPASSES {
                        pool.fitting_jobs(budget)
                    } else {
                        Vec::new()
                    }
                },
                |job| pool.reserve(Workload::for_job(job), budget, governor.target),
            )
            .await;
            match claim {
                Ok(Claim::Leased(attempt, permit, bypass)) => {
                    held_turn = bypass;
                    bypasses = if bypass.is_some() { bypasses + 1 } else { 0 };
                    if bypass.is_some() {
                        reason = Reason::ComplementaryAdmission;
                    }
                    launched += 1;
                    let assignment = attempt.assignment();
                    let work = execute(attempt);
                    tasks.spawn(
                        context
                            .clone()
                            .scope(async move { permit.run(work).await.map(|()| assignment) }),
                    );
                    reached_target |= tasks.len() == governor.target as usize;
                    telemetry::capacity(pool.status(governor.target, budget, external, reason));
                    continue;
                }
                Ok(Claim::Empty) => {
                    held_turn = None;
                    bypasses = 0;
                    if tasks.is_empty() && !settings.watch {
                        return Ok(());
                    }
                    if tasks.is_empty() && settings.fixed.is_none() {
                        idle = true;
                        governor.target = 0;
                        next_sample = Instant::now() + QUIET_SAMPLE;
                    }
                    reason = Reason::NoEligibleWork;
                }
                Ok(Claim::Blocked {
                    routine_turn,
                    reason: blocked,
                }) => {
                    held_turn = Some(routine_turn);
                    if tasks.is_empty() && !settings.watch {
                        return Err(Error::msg(format!(
                            "Next Operations Attempt exceeds capacity: {blocked:?}"
                        )));
                    }
                    reason = if bypasses >= MAX_BYPASSES {
                        Reason::PriorityDrain
                    } else {
                        blocked
                    };
                }
                Err(failure) => {
                    error = Some(failure);
                    continue;
                }
            }
            next_claim = Instant::now() + if idle { QUIET_POLL } else { IDLE_POLL };
            telemetry::capacity(pool.status(governor.target, budget, external, reason));
        }
        if !settings.watch && inhibit.is_some() && tasks.is_empty() {
            return Err(Error::msg("Operations resource floor prevents admission"));
        }

        let retry = if inhibit.is_some() || tasks.len() >= governor.target as usize {
            next_sample
        } else {
            next_sample.min(next_claim)
        };
        tokio::select! {
            Some(result) = tasks.join_next(), if !tasks.is_empty() => {
                match result {
                    Ok(Ok(assignment)) => report(assignment),
                    Ok(Err(failure)) => { error.get_or_insert(failure); }
                    Err(failure) => { error.get_or_insert(failure.into()); }
                }
                telemetry::capacity(pool.status(governor.target, budget, external, reason));
                next_claim = Instant::now();
            }
            _ = tokio::time::sleep(retry.saturating_duration_since(Instant::now()).min(IDLE_POLL)) => {}
        }
    }
}

async fn sample(
    mut sampler: ResourceSampler,
    vault: &Path,
) -> Result<(ResourceSampler, Resources)> {
    let vault = vault.to_owned();
    Ok(task::spawn_blocking(move || {
        let resources = sampler.observe(Some(&vault));
        (sampler, resources)
    })
    .await?)
}

#[derive(Clone, Copy)]
struct Rate {
    workload: Workload,
    phase: Option<AcquisitionPhase>,
    per_second: f64,
}

impl Rate {
    fn comparable(self, other: Self) -> bool {
        self.workload == other.workload && self.phase == other.phase
    }
}

struct Progress {
    at: Instant,
    totals: std::collections::BTreeMap<Workload, telemetry::WorkloadTotals>,
    bytes: std::collections::BTreeMap<AcquisitionPhase, u64>,
}

impl Progress {
    fn new() -> Self {
        let snapshot = telemetry::snapshot();
        Self {
            at: Instant::now(),
            totals: snapshot.workloads,
            bytes: snapshot.acquisition_bytes,
        }
    }

    fn window(&mut self, comparing: Option<Rate>) -> Option<Rate> {
        let previous = std::mem::replace(self, Self::new());
        let seconds = self.at.duration_since(previous.at).as_secs_f64();
        if seconds == 0.0 {
            return None;
        }
        // Never compare units across phases; prefer successes over provisional bytes.
        let best = self
            .totals
            .iter()
            .filter(|(work, _)| {
                comparing.is_none_or(|rate| rate.phase.is_none() && rate.workload == **work)
            })
            .map(|(&workload, totals)| {
                (
                    totals.succeeded
                        - previous
                            .totals
                            .get(&workload)
                            .map_or(0, |old| old.succeeded),
                    workload,
                )
            })
            .max();
        if let Some((count, workload)) = best.filter(|(count, _)| *count > 0) {
            return Some(Rate {
                workload,
                phase: None,
                per_second: count as f64 / seconds,
            });
        }
        let mut advancing = self.bytes.iter().filter_map(|(&phase, &total)| {
            if comparing.is_some_and(|rate| rate.phase != Some(phase)) {
                return None;
            }
            let bytes = total - previous.bytes.get(&phase).copied().unwrap_or(0);
            (bytes > 0).then_some(Rate {
                workload: phase.workload(),
                phase: Some(phase),
                per_second: bytes as f64 / seconds,
            })
        });
        let rate = advancing.next()?;
        advancing.next().is_none().then_some(rate)
    }
}

struct Governor {
    target: u32,
    maximum: u32,
    healthy: u8,
    baseline: Option<Rate>,
    unhealthy: u8,
    idle: u8,
    cooldown: u8,
    trial: Option<Trial>,
    dedicated: bool,
    retained: std::collections::BTreeMap<Workload, u32>,
    hint_changed: bool,
}

struct Trial {
    before: Rate,
    first: Option<f64>,
    windows: u8,
}

impl Governor {
    fn new(fixed: Option<u32>, maximum: u32) -> Self {
        Self {
            target: fixed.unwrap_or(1),
            maximum,
            healthy: 0,
            baseline: None,
            unhealthy: 0,
            idle: 0,
            cooldown: 0,
            trial: None,
            dedicated: false,
            retained: Default::default(),
            hint_changed: false,
        }
    }

    fn begin_burst(&mut self, dedicated: bool, workload: Workload, budget: Bundle) -> Reason {
        self.dedicated = dedicated;
        self.healthy = 0;
        self.unhealthy = 0;
        self.idle = 0;
        self.trial = None;
        self.baseline = None;
        self.cooldown = 0;
        self.target = 1;
        if !dedicated {
            return Reason::Starting;
        }
        let fit = budget.slots_for(workload, self.maximum).max(1);
        if let Some(previous) = self.retained.get(&workload).filter(|&&value| value > 1) {
            self.target = (*previous).min(fit);
            return Reason::RetainedOperatingPoint;
        }
        self.target = fit.div_ceil(2).min(4);
        Reason::DedicatedBurst
    }

    fn retain(&mut self, workload: Workload) {
        if self.dedicated {
            self.hint_changed |= self.retained.insert(workload, self.target) != Some(self.target);
        }
    }

    fn observe(
        &mut self,
        ready: bool,
        idle: bool,
        full: bool,
        pressure: Option<Reason>,
        complete: bool,
        rate: Option<Rate>,
    ) -> Reason {
        self.idle = if idle { self.idle.saturating_add(1) } else { 0 };
        if self.idle >= 2 {
            self.target = 1;
            self.trial = None;
            self.healthy = 0;
            return Reason::NoEligibleWork;
        }
        if let Some(reason) = pressure.or((!complete).then_some(Reason::MissingTelemetry)) {
            self.healthy = 0;
            self.unhealthy += 1;
            if self.unhealthy == 2 {
                self.target = self.target.div_ceil(2);
                self.trial = None;
                self.unhealthy = 0;
                self.cooldown = 2;
                self.hint_changed |= !self.retained.is_empty();
                self.retained.clear();
            }
            return reason;
        }
        self.unhealthy = 0;
        if self.cooldown > 0 {
            self.cooldown -= 1;
            return Reason::Target;
        }
        if let Some(trial) = &mut self.trial {
            trial.windows += 1;
            if let Some(after) =
                rate.filter(|after| ready && full && after.comparable(trial.before))
            {
                if let Some(first) = trial.first {
                    let required = trial.before.per_second * 1.05;
                    self.trial = None;
                    if (first + after.per_second) / 2.0 < required {
                        self.target -= 1;
                        self.cooldown = 3;
                        self.retain(after.workload);
                        return Reason::ThroughputRegressed;
                    }
                    self.retain(after.workload);
                    return Reason::ThroughputImproved;
                }
                trial.first = Some(after.per_second);
            } else if (!full && ready) || trial.windows >= 4 {
                self.trial = None;
                self.target -= 1;
                self.cooldown = 2;
                return Reason::Target;
            }
            return Reason::ThroughputTrial;
        }
        if !ready || !full {
            self.healthy = 0;
            return if ready {
                Reason::Target
            } else {
                Reason::NoEligibleWork
            };
        }
        if let Some(before) = rate.filter(|_| self.target < self.maximum) {
            if self.baseline.is_none_or(|prior| !before.comparable(prior)) {
                self.healthy = 0;
            }
            self.baseline = Some(before);
            self.healthy += 1;
            if self.healthy >= if self.dedicated { 1 } else { 2 } {
                if self.target > 1 && before.phase.is_none() {
                    self.retain(before.workload);
                }
                self.target += 1;
                self.healthy = 0;
                self.trial = Some(Trial {
                    before,
                    first: None,
                    windows: 0,
                });
                return if before.phase.is_some() {
                    Reason::AcquisitionProgressTrial
                } else {
                    Reason::ThroughputTrial
                };
            }
        } else {
            self.healthy = 0;
        }
        Reason::Target
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixity(successes_per_second: f64) -> Option<Rate> {
        Some(Rate {
            workload: Workload::Fixity,
            phase: None,
            per_second: successes_per_second,
        })
    }

    #[test]
    fn acquisition_trials_never_compare_staging_with_preparation_or_completions() {
        let mut governor = Governor::new(None, 4);
        let staging = Rate {
            workload: Workload::ExternalAcquisition,
            phase: Some(AcquisitionPhase::ExternalStaging),
            per_second: 1024.0,
        };
        let prepared = Rate {
            phase: Some(AcquisitionPhase::ExternalPreparation),
            per_second: 8000.0,
            ..staging
        };
        let completed = Rate {
            phase: None,
            per_second: 3.0,
            ..staging
        };
        governor.observe(true, false, true, None, true, Some(staging));
        assert_eq!(
            governor.observe(true, false, true, None, true, Some(staging)),
            Reason::AcquisitionProgressTrial
        );
        assert_eq!(governor.target, 2);
        for wrong in [prepared, completed, prepared, completed] {
            governor.observe(true, false, true, None, true, Some(wrong));
        }
        assert_eq!(governor.target, 1);
    }

    #[test]
    fn dedicated_burst_uses_bundles_and_can_reuse_a_validated_point() {
        let mut governor = Governor::new(None, 8);
        let budget = Bundle {
            cpu_millicores: 5100,
            memory_bytes: 4 * 1024 * 1024 * 1024,
            io: 8,
            network: 8,
            database: 8,
            external: 8,
        };
        assert_eq!(
            governor.begin_burst(false, Workload::Fixity, budget),
            Reason::Starting
        );
        assert_eq!(governor.target, 1);
        assert_eq!(
            governor.begin_burst(true, Workload::Fixity, budget),
            Reason::DedicatedBurst
        );
        assert_eq!(governor.target, 3);
        governor.observe(true, false, true, None, true, fixity(10.0));
        governor.observe(true, false, true, None, true, fixity(15.0));
        assert_eq!(
            governor.observe(true, false, true, None, true, fixity(15.0)),
            Reason::ThroughputImproved
        );
        assert_eq!(
            governor.begin_burst(true, Workload::Fixity, budget),
            Reason::RetainedOperatingPoint
        );
        assert_eq!(governor.target, 4);
        assert_eq!(
            governor.begin_burst(true, Workload::FilesystemAcquisition, budget),
            Reason::DedicatedBurst
        );
        assert_eq!(governor.target, 2); // Two I/O weights per acquisition bound the cold start.
        let restricted = Bundle {
            memory_bytes: 256 * 1024 * 1024,
            ..budget
        };
        governor.begin_burst(true, Workload::Fixity, restricted);
        assert_eq!(governor.target, 2);
    }

    #[test]
    fn ramps_validates_and_drains_under_pressure() {
        let mut governor = Governor::new(None, 8);
        assert_eq!(
            governor.observe(true, false, true, None, true, fixity(10.0)),
            Reason::Target
        );
        assert_eq!(
            governor.observe(true, false, true, None, true, fixity(10.0)),
            Reason::ThroughputTrial
        );
        assert_eq!(governor.target, 2);
        governor.observe(true, false, true, None, true, fixity(15.0));
        assert_eq!(
            governor.observe(true, false, true, None, true, fixity(15.0)),
            Reason::ThroughputImproved
        );
        governor.observe(
            true,
            false,
            true,
            Some(Reason::CpuPressure),
            true,
            fixity(12.0),
        );
        assert_eq!(governor.target, 2);
        governor.observe(
            true,
            false,
            true,
            Some(Reason::CpuPressure),
            true,
            fixity(12.0),
        );
        assert_eq!(governor.target, 1);
        for _ in 0..3 {
            governor.observe(true, false, true, None, true, fixity(10.0));
            assert_eq!(governor.target, 1);
        }
        assert_eq!(
            governor.observe(true, false, true, None, true, fixity(10.0)),
            Reason::ThroughputTrial
        );
        governor.observe(true, false, true, None, true, fixity(9.0));
        assert_eq!(
            governor.observe(true, false, true, None, true, fixity(9.0)),
            Reason::ThroughputRegressed
        );
        assert_eq!(governor.target, 1);
    }

    #[test]
    fn missing_telemetry_cannot_grow_and_idle_discards_previous_target() {
        let mut governor = Governor::new(None, 8);
        for _ in 0..10 {
            assert_eq!(
                governor.observe(true, false, true, None, false, fixity(10.0)),
                Reason::MissingTelemetry
            );
        }
        assert_eq!(governor.target, 1);
        governor.target = 4;
        governor.observe(false, true, false, None, true, None);
        assert_eq!(governor.target, 4);
        assert_eq!(
            governor.observe(false, true, false, None, true, None),
            Reason::NoEligibleWork
        );
        assert_eq!(governor.target, 1);
    }
}
