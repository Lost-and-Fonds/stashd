use std::fs::File;
use std::io::Read;
use std::path::PathBuf;

use laravel::config::Section;
use laravel::{Error, Result};
use rustix::fs::{CWD, Dir, FlockOperation, Mode, OFlags, ResolveFlags, flock, fstatfs, openat2};
use sha2::{Digest, Sha256};

#[derive(Clone, Section)]
pub(crate) struct CapacityConfig {
    #[env("STASHD_PLUGIN_CGROUP")]
    root: Option<PathBuf>,
}

#[derive(Debug)]
pub(crate) struct CapacityBusy;

impl std::fmt::Display for CapacityBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Waiting for plugin capacity")
    }
}

impl std::error::Error for CapacityBusy {}

pub(super) struct Admission {
    _deployment_lock: File,
    pub plugin_lock: File,
    pub placement: File,
}

impl CapacityConfig {
    pub(crate) fn deployment(&self) -> Option<&std::path::Path> {
        self.root.as_deref()
    }

    pub(crate) fn configured(&self) -> bool {
        self.root.is_some()
    }

    /// Admission and restart inspect the same deployment, under the same lock.
    pub(crate) fn has_survivors(&self) -> Result<bool> {
        let Some(root) = self.open_root()? else {
            return Ok(false);
        };
        try_lock(&root)?;
        populated(&root)
    }

    fn open_root(&self) -> Result<Option<File>> {
        let Some(root) = self.root.as_deref() else {
            return Ok(None);
        };
        if !root.is_absolute() {
            return Err(Error::msg(
                "Plugin cgroup must be an absolute cgroup v2 directory",
            ));
        }
        let root = File::from(openat2(
            CWD,
            root,
            DIRECTORY,
            Mode::empty(),
            ResolveFlags::NO_SYMLINKS,
        )?);
        if fstatfs(&root)?.f_type as u64 != 0x6367_7270 {
            return Err(Error::msg(
                "Plugin capacity requires a delegated cgroup v2 directory",
            ));
        }
        Ok(Some(root))
    }

    pub(super) fn reserve(
        &self,
        plugin: &str,
        progressive_discovery: bool,
    ) -> Result<Option<Admission>> {
        let Some(root) = self.open_root()? else {
            return Ok(None);
        };
        let primary = format!("{:x}", Sha256::digest(plugin.as_bytes()));
        let discovery = format!("{primary}.discovery");
        let separate = if progressive_discovery {
            match open(&root, &discovery, DIRECTORY) {
                Ok(group) => Some(group),
                Err(error)
                    if error.downcast_ref::<rustix::io::Errno>()
                        == Some(&rustix::io::Errno::NOENT) =>
                {
                    None
                }
                Err(error) => return Err(error),
            }
        } else {
            None
        };
        let (key, group) = match separate {
            Some(group) => (discovery, group),
            None => (
                primary.clone(),
                open(&root, &primary, DIRECTORY).map_err(|_| {
                    Error::msg("No cgroup was provisioned for the selected plugin ID")
                })?,
            ),
        };
        try_lock(&group)?;
        try_lock(&root)?;

        let ceiling = Limits::read(&root)?;
        let mut allocated = Limits::read(&group)?;
        if allocated.tasks > ceiling.tasks || allocated.memory > ceiling.memory {
            return Err(Error::msg(
                "Plugin cgroup limits exceed its deployment budget",
            ));
        }
        if populated(&group)? {
            return Err(CapacityBusy.into());
        }
        for entry in Dir::read_from(&root)? {
            let entry = entry?;
            let name = entry.file_name();
            if matches!(name.to_bytes(), b"." | b"..") || name.to_bytes() == key.as_bytes() {
                continue;
            }
            if entry.file_type() == rustix::fs::FileType::Directory {
                let other = open(&root, name, DIRECTORY)?;
                if populated(&other)? {
                    let used = Limits::read(&other)?;
                    allocated.tasks = allocated.tasks.saturating_add(used.tasks);
                    allocated.memory = allocated.memory.saturating_add(used.memory);
                }
            }
        }
        if allocated.tasks > ceiling.tasks || allocated.memory > ceiling.memory {
            return Err(CapacityBusy.into());
        }
        let placement = open(&group, "cgroup.procs", OFlags::WRONLY | OFlags::CLOEXEC)?;
        Ok(Some(Admission {
            _deployment_lock: root,
            plugin_lock: group,
            placement,
        }))
    }
}

const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::CLOEXEC);

fn try_lock(file: &File) -> Result<()> {
    match flock(file, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(()),
        Err(rustix::io::Errno::WOULDBLOCK) => Err(CapacityBusy.into()),
        Err(error) => Err(error.into()),
    }
}

struct Limits {
    tasks: u64,
    memory: u64,
}

impl Limits {
    fn read(group: &File) -> Result<Self> {
        let finite = |text: &str| {
            text.parse::<u64>()
                .ok()
                .filter(|value| *value > 0)
                .ok_or_else(|| {
                    Error::msg("Plugin cgroup needs finite positive pids, memory and CPU limits")
                })
        };
        let cpu = read(group, "cpu.max")?;
        let (quota, period) = cpu
            .trim()
            .split_once(' ')
            .ok_or_else(|| Error::msg("Invalid cgroup CPU limit"))?;
        finite(quota)?;
        finite(period)?;
        Ok(Self {
            tasks: finite(read(group, "pids.max")?.trim())?,
            memory: finite(read(group, "memory.max")?.trim())?,
        })
    }
}

pub(super) fn populated(group: &File) -> Result<bool> {
    match read(group, "cgroup.events")?
        .lines()
        .find_map(|line| line.strip_prefix("populated "))
    {
        Some("0") => Ok(false),
        Some("1") => Ok(true),
        _ => Err(Error::msg("Invalid plugin cgroup population state")),
    }
}

fn read(group: &File, name: &str) -> Result<String> {
    let mut output = String::new();
    open(group, name, OFlags::RDONLY | OFlags::CLOEXEC)?
        .take(4096)
        .read_to_string(&mut output)?;
    Ok(output)
}

fn open(group: &File, name: impl rustix::path::Arg, flags: OFlags) -> Result<File> {
    Ok(File::from(openat2(
        group,
        name,
        flags,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
    )?))
}
