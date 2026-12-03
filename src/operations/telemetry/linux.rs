use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::BufReader;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use procfs::process::Process;
use procfs::{
    CpuPressure, Current, CurrentSI, FromRead, IoPressure, KernelStats, Meminfo, MemoryPressure,
    PressureRecord,
};
use serde::Serialize;

/// `None` indicates an observation was unavailable, including an invalid counter interval.
#[derive(Debug, Default, Serialize)]
pub struct Resources {
    pub sample_interval_ms: Option<u64>,
    pub affinity_millicores: Option<u64>,
    pub host_cpu_busy_percent: Option<f64>,
    pub host_available_memory_bytes: Option<u64>,
    pub host_pressure: Pressure,
    pub cgroup: Option<CgroupResources>,
    pub vault_storage: Option<Storage>,
    pub network_namespace_rate: Option<ByteRate>,
}

#[derive(Debug, Default, Serialize)]
pub struct Pressure {
    pub cpu_some_avg10_percent: Option<f32>,
    pub memory_full_avg10_percent: Option<f32>,
    pub io_full_avg10_percent: Option<f32>,
}

#[derive(Debug, Serialize)]
pub struct CgroupResources {
    pub visible_cpu_limit_millicores: VisibleLimit,
    pub visible_memory_limit_bytes: VisibleLimit,
    pub visible_memory_headroom_bytes: VisibleLimit,
    pub visible_memory_headroom_after_inactive_file_bytes: VisibleLimit,
    pub memory_current_bytes: Option<u64>,
    pub cpu_used_millicores: Option<f64>,
    pub io_rate: Option<ByteRate>,
    pub pressure: Pressure,
}

/// A finite observed bound can coexist with unreadable or hidden ancestors.
#[derive(Debug, Default, PartialEq, Eq, Serialize)]
pub struct VisibleLimit {
    pub minimum: Option<u64>,
    pub reaches_hierarchy_root: bool,
}

#[derive(Debug, Serialize)]
pub struct Storage {
    pub total_bytes: u64,
    pub available_bytes: u64,
    pub available_inodes: Option<u64>,
}

#[derive(Debug, Serialize)]
pub struct ByteRate {
    /// Reads for storage, receives for network.
    pub input_bytes_per_second: f64,
    /// Writes for storage, sends for network.
    pub output_bytes_per_second: f64,
}

type Counters = BTreeMap<String, (u64, u64)>;

struct Group {
    leaf: PathBuf,
    mount: PathBuf,
    root_visible: bool,
    identity: (u64, u64),
}

struct Sample {
    at: Instant,
    network: Option<Counters>,
    group: Option<Group>,
    cpu_usec: Option<u64>,
    host_ticks: Option<(u64, u64)>,
    io: Option<Counters>,
}

/// The owner chooses the sampling interval. Run reads on a blocking executor.
#[derive(Default)]
pub struct ResourceSampler {
    previous: Option<Sample>,
}

impl ResourceSampler {
    pub fn observe(&mut self, vault_root: Option<&Path>) -> Resources {
        let at = Instant::now();
        let process = Process::myself().ok();
        let group = process.as_ref().and_then(Group::discover);
        let network = process.as_ref().and_then(|process| {
            Some(
                process
                    .dev_status()
                    .ok()?
                    .into_iter()
                    .map(|(name, stat)| (name, (stat.recv_bytes, stat.sent_bytes)))
                    .collect(),
            )
        });
        let cpu_usec: Option<u64> = group.as_ref().and_then(|group| {
            let stat = fs::read_to_string(group.leaf.join("cpu.stat")).ok()?;
            stat.lines()
                .find_map(|line| line.strip_prefix("usage_usec "))?
                .parse()
                .ok()
        });
        let io = group
            .as_ref()
            .and_then(|group| parse_io(&fs::read_to_string(group.leaf.join("io.stat")).ok()?));
        let host_ticks = KernelStats::current().ok().map(|stats| {
            let cpu = stats.total;
            let active =
                cpu.user + cpu.nice + cpu.system + cpu.irq.unwrap_or(0) + cpu.softirq.unwrap_or(0);
            (
                active,
                active + cpu.idle + cpu.iowait.unwrap_or(0) + cpu.steal.unwrap_or(0),
            )
        });
        let previous = self.previous.as_ref();
        let interval = previous.map(|previous| at.duration_since(previous.at));
        let previous_group = previous.filter(|previous| {
            previous
                .group
                .as_ref()
                .zip(group.as_ref())
                .is_some_and(|(old, new)| old.identity == new.identity)
        });
        let cgroup = group.as_ref().map(|group| {
            let (limit, headroom) = group.memory_limits();
            CgroupResources {
                visible_cpu_limit_millicores: group
                    .minimum(|path| read_limit(&path.join("cpu.max"), cpu_limit)),
                visible_memory_limit_bytes: limit,
                visible_memory_headroom_bytes: headroom,
                visible_memory_headroom_after_inactive_file_bytes: group.memory_headroom(true),
                memory_current_bytes: read_number(&group.leaf.join("memory.current")),
                cpu_used_millicores: (|| {
                    let used = cpu_usec?.checked_sub(previous_group?.cpu_usec?)?;
                    let seconds = interval?.as_secs_f64();
                    (seconds > 0.0).then(|| used as f64 / seconds / 1000.0)
                })(),
                io_rate: rate(
                    io.as_ref(),
                    previous_group.and_then(|sample| sample.io.as_ref()),
                    interval,
                ),
                pressure: pressure(&group.leaf, ".pressure"),
            }
        });
        let observation = Resources {
            sample_interval_ms: interval.map(|elapsed| elapsed.as_millis() as u64),
            affinity_millicores: rustix::thread::sched_getaffinity(None)
                .ok()
                .map(|set| 1000 * u64::from(set.count()))
                .filter(|count| *count != 0),
            host_cpu_busy_percent: (|| {
                let (busy, total) = host_ticks?;
                let (old_busy, old_total) = previous?.host_ticks?;
                let busy = busy.checked_sub(old_busy)?;
                let total = total.checked_sub(old_total)?;
                (total > 0 && busy <= total).then(|| 100.0 * busy as f64 / total as f64)
            })(),
            host_available_memory_bytes: Meminfo::current()
                .ok()
                .and_then(|info| info.mem_available),
            host_pressure: pressure(Path::new("/proc/pressure"), ""),
            cgroup,
            vault_storage: vault_root.and_then(storage),
            network_namespace_rate: rate(
                network.as_ref(),
                previous.and_then(|sample| sample.network.as_ref()),
                interval,
            ),
        };
        self.previous = Some(Sample {
            at,
            network,
            group,
            cpu_usec,
            host_ticks,
            io,
        });
        observation
    }
}

impl Group {
    fn discover(process: &Process) -> Option<Self> {
        let membership = process
            .cgroups()
            .ok()?
            .0
            .into_iter()
            .find(|entry| entry.hierarchy == 0 && entry.controllers.is_empty())?;
        let member = Path::new(&membership.pathname);
        if !member.is_absolute() || member.components().any(|part| part == Component::ParentDir) {
            return None;
        }
        process
            .mountinfo()
            .ok()?
            .0
            .into_iter()
            .filter(|mount| mount.fs_type == "cgroup2")
            .filter_map(|mount| {
                let suffix = member.strip_prefix(&mount.root).ok()?;
                let leaf = mount.mount_point.join(suffix);
                let stats = rustix::fs::statfs(&leaf).ok()?;
                let directory = fs::metadata(&leaf).ok()?;
                if stats.f_type as u64 != 0x6367_7270
                    || !leaf.join("cgroup.events").is_file() && leaf != mount.mount_point
                {
                    return None;
                }
                // The real cgroup root has no cgroup.type. A delegated namespace
                // root can be mounted as "/" while parent limits remain hidden.
                let root_visible = mount.root == "/"
                    && matches!(
                        fs::metadata(mount.mount_point.join("cgroup.type")),
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound
                    );
                Some(Self {
                    leaf,
                    mount: mount.mount_point,
                    root_visible,
                    identity: (directory.dev(), directory.ino()),
                })
            })
            .max_by_key(|group| {
                (
                    group.root_visible,
                    group.leaf.components().count() - group.mount.components().count(),
                )
            })
    }

    fn minimum(&self, read: impl Fn(&Path) -> Option<Option<u64>>) -> VisibleLimit {
        let mut bound = VisibleLimit {
            minimum: None,
            reaches_hierarchy_root: self.root_visible,
        };
        for path in self.leaf.ancestors() {
            if path == self.mount && self.root_visible {
                break; // The global root does not have limit files.
            }
            match read(path) {
                Some(Some(value)) => {
                    bound.minimum = Some(bound.minimum.map_or(value, |old| old.min(value)))
                }
                Some(None) => {}
                None => bound.reaches_hierarchy_root = false,
            }
            if path == self.mount {
                break;
            }
        }
        bound
    }

    fn memory_limits(&self) -> (VisibleLimit, VisibleLimit) {
        (self.minimum(memory_limit), self.memory_headroom(false))
    }

    fn memory_headroom(&self, discount_inactive_file: bool) -> VisibleLimit {
        self.minimum(|path| {
            let Some(maximum) = memory_limit(path)? else {
                return Some(None);
            };
            let mut current = read_number(&path.join("memory.current"))?;
            if discount_inactive_file {
                let stats = fs::read_to_string(path.join("memory.stat")).ok()?;
                let inactive = stats
                    .lines()
                    .find_map(|line| line.strip_prefix("inactive_file "))?
                    .parse()
                    .ok()?;
                current = current.saturating_sub(inactive);
            }
            Some(Some(maximum.saturating_sub(current)))
        })
    }
}

fn memory_limit(path: &Path) -> Option<Option<u64>> {
    read_limit(&path.join("memory.max"), |value| value.parse().ok())
}

fn read_limit(path: &Path, finite: impl Fn(&str) -> Option<u64>) -> Option<Option<u64>> {
    let text = fs::read_to_string(path).ok()?;
    let text = text.trim();
    // cpu.max always provides a period, even without a quota.
    match text.split_ascii_whitespace().next()? {
        "max" => Some(None),
        _ => finite(text).map(Some),
    }
}

fn read_number(path: &Path) -> Option<u64> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn cpu_limit(text: &str) -> Option<u64> {
    let (quota, period) = text.split_once(' ')?;
    let quota = quota.parse::<u64>().ok()?;
    let period = period.parse::<u64>().ok()?;
    quota.checked_mul(1000)?.checked_div(period)
}

fn pressure(root: &Path, suffix: &str) -> Pressure {
    fn read<T: FromRead>(path: PathBuf) -> Option<T> {
        T::from_read(BufReader::new(File::open(path).ok()?)).ok()
    }
    let percent = |record: PressureRecord| {
        (0.0..=100.0)
            .contains(&record.avg10)
            .then_some(record.avg10)
    };
    Pressure {
        cpu_some_avg10_percent: read::<CpuPressure>(root.join(format!("cpu{suffix}")))
            .and_then(|value| percent(value.some)),
        memory_full_avg10_percent: read::<MemoryPressure>(root.join(format!("memory{suffix}")))
            .and_then(|value| percent(value.full)),
        io_full_avg10_percent: read::<IoPressure>(root.join(format!("io{suffix}")))
            .and_then(|value| percent(value.full)),
    }
}

fn storage(path: &Path) -> Option<Storage> {
    let stats = rustix::fs::statvfs(path).ok()?;
    Some(Storage {
        total_bytes: stats.f_blocks.checked_mul(stats.f_frsize)?,
        available_bytes: stats.f_bavail.checked_mul(stats.f_frsize)?,
        available_inodes: (stats.f_files != 0).then_some(stats.f_favail),
    })
}

fn parse_io(text: &str) -> Option<Counters> {
    text.lines()
        .map(|line| {
            let (device, fields) = line.split_once(' ')?;
            let counter = |name: &str| {
                fields
                    .split_ascii_whitespace()
                    .find_map(|field| field.strip_prefix(name))?
                    .parse()
                    .ok()
            };
            Some((
                device.to_owned(),
                (counter("rbytes=")?, counter("wbytes=")?),
            ))
        })
        .collect()
}

fn rate(
    now: Option<&Counters>,
    old: Option<&Counters>,
    interval: Option<Duration>,
) -> Option<ByteRate> {
    let (now, old) = (now?, old?);
    let seconds = interval?.as_secs_f64();
    if seconds == 0.0 || now.is_empty() || now.len() != old.len() {
        return None;
    }
    let (input, output) = now.iter().try_fold(
        (0_u64, 0_u64),
        |(input, output), (name, (read, written))| {
            let (prior_read, prior_written) = old.get(name)?;
            Some((
                input.checked_add(read.checked_sub(*prior_read)?)?,
                output.checked_add(written.checked_sub(*prior_written)?)?,
            ))
        },
    )?;
    Some(ByteRate {
        input_bytes_per_second: input as f64 / seconds,
        output_bytes_per_second: output as f64 / seconds,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observes_the_tightest_ancestor_and_preserves_partial_visibility() {
        let dir = tempfile::tempdir().unwrap();
        let mount = dir.path().to_owned();
        let parent = mount.join("parent");
        let leaf = parent.join("leaf");
        fs::create_dir_all(&leaf).unwrap();
        fs::write(parent.join("cpu.max"), "150000 100000\n").unwrap();
        fs::write(leaf.join("cpu.max"), "max 100000\n").unwrap();
        fs::write(parent.join("memory.max"), "1024\n").unwrap();
        fs::write(parent.join("memory.current"), "900\n").unwrap();
        fs::write(leaf.join("memory.max"), "512\n").unwrap();
        fs::write(leaf.join("memory.current"), "100\n").unwrap();
        let mut group = Group {
            leaf,
            mount,
            root_visible: true,
            identity: (0, 0),
        };
        assert_eq!(
            group.minimum(|path| read_limit(&path.join("cpu.max"), cpu_limit)),
            VisibleLimit {
                minimum: Some(1500),
                reaches_hierarchy_root: true
            }
        );
        let (limit, headroom) = group.memory_limits();
        assert_eq!(limit.minimum, Some(512));
        assert_eq!(headroom.minimum, Some(124)); // Sibling memory counts at the parent.
        group.root_visible = false;
        let (limit, _) = group.memory_limits();
        assert_eq!(
            limit,
            VisibleLimit {
                minimum: Some(512),
                reaches_hierarchy_root: false
            }
        );
    }

    #[test]
    fn rejects_incomparable_counter_samples() {
        let old = parse_io("8:0 rbytes=100 wbytes=200 rios=1\n").unwrap();
        let now = parse_io("8:0 rbytes=120 wbytes=250 rios=2\n").unwrap();
        let interval = Some(Duration::from_millis(500));
        let measured = rate(Some(&now), Some(&old), interval).unwrap();
        assert_eq!(measured.input_bytes_per_second, 40.0);
        assert_eq!(measured.output_bytes_per_second, 100.0);
        assert!(rate(Some(&old), Some(&now), interval).is_none());
        let remounted = parse_io("8:1 rbytes=120 wbytes=250\n").unwrap();
        assert!(rate(Some(&remounted), Some(&old), interval).is_none());
        assert!(parse_io("8:1 broken\n").is_none());
    }
}
