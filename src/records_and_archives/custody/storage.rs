use std::fs::{File, Permissions};
use std::io::{self, Read, Seek, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use laravel::{Error, Result};
use rustix::fs::{self, AtFlags, CWD, FlockOperation, Mode, OFlags, RenameFlags, ResolveFlags};
use rustix::time::{ClockId, clock_gettime};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha512};
use uuid::Uuid;

use super::{FailureKind, Preparation, PreparationId, Prepared, failure};
use crate::records_and_archives::{Evidence, Vault, descriptor_path, publication_boundary};

pub(super) const RECORD_LIMIT: usize = 64 * 1024;
pub(super) const MAX_RETAINED_SCOPES: usize = 32_768;
const PREPARATION_ENTRIES: usize = 2048;
const PREPARATION_BYTES: u64 = 64 * 1024 * 1024 * 1024;
const PREPARATION_METADATA: u64 = 2 * RECORD_LIMIT as u64;
const FREE_HEADROOM: u64 = 128 * 1024 * 1024;
const PRIVATE: &str = "stashd-custody";
const RESOLVE: ResolveFlags = ResolveFlags::BENEATH
    .union(ResolveFlags::NO_SYMLINKS)
    .union(ResolveFlags::NO_XDEV);

pub(super) fn exists(vault: &Vault) -> Result<bool> {
    match Storage::root(vault, false) {
        Ok(_) => Ok(true),
        Err(error) if is_missing(&error) => Ok(false),
        Err(error) => Err(error),
    }
}

pub(super) fn boottime() -> Duration {
    let elapsed = clock_gettime(ClockId::Boottime);
    Duration::new(elapsed.tv_sec as u64, elapsed.tv_nsec as u32)
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Profile {
    format: u8,
    vault: String,
    host: String,
    mount: String,
    filesystem: String,
    // Stable across kernel upgrades and device enumeration changes. Mount
    // observations remain separate for drift and optional evidence checks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    zfs_identity: Option<String>,
    limits: PreparationLimits,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Qualification {
    profile: Profile,
    process_crash: String,
    simulated_storage_failure: String,
    abrupt_host_restart: String,
    power_loss: Option<String>,
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct PreparationLimits {
    entries: usize,
    charged_bytes: u64,
    minimum_free_bytes: u64,
    pub(super) verifications: usize,
    pub(super) retained_scopes: usize,
}

impl PreparationLimits {
    fn local() -> Result<Self> {
        Ok(Self {
            entries: setting(
                "STASHD_CUSTODY_MAX_ENTRIES",
                PREPARATION_ENTRIES as u64,
                1,
                8192,
            )? as usize,
            charged_bytes: setting(
                "STASHD_CUSTODY_MAX_BYTES",
                PREPARATION_BYTES,
                PREPARATION_METADATA,
                256 * 1024 * 1024 * 1024,
            )?,
            minimum_free_bytes: FREE_HEADROOM,
            verifications: setting("STASHD_CUSTODY_VERIFICATIONS", 2, 1, 8)? as usize,
            retained_scopes: setting(
                "STASHD_CUSTODY_MAX_SCOPES",
                512,
                1,
                MAX_RETAINED_SCOPES as u64,
            )? as usize,
        })
    }
}

fn setting(name: &str, default: u64, min: u64, max: u64) -> Result<u64> {
    match std::env::var(name) {
        Ok(value) => value
            .parse::<u64>()
            .ok()
            .filter(|n| (min..=max).contains(n))
            .ok_or_else(|| Error::msg(format!("{name} must be in {min}..={max}"))),
        Err(std::env::VarError::NotPresent) => Ok(default),
        Err(error) => Err(error.into()),
    }
}

pub(super) struct Storage {
    pub(super) root: File,
    pub(super) scopes: File,
    pub(super) prepared: File,
    pub(super) profile: Profile,
    pub(super) limits: PreparationLimits,
}

pub(crate) struct StagingAllocation {
    directory: File,
    parent: File,
    root: File,
    name: String,
    limits: PreparationLimits,
    _preparations: File,
}

impl StagingAllocation {
    pub(crate) fn tempfile(&self) -> std::io::Result<File> {
        tempfile::tempfile_in(descriptor_path(&self.directory))
    }

    pub(crate) fn resize(&self, bytes: u64) -> Result<()> {
        let _budget = lock(
            &self.root,
            "preparation-budget.lock",
            FlockOperation::LockExclusive,
        )?;
        let prior: u64 = decode(&small(read_immutable(&self.directory, "allocation.json")?)?)?;
        if bytes == prior {
            return Ok(());
        }
        if bytes > prior {
            check_budget(&self.parent, &self.name, bytes, self.limits, false)?;
        }
        install_allocation(&self.directory, bytes, Install::Replace)
    }
}

impl Drop for StagingAllocation {
    fn drop(&mut self) {
        // An interrupted cleanup remains unaccepted .partial evidence.
        if let Ok(_budget) = lock(
            &self.root,
            "preparation-budget.lock",
            FlockOperation::LockExclusive,
        ) {
            let _ = fs::unlinkat(&self.directory, "allocation.json", AtFlags::empty());
            let _ = fs::unlinkat(&self.parent, self.name.as_str(), AtFlags::REMOVEDIR);
        }
    }
}

impl Storage {
    pub(super) fn probe(&self) -> Result<()> {
        let duplicate = lock(
            &self.root,
            "authority.lock",
            FlockOperation::NonBlockingLockExclusive,
        );
        if !duplicate.is_err_and(|e| {
            e.downcast_ref::<rustix::io::Errno>() == Some(&rustix::io::Errno::WOULDBLOCK)
        }) {
            return Err(Error::msg(
                "Custody backend did not prove exclusive locking",
            ));
        }
        let probe = tempfile::Builder::new()
            .prefix(".probe-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(descriptor_path(&self.root))?;
        let name = probe
            .path()
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| Error::msg("Invalid custody probe directory name"))?;
        let dir = directory(&self.root, name, false, true)?;
        let mut original = create_file(&dir, "original")?;
        original.write_all(b"stashd-custody-probe")?;
        original.sync_all()?;
        create_file(&dir, "occupied")?.sync_all()?;
        if fs::renameat_with(&dir, "original", &dir, "occupied", RenameFlags::NOREPLACE)
            != Err(rustix::io::Errno::EXIST)
        {
            return Err(Error::msg(
                "Custody backend did not prove non-replacing installation",
            ));
        }
        fs::renameat_with(&dir, "original", &dir, "installed", RenameFlags::NOREPLACE)?;
        fs::mkdirat(&dir, "pending", Mode::RWXU)?;
        fs::renameat_with(&dir, "pending", &dir, "complete", RenameFlags::NOREPLACE)?;
        directory(&dir, "complete", false, true)?;
        dir.sync_all()?;
        self.root.sync_all()?;
        if small(open_regular(&dir, "installed", OFlags::RDONLY)?)? != b"stashd-custody-probe" {
            return Err(Error::msg("Custody backend did not retain probe bytes"));
        }
        probe.close()?;
        self.root.sync_all()?;
        Ok(())
    }

    fn root(vault: &Vault, create: bool) -> Result<File> {
        let extensions = directory(&vault.root, "extensions", create, false)?;
        directory(&extensions, PRIVATE, create, true)
    }

    pub(super) fn start(vault: &Vault) -> Result<(Self, File)> {
        let root = Self::root(vault, true)?;
        let leader = lock(
            &root,
            "authority.lock",
            FlockOperation::NonBlockingLockExclusive,
        )
        .map_err(|error| {
            Error::msg(format!(
                "Cannot obtain exclusive custody authority: {error}"
            ))
        })?;
        root.sync_all()?;
        let initialize = !names(&root, 64)?
            .iter()
            .any(|name| name == "incarnation.json");
        Ok((Self::open_under(vault, root, initialize)?, leader))
    }

    pub(super) fn open(vault: &Vault) -> Result<Self> {
        Self::open_under(vault, Self::root(vault, false)?, false)
    }

    fn open_under(vault: &Vault, root: File, create: bool) -> Result<Self> {
        let profile = profile(vault)?;
        let scopes = directory(&root, "scopes", create, true)?;
        let prepared = directory(&root, "prepared", create, true)?;
        let limits = profile.limits;
        Ok(Self {
            root,
            scopes,
            prepared,
            profile,
            limits,
        })
    }

    pub(super) fn socket(&self, data: bool) -> PathBuf {
        descriptor_path(&self.root).join(if data { "data.sock" } else { "authority.sock" })
    }

    pub(super) fn preparation_lock(&self, exclusive: bool) -> Result<File> {
        let result = lock(
            &self.root,
            "prepare.lock",
            if exclusive {
                FlockOperation::NonBlockingLockExclusive
            } else {
                FlockOperation::LockShared
            },
        );
        preparation_lock_result(result)
    }

    pub(super) fn read_preparations(&self) -> Result<File> {
        preparation_lock_result(lock(
            &self.root,
            "prepare.lock",
            FlockOperation::NonBlockingLockShared,
        ))
    }

    fn budget_lock(&self) -> Result<File> {
        lock(
            &self.root,
            "preparation-budget.lock",
            FlockOperation::LockExclusive,
        )
    }

    fn reserve_preparation(
        &self,
        name: &str,
        bytes: u64,
        limits: PreparationLimits,
    ) -> Result<File> {
        let _budget = self.budget_lock()?;
        check_budget(&self.prepared, name, bytes, limits, true)?;
        fs::mkdirat(&self.prepared, name, Mode::RWXU)?;
        let directory = directory(&self.prepared, name, false, true)?;
        install_allocation(&directory, bytes, Install::Append)?;
        self.prepared.sync_all()?;
        Ok(directory)
    }

    pub(super) fn staging(
        &self,
        bytes: u64,
        limits: PreparationLimits,
    ) -> Result<StagingAllocation> {
        let preparations = self.preparation_lock(false)?;
        let parent = self.prepared.try_clone()?;
        let root = self.root.try_clone()?;
        let name = format!(".partial-{}", Uuid::new_v4());
        let directory = self.reserve_preparation(&name, bytes, limits)?;
        Ok(StagingAllocation {
            directory,
            parent,
            root,
            name,
            limits,
            _preparations: preparations,
        })
    }

    pub(super) fn prepare(
        &self,
        request: Preparation,
        source_path: &Path,
        limits: PreparationLimits,
    ) -> Result<Prepared> {
        self.prepare_file(request, source(source_path)?, Some(source_path), limits)
    }

    pub(super) fn prepare_file(
        &self,
        request: Preparation,
        mut source: File,
        source_path: Option<&Path>,
        limits: PreparationLimits,
    ) -> Result<Prepared> {
        request.validate()?;
        source.rewind()?;
        let before = source.metadata()?;
        let _lock = self.preparation_lock(false)?;
        let allocated = source.metadata()?.len().min(request.grant.maximum_bytes);
        let id = PreparationId(Uuid::new_v4());
        let scratch = format!(".partial-{id}");
        let directory = self.reserve_preparation(&scratch, allocated, limits)?;
        publication_boundary("custody-preparing");
        let mut output = create_file(&directory, "payload")?;
        io::copy(&mut Read::by_ref(&mut source).take(allocated), &mut output)?;
        match source.read_exact(&mut [0]) {
            Ok(()) => {
                return Err(failure(
                    FailureKind::Conflict,
                    "Preparation exceeds its byte allowance or grew after admission",
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {}
            Err(error) => return Err(error.into()),
        }
        output.set_permissions(Permissions::from_mode(0o400))?;
        sync(&output, "payload-sync")?;
        drop(output);
        let evidence = Evidence::measure(read_immutable(&directory, "payload")?)?;
        source.rewind()?;
        let verified = Evidence::measure((&source).take(allocated + 1))?;
        let after = source.metadata()?;
        let current = source_path
            .map(|path| Ok::<_, Error>(self::source(path)?.metadata()?))
            .transpose()?;
        if evidence != verified
            || evidence.size != before.len()
            || current.is_some_and(|current| {
                before.dev() != current.dev() || before.ino() != current.ino()
            })
            || before.len() != after.len()
            || before.mtime() != after.mtime()
            || before.mtime_nsec() != after.mtime_nsec()
            || before.ctime() != after.ctime()
            || before.ctime_nsec() != after.ctime_nsec()
        {
            return Err(failure(
                FailureKind::Conflict,
                "Acquisition source changed while copying",
            ));
        }
        let prepared = Prepared {
            id,
            request,
            evidence,
        };
        write_record(&directory, "prepared.json", &prepared)?;
        directory.sync_all()?;
        let _budget = self.budget_lock()?;
        fs::renameat_with(
            &self.prepared,
            scratch.as_str(),
            &self.prepared,
            id.to_string(),
            RenameFlags::NOREPLACE,
        )?;
        publication_boundary("custody-prepared-installed");
        self.prepared.sync_all()?;
        publication_boundary("custody-prepared");
        Ok(prepared)
    }

    pub(super) fn prepared_record(&self, id: PreparationId) -> Result<(File, Prepared)> {
        let directory = directory(&self.prepared, &id.to_string(), false, true)?;
        let record: Prepared = decode(&small(read_immutable(&directory, "prepared.json")?)?)?;
        record.request.validate()?;
        if record.id != id {
            return Err(Error::msg("Prepared payload identity differs"));
        }
        Ok((directory, record))
    }

    pub(super) fn verify_prepared(&self, id: PreparationId) -> Result<Prepared> {
        let (directory, prepared) = self.prepared_record(id)?;
        self.verify_payload(&directory, &prepared)?;
        Ok(prepared)
    }

    pub(super) fn verify_payload(&self, directory: &File, prepared: &Prepared) -> Result<File> {
        let mut payload = read_immutable(directory, "payload")?;
        if payload.metadata()?.len() != prepared.evidence.size
            || prepared.evidence.size > prepared.request.grant.maximum_bytes
            || Evidence::measure(&payload)? != prepared.evidence
        {
            return Err(Error::msg("Prepared payload failed fixity"));
        }
        payload.sync_all()?;
        directory.sync_all()?;
        self.prepared.sync_all()?;
        payload.rewind()?;
        Ok(payload)
    }

    pub(super) fn verified_payload(&self, exact: &Prepared) -> Result<File> {
        let (directory, prepared) = self.prepared_record(exact.id)?;
        if prepared != *exact {
            return Err(failure(
                FailureKind::Integrity,
                "Accepted preparation contradicts custody",
            ));
        }
        self.verify_payload(&directory, exact)
    }

    pub(super) fn release_payload(&self, exact: &Prepared) -> Result<()> {
        let id = exact.id;
        let name = id.to_string();
        let discard = format!(".discard-{id}");
        match directory(&self.prepared, &name, false, true) {
            Ok(_) => {
                self.verified_payload(exact)?;
            }
            Err(error) if is_missing(&error) => {}
            Err(error) => return Err(error),
        }
        let _budget = self.budget_lock()?;
        for name in [&name, &discard] {
            match directory(&self.prepared, name, false, true) {
                Ok(_) => self.remove_preparation(name)?,
                Err(error) if is_missing(&error) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    pub(super) fn remove_preparation(&self, name: &str) -> Result<()> {
        let discard;
        let name = if !name.starts_with('.') {
            discard = format!(".discard-{name}");
            fs::renameat_with(
                &self.prepared,
                name,
                &self.prepared,
                discard.as_str(),
                RenameFlags::NOREPLACE,
            )?;
            self.prepared.sync_all()?;
            &discard
        } else {
            name
        };
        let directory = directory(&self.prepared, name, false, true)?;
        let names = names(&directory, 8)?;
        // Only unlink this format's private files; never walk an unexpected tree.
        for file in &names {
            if !matches!(
                file.as_str(),
                "payload" | "prepared.json" | "allocation.json"
            ) && !file.starts_with(".write-")
            {
                return Err(Error::msg("Unrecognised preparation evidence"));
            }
            open_regular(&directory, file, OFlags::RDONLY)?;
        }
        for file in names {
            fs::unlinkat(&directory, file, AtFlags::empty())?;
            publication_boundary("custody-release-unlinked");
        }
        fs::unlinkat(&self.prepared, name, AtFlags::REMOVEDIR)?;
        self.prepared.sync_all()?;
        Ok(())
    }
}

fn install_allocation(directory: &File, bytes: u64, mode: Install) -> Result<()> {
    write(
        directory,
        "allocation.json",
        &serde_json::to_vec(&bytes)?,
        mode,
    )
}

fn check_budget(
    parent: &File,
    replaced: &str,
    bytes: u64,
    limits: PreparationLimits,
    creating: bool,
) -> Result<()> {
    let mut charged = bytes.saturating_add(PREPARATION_METADATA);
    let mut pending = charged;
    for (index, entry) in entries(parent)?.enumerate() {
        if index + usize::from(creating) >= limits.entries {
            return Err(failure(
                FailureKind::Capacity,
                "Custody preparation entry limit reached",
            ));
        }
        let name = entry?;
        if name == replaced {
            continue;
        }
        let directory = directory(parent, &name, false, true)?;
        let charge = match read_immutable(&directory, "allocation.json") {
            Ok(file) => decode::<u64>(&small(file)?)?,
            Err(error) if is_missing(&error) => {
                match open_regular(&directory, "payload", OFlags::RDONLY) {
                    Ok(payload) => payload.metadata()?.len(),
                    Err(error) if is_missing(&error) => 0,
                    Err(error) => return Err(error),
                }
            }
            Err(error) => return Err(error),
        };
        charged = charged
            .saturating_add(PREPARATION_METADATA)
            .saturating_add(charge);
        if name.starts_with(".partial-") {
            pending = pending.saturating_add(charge);
        }
    }
    if charged > limits.charged_bytes {
        return Err(failure(
            FailureKind::Capacity,
            "Custody preparation byte limit reached",
        ));
    }
    let space = fs::fstatvfs(parent)?;
    if space.f_bavail.saturating_mul(space.f_frsize)
        < pending.saturating_add(limits.minimum_free_bytes)
    {
        return Err(failure(
            FailureKind::Capacity,
            "Custody filesystem lacks preparation headroom",
        ));
    }
    Ok(())
}

fn is_missing(error: &Error) -> bool {
    error.downcast_ref::<rustix::io::Errno>() == Some(&rustix::io::Errno::NOENT)
}

fn preparation_lock_result(result: Result<File>) -> Result<File> {
    result.map_err(|error| {
        if error.downcast_ref::<rustix::io::Errno>() == Some(&rustix::io::Errno::WOULDBLOCK) {
            return failure(
                FailureKind::Busy,
                "Custody preparation lock temporarily unavailable",
            );
        }
        error
    })
}

#[cfg(test)]
mod tests;
mod zfs;

pub(super) fn profile(vault: &Vault) -> Result<Profile> {
    owned(&vault.root, false)?;
    let mount = fs::statx(&vault.root, "", AtFlags::EMPTY_PATH, fs::StatxFlags::MNT_ID)?;
    if !fs::StatxFlags::from_bits_retain(mount.stx_mask).contains(fs::StatxFlags::MNT_ID) {
        return Err(Error::msg("Cannot identify the custody mount"));
    }
    let mounts = std::fs::read_to_string("/proc/self/mountinfo")?;
    let id = mount.stx_mnt_id.to_string();
    let entry = mounts
        .lines()
        .find(|line| line.split(' ').next() == Some(id.as_str()))
        .ok_or_else(|| Error::msg("Cannot identify the custody mount profile"))?;
    let (left, right) = entry
        .split_once(" - ")
        .ok_or_else(|| Error::msg("Invalid mount profile"))?;
    let columns: Vec<_> = left.split_ascii_whitespace().collect();
    let superblock: Vec<_> = right.split_ascii_whitespace().collect();
    if columns.len() < 6
        || superblock.len() != 3
        || !columns[5].split(',').any(|value| value == "rw")
        || columns[5]
            .split(',')
            .chain(superblock[2].split(','))
            .any(|value| matches!(value, "nobarrier" | "barrier=0"))
    {
        return Err(Error::msg(
            "Unsupported custody mount: a local writable block filesystem with barriers is required",
        ));
    }
    let machine = std::fs::read_to_string("/etc/machine-id")?;
    if machine.trim().len() != 32 || !machine.trim().bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(Error::msg("A stable custody host identity is required"));
    }
    let (device, zfs_identity) = match superblock[0] {
        "btrfs" | "ext4" | "xfs" if superblock[1].starts_with("/dev/") => {
            (local_block_stack(superblock[1], superblock[0])?, None)
        }
        "zfs" if columns[3] == "/" => {
            let stack = zfs::inspect(superblock[1], columns[4], &vault.root)?;
            (stack.observations, Some(stack.identity))
        }
        _ => {
            return Err(Error::msg(
                "Unsupported custody mount: a local writable block filesystem with barriers is required",
            ));
        }
    };
    Ok(Profile {
        format: 3,
        vault: vault.identity().urn().into(),
        host: digest(machine.trim().as_bytes()),
        mount: digest(format!("{} {right} {device}", columns[3..6].join(" ")).as_bytes()),
        filesystem: superblock[0].into(),
        zfs_identity,
        limits: PreparationLimits::local()?,
    })
}

fn local_block_stack(source: &str, filesystem: &str) -> Result<String> {
    let unsupported =
        || Error::msg("Unsupported custody mount: cannot verify a single local block device");
    let source = Path::new(source);
    let device = source.metadata().map_err(|_| unsupported())?;
    if !device.file_type().is_block_device() {
        return Err(unsupported());
    }
    let major = fs::major(device.rdev());
    let minor = fs::minor(device.rdev());
    let mut node = PathBuf::from(format!("/sys/dev/block/{major}:{minor}"))
        .canonicalize()
        .map_err(|_| unsupported())?;
    // Hosted process-crash tests use a disposable ext4 loop mount. The
    // fault build cannot serve qualified custody, and normal builds never
    // admit a loop device, even with this environment variable set.
    #[cfg(feature = "custody-fault-injection")]
    if filesystem == "ext4" && std::env::var("STASHD_TEST_CUSTODY_LOOP").as_deref() == Ok("1") {
        let backing = node.join("loop/backing_file");
        if backing.is_file() {
            return Ok(format!(
                "process-crash-loop:{}:{}",
                node.display(),
                std::fs::read_to_string(backing)?.trim_end()
            ));
        }
    }
    let selected = node.file_name().ok_or_else(unsupported)?;
    let mut identity = String::new();
    if filesystem == "btrfs" {
        let filesystem = std::fs::read_dir("/sys/fs/btrfs")?
            .filter_map(|entry| {
                let path = entry.ok()?.path();
                path.join("devices").join(selected).exists().then_some(path)
            })
            .next()
            .ok_or_else(unsupported)?;
        if std::fs::read_dir(filesystem.join("devices"))?.count() != 1 {
            return Err(unsupported());
        }
        identity.push_str(
            filesystem
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(unsupported)?,
        );
    }
    for _ in 0..8 {
        if node.join("partition").exists() {
            let part = std::fs::read_to_string(node.join("partition"))?;
            identity.push_str(part.trim());
            node = node.parent().ok_or_else(unsupported)?.to_owned();
        }
        if node.join("dm").exists() {
            let uuid = std::fs::read_to_string(node.join("dm/uuid"))?;
            if !uuid.starts_with("CRYPT-") {
                return Err(unsupported());
            }
            identity.push_str(uuid.trim());
            let mut slaves = std::fs::read_dir(node.join("slaves"))?;
            let slave = slaves.next().transpose()?.ok_or_else(unsupported)?;
            if slaves.next().is_some() {
                return Err(unsupported());
            }
            node = slave.path().canonicalize()?;
            continue;
        }
        // The initial deployable profile is deliberately narrow: native PCIe NVMe.
        // Fail closed for loop, network block, multipath and unverified virtual stacks.
        let transport = node
            .ancestors()
            .find_map(|path| std::fs::read_to_string(path.join("transport")).ok());
        if transport.as_deref().map(str::trim) != Some("pcie") {
            return Err(unsupported());
        }
        let wwid = std::fs::read_to_string(node.join("wwid"))?;
        if wwid.trim().is_empty() {
            return Err(unsupported());
        }
        identity.push_str(wwid.trim());
        return Ok(identity);
    }
    Err(unsupported())
}

pub(super) const SYNCHRONIZED: &str = "synchronized-local";
pub(super) const PROOF: &str = "process-crash-proof";

// Evidence is an optional report about the installation, not permission to
// acknowledge bytes. Only normal authorities can offer synchronized custody.
#[derive(Clone, Copy)]
pub(super) enum Admission {
    Proof,
    Supported {
        operator_claim: Option<&'static str>,
    },
}

impl Admission {
    pub(super) fn durability(self) -> &'static str {
        match self {
            Self::Proof => PROOF,
            Self::Supported { .. } => SYNCHRONIZED,
        }
    }

    pub(super) fn operator_claim(self) -> Option<&'static str> {
        match self {
            Self::Proof => None,
            Self::Supported { operator_claim } => operator_claim,
        }
    }
}

impl Profile {
    pub(super) fn recheck(&self, vault: &Vault) -> Result<()> {
        if self.zfs_identity.is_some() && !profile(vault).is_ok_and(|live| live == *self) {
            return Err(failure(
                FailureKind::Uncertain,
                "ZFS storage profile changed or unavailable; restart and reconcile",
            ));
        }
        Ok(())
    }

    pub(super) fn vault(&self) -> &str {
        &self.vault
    }
    pub(super) fn writer_identity(&self, admission: Admission) -> String {
        match admission {
            Admission::Proof if self.zfs_identity.is_some() => {
                digest(format!("zfs-lab:{}:{}", self.host, self.mount).as_bytes())
            }
            Admission::Proof => self.host.clone(),
            Admission::Supported { .. } => {
                let storage = self.zfs_identity.as_ref().unwrap_or(&self.mount);
                digest(format!("local:{}:{storage}", self.host).as_bytes())
            }
        }
    }

    pub(super) fn owns_journal(&self, admission: Admission, host: &str, durability: &str) -> bool {
        // A legacy attested journal stored only the machine identity. Require
        // its original matching evidence once before binding it to storage.
        if admission.operator_claim() == Some(durability) {
            return host == self.host;
        }
        durability == admission.durability() && host == self.writer_identity(admission)
    }

    pub(super) fn admit(&self, path: Option<&Path>, proof: bool) -> Result<Admission> {
        if proof {
            if path.is_none() && cfg!(feature = "custody-fault-injection") {
                return Ok(Admission::Proof);
            }
            return Err(Error::msg(
                "Proof mode requires a custody fault build and no qualification",
            ));
        }
        let operator_claim = path.map(|path| self.validate_claim(path)).transpose()?;
        if cfg!(feature = "publication-fault-injection") {
            return Err(Error::msg(
                "Fault-injection builds cannot serve qualified or normal custody; use --proof for disposable tests",
            ));
        }
        Ok(Admission::Supported { operator_claim })
    }

    fn validate_claim(&self, path: &Path) -> Result<&'static str> {
        if !path.is_absolute() {
            return Err(Error::msg(
                "Custody qualification requires an absolute path",
            ));
        }
        let file = source(path)?;
        owned(&file, true)?;
        let qualification: Qualification = decode(&small(file)?)?;
        let valid = |value: &str| !value.trim().is_empty() && value.len() <= 1024;
        if qualification.profile != *self
            || !valid(&qualification.process_crash)
            || !valid(&qualification.simulated_storage_failure)
            || !valid(&qualification.abrupt_host_restart)
            || qualification
                .power_loss
                .as_deref()
                .is_some_and(|reference| !valid(reference))
        {
            return Err(Error::msg(
                "Custody qualification does not match this Vault, host and mount",
            ));
        }
        Ok(if qualification.power_loss.is_some() {
            "attested-power-loss"
        } else {
            "attested-abrupt-host-restart"
        })
    }
}

pub(super) fn sync_vault(vault: &Vault, path: &Path) -> Result<()> {
    for name in ["identity.json", "ocfl_layout.json", "0=ocfl_1.1"] {
        let file = super::super::open_regular(&vault.root, name)?;
        owned(&file, false)?;
        if file.metadata()?.nlink() != 1 {
            return Err(Error::msg("Custody requires single-link Vault metadata"));
        }
        file.sync_all()?;
    }
    vault.root.sync_all()?;
    // The deployment must provide an already durable ancestor path.
    let path = path.canonicalize()?;
    if let Some(parent) = path.parent() {
        File::open(parent)?.sync_all()?;
    }
    Ok(())
}

fn owned(file: &File, private: bool) -> Result<()> {
    let metadata = file.metadata()?;
    let forbidden = if private { 0o077 } else { 0o022 };
    if metadata.uid() != rustix::process::geteuid().as_raw() || metadata.mode() & forbidden != 0 {
        return Err(Error::msg(
            "Custody storage must be confined to the service account",
        ));
    }
    Ok(())
}

pub(super) fn directory(parent: &File, name: &str, create: bool, private: bool) -> Result<File> {
    if create {
        match fs::mkdirat(parent, name, Mode::RWXU) {
            Ok(()) | Err(rustix::io::Errno::EXIST) => {}
            Err(error) => return Err(error.into()),
        }
        parent.sync_all()?;
    }
    let file = File::from(fs::openat2(
        parent,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        RESOLVE,
    )?);
    owned(&file, private)?;
    Ok(file)
}

pub(super) fn names(directory: &File, limit: usize) -> Result<Vec<String>> {
    let mut names = Vec::new();
    for name in entries(directory)? {
        if names.len() == limit {
            return Err(Error::msg("Custody directory exceeds supported entries"));
        }
        names.push(name?);
    }
    names.sort_unstable();
    Ok(names)
}

pub(super) fn entries(directory: &File) -> Result<impl Iterator<Item = Result<String>>> {
    Ok(
        fs::Dir::read_from(directory)?.filter_map(|entry| match entry {
            Ok(entry) if matches!(entry.file_name().to_bytes(), b"." | b"..") => None,
            Ok(entry) => Some(
                entry
                    .file_name()
                    .to_str()
                    .map(str::to_owned)
                    .map_err(Into::into),
            ),
            Err(error) => Some(Err(error.into())),
        }),
    )
}

fn open_regular(parent: &File, name: &str, flags: OFlags) -> Result<File> {
    let mode = if flags.contains(OFlags::CREATE) {
        Mode::RUSR | Mode::WUSR
    } else {
        Mode::empty()
    };
    let file = File::from(fs::openat2(
        parent,
        name,
        flags | OFlags::CLOEXEC | OFlags::NONBLOCK,
        mode,
        RESOLVE,
    )?);
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(Error::msg("Custody requires a single-link regular file"));
    }
    owned(&file, true)?;
    Ok(file)
}

fn read_immutable(parent: &File, name: &str) -> Result<File> {
    let file = open_regular(parent, name, OFlags::RDONLY)?;
    if file.metadata()?.mode() & 0o222 != 0 {
        return Err(Error::msg(
            "Custody evidence must be immutable to cooperating writers",
        ));
    }
    Ok(file)
}

fn create_file(parent: &File, name: &str) -> Result<File> {
    open_regular(parent, name, OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL)
}

fn lock(parent: &File, name: &str, operation: FlockOperation) -> Result<File> {
    let file = open_regular(parent, name, OFlags::RDWR | OFlags::CREATE)?;
    fs::flock(&file, operation)?;
    Ok(file)
}

fn source(path: &Path) -> Result<File> {
    if !path.is_absolute() {
        return Err(Error::msg("Custody source requires an absolute path"));
    }
    let file = File::from(fs::openat2(
        CWD,
        path,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )?);
    if !file.metadata()?.is_file() {
        return Err(Error::msg("Custody source must be a regular file"));
    }
    Ok(file)
}

fn small(file: File) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take((RECORD_LIMIT + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > RECORD_LIMIT {
        return Err(Error::msg("Custody record exceeds supported size"));
    }
    Ok(bytes)
}

pub(super) fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    crate::json::decode(bytes)?;
    Ok(serde_json::from_slice(bytes)?)
}

pub(super) fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha512::digest(bytes))
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    body: String,
    sha512: String,
}

pub(super) fn read_record<T: DeserializeOwned>(
    directory: &File,
    name: &str,
) -> Result<(T, String)> {
    let file = read_immutable(directory, name)?;
    let encoded = small(file.try_clone()?)?;
    let envelope: Envelope = decode(&encoded)?;
    if digest(envelope.body.as_bytes()) != envelope.sha512 {
        return Err(Error::msg("Custody record checksum differs"));
    }
    file.sync_all()?;
    Ok((decode(envelope.body.as_bytes())?, envelope.sha512))
}

fn write_record(directory: &File, name: &str, record: &impl Serialize) -> Result<()> {
    write(
        directory,
        name,
        &serde_json::to_vec(record)?,
        Install::Append,
    )
}

#[derive(Clone, Copy)]
pub(super) enum Install {
    Append,
    Accept,
    Replace,
}

pub(super) fn install(
    directory: &File,
    name: &str,
    record: &impl Serialize,
    mode: Install,
) -> Result<String> {
    let body = serde_json::to_string(record)?;
    let sha512 = digest(body.as_bytes());
    let envelope = Envelope {
        body,
        sha512: sha512.clone(),
    };
    write(directory, name, &serde_json::to_vec(&envelope)?, mode)?;
    Ok(sha512)
}

fn write(directory: &File, name: &str, bytes: &[u8], mode: Install) -> Result<()> {
    if bytes.len() > RECORD_LIMIT {
        return Err(Error::msg("Custody record exceeds supported size"));
    }
    let mut temp = tempfile::Builder::new()
        .prefix(".write-")
        .tempfile_in(descriptor_path(directory))?;
    temp.write_all(bytes)?;
    temp.as_file()
        .set_permissions(Permissions::from_mode(0o400))?;
    if matches!(mode, Install::Accept) {
        publication_boundary("custody-decision-staged");
        sync(temp.as_file(), "journal-file-sync")?;
    } else {
        temp.as_file().sync_all()?;
    }
    let flags = if matches!(mode, Install::Replace) {
        RenameFlags::empty()
    } else {
        RenameFlags::NOREPLACE
    };
    fs::renameat_with(
        directory,
        temp.path().file_name().expect("temporary filename"),
        directory,
        name,
        flags,
    )?;
    if matches!(mode, Install::Accept) {
        publication_boundary("custody-decision-installed");
        sync(directory, "journal-directory-sync")?;
    } else {
        directory.sync_all()?;
    }
    Ok(())
}

fn sync(file: &File, point: &str) -> Result<()> {
    if cfg!(feature = "custody-fault-injection")
        && std::env::var("STASHD_CUSTODY_FAIL").as_deref() == Ok(point)
    {
        return Err(io::Error::other(format!("Injected {point} failure")).into());
    }
    file.sync_all()?;
    Ok(())
}
