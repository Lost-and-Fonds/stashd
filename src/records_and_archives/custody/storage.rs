use std::fs::{File, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use laravel::{Error, Result};
use rustix::fs::{self, AtFlags, CWD, FlockOperation, Mode, OFlags, RenameFlags, ResolveFlags};
use rustix::time::{ClockId, clock_gettime};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha512};
use uuid::Uuid;

use super::{Preparation, Prepared};
use crate::records_and_archives::{Evidence, Vault, descriptor_path, publication_boundary};

pub(super) const RECORD_LIMIT: usize = 64 * 1024;
const PRIVATE: &str = "stashd-custody";
const RESOLVE: ResolveFlags = ResolveFlags::BENEATH
    .union(ResolveFlags::NO_SYMLINKS)
    .union(ResolveFlags::NO_XDEV);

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
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Qualification {
    profile: Profile,
    restart_evidence: String,
}

pub(super) struct Storage {
    pub(super) root: File,
    pub(super) scopes: File,
    pub(super) prepared: File,
    pub(super) profile: Profile,
}

impl Storage {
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
        Ok(Self {
            root,
            scopes,
            prepared,
            profile,
        })
    }

    pub(super) fn socket(&self) -> PathBuf {
        descriptor_path(&self.root).join("authority.sock")
    }

    pub(super) fn preparation_lock(&self, exclusive: bool) -> Result<File> {
        lock(
            &self.root,
            "prepare.lock",
            if exclusive {
                FlockOperation::NonBlockingLockExclusive
            } else {
                FlockOperation::LockShared
            },
        )
    }

    pub(super) fn prepare(&self, request: Preparation, source_path: &Path) -> Result<Prepared> {
        request.validate()?;
        let mut source = source(source_path)?;
        let _lock = self.preparation_lock(false)?;
        let id = Uuid::new_v4();
        let scratch = format!(".partial-{id}");
        fs::mkdirat(&self.prepared, scratch.as_str(), Mode::RWXU)?;
        let directory = directory(&self.prepared, &scratch, false, true)?;
        publication_boundary("custody-preparing");
        let mut output = create_file(&directory, "payload")?;
        io::copy(
            &mut Read::by_ref(&mut source).take(request.grant.maximum_bytes),
            &mut output,
        )?;
        match source.read_exact(&mut [0]) {
            Ok(()) => return Err(Error::msg("Preparation exceeds its byte allowance")),
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {}
            Err(error) => return Err(error.into()),
        }
        output.set_permissions(Permissions::from_mode(0o400))?;
        sync(&output, "payload-sync")?;
        drop(output);
        let evidence = Evidence::measure(read_immutable(&directory, "payload")?)?;
        let prepared = Prepared {
            id,
            request,
            evidence,
        };
        write_record(&directory, "prepared.json", &prepared)?;
        directory.sync_all()?;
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

    pub(super) fn prepared_record(&self, id: Uuid) -> Result<(File, Prepared)> {
        let directory = directory(&self.prepared, &id.to_string(), false, true)?;
        let record: Prepared = decode(&small(read_immutable(&directory, "prepared.json")?)?)?;
        record.request.validate()?;
        if record.id != id {
            return Err(Error::msg("Prepared payload identity differs"));
        }
        Ok((directory, record))
    }

    pub(super) fn verify_prepared(&self, id: Uuid) -> Result<Prepared> {
        let (directory, prepared) = self.prepared_record(id)?;
        let payload = read_immutable(&directory, "payload")?;
        if payload.metadata()?.len() != prepared.evidence.size
            || prepared.evidence.size > prepared.request.grant.maximum_bytes
            || Evidence::measure(&payload)? != prepared.evidence
        {
            return Err(Error::msg("Prepared payload failed fixity"));
        }
        payload.sync_all()?;
        directory.sync_all()?;
        self.prepared.sync_all()?;
        Ok(prepared)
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
            if file != "payload" && file != "prepared.json" && !file.starts_with(".write-") {
                return Err(Error::msg("Unrecognised preparation evidence"));
            }
            open_regular(&directory, file, OFlags::RDONLY)?;
        }
        for file in names {
            fs::unlinkat(&directory, file, AtFlags::empty())?;
        }
        fs::unlinkat(&self.prepared, name, AtFlags::REMOVEDIR)?;
        self.prepared.sync_all()?;
        Ok(())
    }
}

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
        || !matches!(superblock[0], "btrfs" | "ext4" | "xfs")
        || !superblock[1].starts_with("/dev/")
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
    Ok(Profile {
        format: 1,
        vault: vault.identity().urn().into(),
        host: digest(machine.trim().as_bytes()),
        mount: digest(format!("{} {right}", columns[3..6].join(" ")).as_bytes()),
        filesystem: superblock[0].into(),
    })
}

impl Profile {
    pub(super) fn vault(&self) -> &str {
        &self.vault
    }
    pub(super) fn host(&self) -> &str {
        &self.host
    }

    pub(super) fn qualify(&self, path: Option<&Path>, proof: bool) -> Result<&'static str> {
        if proof && path.is_none() && cfg!(feature = "custody-fault-injection") {
            return Ok("process-crash-proof");
        }
        let path = path
            .filter(|path| path.is_absolute() && !proof)
            .ok_or_else(|| Error::msg("Custody requires a deployment qualification; no durable acknowledgement is available"))?;
        let file = source(path)?;
        owned(&file, true)?;
        let qualification: Qualification = decode(&small(file)?)?;
        if qualification.profile != *self
            || qualification.restart_evidence.trim().is_empty()
            || qualification.restart_evidence.len() > 1024
        {
            return Err(Error::msg(
                "Custody qualification does not match this Vault, host and mount",
            ));
        }
        Ok("qualified")
    }
}

pub(super) fn sync_vault(vault: &Vault, path: &Path) -> Result<()> {
    for name in ["identity.json", "ocfl_layout.json", "0=ocfl_1.1"] {
        open_regular(&vault.root, name, OFlags::RDONLY)?.sync_all()?;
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
    for entry in fs::Dir::read_from(directory)? {
        let entry = entry?;
        let name = entry.file_name().to_str()?;
        if name == "." || name == ".." {
            continue;
        }
        if names.len() == limit {
            return Err(Error::msg("Custody directory exceeds supported entries"));
        }
        names.push(name.to_owned());
    }
    names.sort_unstable();
    Ok(names)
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
