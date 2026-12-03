use std::cell::RefCell;
use std::future::Future;
use std::sync::{Arc, Mutex};

use laravel::config::Section;
use laravel::{Error, Result};
use serde::Serialize;

use super::telemetry::{Resources, Workload};

const MIB: u64 = 1024 * 1024;

#[derive(Clone, Section)]
pub(crate) struct Policy {
    #[env("STASHD_OPERATIONS_DEDICATED", default = false)]
    pub(super) dedicated: bool,
    #[env("STASHD_OPERATIONS_HINT_DIRECTORY")]
    pub(super) hint_directory: Option<std::path::PathBuf>,
    #[env("STASHD_OPERATIONS_MAX_ATTEMPTS", default = 8)]
    maximum: u32,
    #[env("STASHD_OPERATIONS_CPU_MILLICORES")]
    cpu: Option<u64>,
    #[env("STASHD_OPERATIONS_CPU_HEADROOM_PERCENT", default = 15)]
    cpu_headroom: u64,
    #[env("STASHD_OPERATIONS_MEMORY_MIB")]
    memory: Option<u64>,
    #[env("STASHD_OPERATIONS_MEMORY_HEADROOM_MIB", default = 64)]
    memory_headroom: u64,
    #[env("STASHD_OPERATIONS_MIN_FREE_MIB", default = 64)]
    storage_floor: u64,
    #[env("STASHD_OPERATIONS_NETWORK_TARGET_MIB_PER_SECOND")]
    network_target: Option<u64>,
    #[env("STASHD_OPERATIONS_RESPONSIVENESS_MS", default = 100)]
    pub(super) responsiveness_ms: u64,
}

impl Policy {
    pub(super) fn validate(&self, fixed: Option<u32>, database: u32) -> Result<()> {
        if self.maximum == 0
            || self.maximum > 32
            || fixed.is_some_and(|count| count == 0 || count > self.maximum)
            || self.cpu_headroom >= 100
            || self.cpu.is_some_and(|cpu| cpu == 0 || cpu > 1_000_000)
            || self.memory_headroom > 1_048_576
            || self
                .memory
                .is_some_and(|limit| limit <= self.memory_headroom || limit > 1_048_576)
            || self.storage_floor > 1_048_576
            || self
                .network_target
                .is_some_and(|target| target == 0 || target > 1_048_576)
            || !(20..=2000).contains(&self.responsiveness_ms)
            || self
                .hint_directory
                .as_ref()
                .is_some_and(|path| !path.is_absolute() || !self.dedicated)
            || database < 3
        {
            return Err(Error::msg(
                "Invalid Operations capacity policy; see docs/operations-resources.md (supervised mode needs at least three DB connections)",
            ));
        }
        Ok(())
    }

    pub(super) fn maximum(&self) -> u32 {
        self.maximum
    }

    pub(super) fn budget(&self, resources: &Resources, database: u32) -> Bundle {
        let group = resources.cgroup.as_ref();
        let cpu = resources
            .affinity_millicores
            .unwrap_or(1000)
            .min(
                group
                    .and_then(|group| group.visible_cpu_limit_millicores.minimum)
                    .unwrap_or(u64::MAX),
            )
            .min(self.cpu.unwrap_or(u64::MAX));
        let detected = group.and_then(|group| group.visible_memory_limit_bytes.minimum);
        let memory = self
            .memory
            .map(|mib| mib * MIB)
            .or(detected.filter(|_| self.dedicated_envelope(resources)))
            .unwrap_or(2048 * MIB);
        let memory = memory.min(detected.unwrap_or(memory));
        let headroom = self.memory_headroom * MIB;
        Bundle {
            cpu_millicores: (cpu * (100 - self.cpu_headroom) / 100).max(u64::from(cpu > 0)),
            memory_bytes: memory.saturating_sub(headroom),
            io: self.maximum,
            network: self.maximum,
            database: database - 2,
            external: self.maximum,
        }
    }

    pub(super) fn dedicated_envelope(&self, resources: &Resources) -> bool {
        self.dedicated
            && self.can_grow(resources)
            && resources.cgroup.as_ref().is_some_and(|group| {
                group.visible_cpu_limit_millicores.minimum.is_some()
                    && group.visible_memory_limit_bytes.minimum.is_some()
            })
    }

    pub(super) fn observed_budget(
        &self,
        mut budget: Bundle,
        resources: &Resources,
        reserved: u64,
    ) -> Bundle {
        if let Some(available) = memory_available(resources) {
            budget.memory_bytes = budget
                .memory_bytes
                .min(reserved.saturating_add(available.saturating_sub(self.memory_headroom * MIB)));
        }
        budget
    }

    pub(super) fn stop(&self, resources: &Resources) -> Option<CapacityReason> {
        if resources.vault_storage.as_ref().is_none_or(|storage| {
            storage.available_bytes < self.storage_floor * MIB
                || storage.available_inodes == Some(0)
        }) {
            return Some(CapacityReason::Storage);
        }
        let headroom = self.memory_headroom * MIB;
        if memory_available(resources).is_some_and(|bytes| bytes < headroom) {
            return Some(CapacityReason::Memory);
        }
        None
    }

    pub(super) fn pressure(&self, resources: &Resources) -> Option<CapacityReason> {
        let group = resources.cgroup.as_ref()?;
        let pressure = &group.pressure;
        if pressure
            .memory_full_avg10_percent
            .is_some_and(|value| value >= 2.0)
        {
            Some(CapacityReason::MemoryPressure)
        } else if pressure
            .io_full_avg10_percent
            .is_some_and(|value| value >= 10.0)
        {
            Some(CapacityReason::IoPressure)
        } else if pressure
            .cpu_some_avg10_percent
            .is_some_and(|value| value >= 10.0)
            || !self.dedicated_envelope(resources)
                && resources
                    .host_cpu_busy_percent
                    .is_some_and(|value| value >= 90.0)
        {
            Some(CapacityReason::CpuPressure)
        } else if self
            .network_target
            .zip(resources.network_namespace_rate.as_ref())
            .is_some_and(|(target, rate)| {
                rate.input_bytes_per_second + rate.output_bytes_per_second >= (target * MIB) as f64
            })
        {
            Some(CapacityReason::NetworkTarget)
        } else {
            None
        }
    }

    pub(super) fn can_grow(&self, resources: &Resources) -> bool {
        resources.affinity_millicores.is_some()
            && resources.host_available_memory_bytes.is_some()
            && resources.cgroup.as_ref().is_some_and(|group| {
                group.visible_cpu_limit_millicores.reaches_hierarchy_root
                    && group.visible_memory_limit_bytes.reaches_hierarchy_root
                    && group.visible_memory_headroom_bytes.reaches_hierarchy_root
                    && group.pressure.cpu_some_avg10_percent.is_some()
                    && group.pressure.memory_full_avg10_percent.is_some()
                    && group.pressure.io_full_avg10_percent.is_some()
            })
            && (self.network_target.is_none() || resources.network_namespace_rate.is_some())
    }
}

fn memory_available(resources: &Resources) -> Option<u64> {
    let group = resources.cgroup.as_ref().and_then(|group| {
        group
            .visible_memory_headroom_after_inactive_file_bytes
            .minimum
            .or(group.visible_memory_headroom_bytes.minimum)
    });
    group
        .into_iter()
        .chain(resources.host_available_memory_bytes)
        .min()
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct Bundle {
    pub cpu_millicores: u64,
    pub memory_bytes: u64,
    pub io: u32,
    pub network: u32,
    pub database: u32,
    pub external: u32,
}

impl Bundle {
    pub(super) fn slots_for(self, workload: Workload, maximum: u32) -> u32 {
        let unit = Self::for_work(workload, self);
        let mut resources = Self::default();
        for slots in 0..maximum {
            resources = resources.combine(unit, true);
            if resources.exceeds(self).is_some() {
                return slots;
            }
        }
        maximum
    }
    pub(super) fn single_constraint(self, workload: Workload) -> Option<CapacityReason> {
        Self::for_work(workload, self).exceeds(self)
    }
    pub(super) fn next_slot_constraint(
        self,
        current: Workload,
        copies: u32,
        waiting: Workload,
    ) -> Option<CapacityReason> {
        (0..copies)
            .fold(Self::for_work(waiting, self), |used, _| {
                used.combine(Self::for_work(current, self), true)
            })
            .exceeds(self)
    }

    pub(super) fn constraint_with(
        self,
        reserved: Self,
        waiting: Workload,
    ) -> Option<CapacityReason> {
        reserved
            .combine(Self::for_work(waiting, self), true)
            .exceeds(self)
    }

    fn for_work(workload: Workload, budget: Self) -> Self {
        use Workload::*;
        let (cpu, memory, io, network, database, external) = match workload {
            Fixity => (1000, 128, 1, 0, 1, 0),
            FilesystemDiscovery => (250, 64, 1, 0, 1, 0),
            FilesystemAcquisition => (750, 128, 2, 0, 1, 0),
            ExternalDiscovery => (500, 128, 1, 1, 2, 1),
            ExternalAcquisition => (750, 192, 2, 1, 2, 1),
            Broadcast => (500, 128, 2, 0, 1, 0),
            CustodyProof => (1000, 128, 1, 0, 1, 0),
            Other => (1, 0, 0, 0, 1, 0),
        };
        Self {
            // A throttled CPU can still run one task; these are admission weights.
            cpu_millicores: cpu.min(budget.cpu_millicores.max(1)),
            memory_bytes: memory * MIB,
            io: io.min(budget.io),
            network,
            database,
            external,
        }
    }

    fn combine(self, other: Self, add: bool) -> Self {
        let count = |a: u32, b| if add { a + b } else { a - b };
        let amount = |a: u64, b| if add { a + b } else { a - b };
        Self {
            cpu_millicores: amount(self.cpu_millicores, other.cpu_millicores),
            memory_bytes: amount(self.memory_bytes, other.memory_bytes),
            io: count(self.io, other.io),
            network: count(self.network, other.network),
            database: count(self.database, other.database),
            external: count(self.external, other.external),
        }
    }

    fn exceeds(self, budget: Self) -> Option<CapacityReason> {
        if self.memory_bytes > budget.memory_bytes {
            Some(CapacityReason::Memory)
        } else if self.cpu_millicores > budget.cpu_millicores {
            Some(CapacityReason::Cpu)
        } else if self.database > budget.database {
            Some(CapacityReason::Database)
        } else if self.io > budget.io {
            Some(CapacityReason::Io)
        } else if self.network > budget.network || self.external > budget.external {
            Some(CapacityReason::External)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CapacityReason {
    Starting,
    DedicatedBurst,
    RetainedOperatingPoint,
    Fixed,
    NoEligibleWork,
    Target,
    Cpu,
    Memory,
    Storage,
    Database,
    Io,
    External,
    ExternalReconciliation,
    ComplementaryAdmission,
    PriorityDrain,
    CpuPressure,
    MemoryPressure,
    IoPressure,
    NetworkTarget,
    MissingTelemetry,
    ControlLatency,
    ThroughputTrial,
    AcquisitionProgressTrial,
    ThroughputRegressed,
    ThroughputImproved,
    Draining,
}

#[derive(Debug, Clone, Serialize)]
pub struct CapacityStatus {
    pub target: u32,
    pub active: u32,
    pub reserved: Bundle,
    pub budget: Bundle,
    pub plugin_containment: bool,
    pub reason: CapacityReason,
    pub latest_adjustment: Option<CapacityAdjustment>,
    pub excluded_workloads: std::collections::BTreeMap<Workload, CapacityReason>,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct CapacityAdjustment {
    pub observed_at: jiff::Timestamp,
    pub previous: Option<u32>,
    pub target: u32,
    pub reason: CapacityReason,
}

#[derive(Default)]
struct Reservations {
    active: u32,
    used: Bundle,
    quarantined: bool,
    excluded: std::collections::BTreeMap<Workload, CapacityReason>,
}

#[derive(Default)]
pub(super) struct Pool(Arc<Mutex<Reservations>>);

impl Pool {
    pub(super) fn reserved_at_target(&self, target: u32) -> Option<Bundle> {
        let state = self.0.lock().expect("capacity reservation mutex poisoned");
        (state.active == target).then_some(state.used)
    }
    pub(super) fn exclude(&self, excluded: std::collections::BTreeMap<Workload, CapacityReason>) {
        let mut state = self.0.lock().expect("capacity reservation mutex poisoned");
        if state.excluded != excluded {
            state.excluded = excluded;
            if !state.excluded.is_empty() {
                tracing::info!(workloads = ?state.excluded, "Operations workloads cannot fit the configured envelope");
            }
        }
    }
    pub(super) fn fitting_jobs(&self, budget: Bundle) -> Vec<super::models::JobType> {
        let state = self.0.lock().expect("capacity reservation mutex poisoned");
        Workload::ORDINARY
            .into_iter()
            .filter(|(workload, _)| {
                state
                    .used
                    .combine(Bundle::for_work(*workload, budget), true)
                    .exceeds(budget)
                    .is_none()
            })
            .map(|(_, job)| super::models::JobType(job.into()))
            .collect()
    }
    pub(super) fn quarantined(&self) -> bool {
        self.0
            .lock()
            .expect("capacity reservation mutex poisoned")
            .quarantined
    }

    pub(super) fn reserved_memory(&self) -> u64 {
        self.0
            .lock()
            .expect("capacity reservation mutex poisoned")
            .used
            .memory_bytes
    }

    pub(super) fn reserve(
        &self,
        workload: Workload,
        budget: Bundle,
        target: u32,
    ) -> std::result::Result<Permit, CapacityReason> {
        let mut state = self.0.lock().expect("capacity reservation mutex poisoned");
        if state.quarantined {
            return Err(CapacityReason::ExternalReconciliation);
        }
        if state.active >= target {
            return Err(CapacityReason::Target);
        }
        let bundle = Bundle::for_work(workload, budget);
        let used = state.used.combine(bundle, true);
        if let Some(reason) = used.exceeds(budget) {
            return Err(reason);
        }
        state.active += 1;
        state.used = used;
        Ok(Permit {
            pool: self.0.clone(),
            bundle,
            safe_to_release: true,
        })
    }

    pub(super) fn status(
        &self,
        target: u32,
        budget: Bundle,
        plugin_containment: bool,
        reason: CapacityReason,
    ) -> CapacityStatus {
        let state = self.0.lock().expect("capacity reservation mutex poisoned");
        CapacityStatus {
            target,
            active: state.active,
            reserved: state.used,
            budget,
            plugin_containment,
            reason,
            latest_adjustment: None,
            excluded_workloads: state.excluded.clone(),
        }
    }
}

pub(super) struct Permit {
    pool: Arc<Mutex<Reservations>>,
    bundle: Bundle,
    safe_to_release: bool,
}

tokio::task_local! {
    static EXECUTION: RefCell<Permit>;
}

impl Permit {
    pub(super) async fn run<T>(self, work: impl Future<Output = Result<T>>) -> Result<T> {
        EXECUTION
            .scope(RefCell::new(self), async {
                let result = work.await;
                if EXECUTION.with(|permit| !permit.borrow().safe_to_release) {
                    return Err(crate::plugins::TeardownFailed.into());
                }
                result
            })
            .await
    }

    fn release_external(&mut self) {
        if self.bundle.external == 0 {
            return;
        }
        let mut state = self
            .pool
            .lock()
            .expect("capacity reservation mutex poisoned");
        state.used.external -= self.bundle.external;
        state.used.network -= self.bundle.network;
        self.bundle.external = 0;
        self.bundle.network = 0;
        self.safe_to_release = true;
    }
}

pub(crate) fn external_started() {
    let _ = EXECUTION.try_with(|permit| permit.borrow_mut().safe_to_release = false);
}

pub(crate) fn external_finished() {
    let _ = EXECUTION.try_with(|permit| permit.borrow_mut().release_external());
}

impl Drop for Permit {
    fn drop(&mut self) {
        let mut state = self
            .pool
            .lock()
            .expect("capacity reservation mutex poisoned");
        if !self.safe_to_release {
            state.quarantined = true;
            return;
        }
        state.active -= 1;
        state.used = state.used.combine(self.bundle, false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn budget() -> Bundle {
        Bundle {
            cpu_millicores: 1500,
            memory_bytes: 256 * MIB,
            io: 4,
            network: 1,
            database: 3,
            external: 1,
        }
    }

    #[test]
    fn atomic_reservation_allows_complementary_work() {
        let pool = Pool::default();
        let fixity = pool.reserve(Workload::Fixity, budget(), 3).unwrap();
        let before = pool.status(3, budget(), true, CapacityReason::Target);
        assert!(matches!(
            pool.reserve(Workload::Fixity, budget(), 3),
            Err(CapacityReason::Cpu)
        ));
        assert_eq!(
            pool.status(3, budget(), true, CapacityReason::Target)
                .reserved,
            before.reserved
        );
        let scanner = pool
            .reserve(Workload::FilesystemDiscovery, budget(), 3)
            .unwrap();
        assert_eq!(
            pool.status(3, budget(), true, CapacityReason::Target)
                .active,
            2
        );
        drop((fixity, scanner));
        assert_eq!(
            pool.status(3, budget(), true, CapacityReason::Target)
                .reserved,
            Bundle::default()
        );
    }

    #[test]
    fn full_io_profile_can_rule_out_an_impossible_trial() {
        let budget = Bundle {
            cpu_millicores: 5100,
            memory_bytes: 4096 * MIB,
            io: 8,
            database: 8,
            ..budget()
        };
        assert_eq!(
            budget.next_slot_constraint(
                Workload::FilesystemAcquisition,
                4,
                Workload::FilesystemAcquisition
            ),
            Some(CapacityReason::Io)
        );
        assert_eq!(
            budget.next_slot_constraint(
                Workload::FilesystemAcquisition,
                3,
                Workload::FilesystemDiscovery
            ),
            None
        );
    }

    #[tokio::test]
    async fn uncertain_external_execution_does_not_release_its_reservation() {
        let pool = Pool::default();
        let permit = pool
            .reserve(Workload::ExternalDiscovery, budget(), 3)
            .unwrap();
        assert!(
            permit
                .run(async {
                    external_started();
                    Ok(())
                })
                .await
                .is_err()
        );
        assert_eq!(
            pool.status(3, budget(), true, CapacityReason::Target)
                .reserved
                .external,
            1
        );
        assert!(matches!(
            pool.reserve(Workload::Fixity, budget(), 3),
            Err(CapacityReason::ExternalReconciliation)
        ));
    }
}
