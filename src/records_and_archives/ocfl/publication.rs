use std::collections::{BTreeMap, btree_map::Entry};
use std::fs::{self, File};
use std::io::{self, Seek, Write};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use jiff::Timestamp;
use laravel::{Error, Result};
use rustix::fs::{
    CWD, FlockOperation, Mode, OFlags, RenameFlags, ResolveFlags, flock, mkdirat, openat2,
    renameat_with,
};

use super::{
    Evidence, INVENTORY, INVENTORY_LIMIT, Inventory, OBJECT_MARKER, Revision, SIDECAR, Version,
    acknowledged, sha512, validate_inventory, verify_file, verify_manifest,
};
use crate::records_and_archives::{
    Vault, confined_open, descriptor_path, directory_names, object_path, read_small,
};

pub(in crate::records_and_archives) enum Payload {
    Acquired { file: File, evidence: Evidence },
    Record(Vec<u8>),
}

impl Payload {
    pub fn evidence(&self) -> Result<&Evidence> {
        match self {
            Self::Acquired { evidence, .. } => Ok(evidence),
            Self::Record(_) => Err(Error::msg("Expected an acquired byte stream")),
        }
    }

    pub fn acquire(path: &Path) -> Result<Self> {
        let mut source = open_source(path)?;
        let before = source.metadata()?;
        let mut file = tempfile::tempfile()?;
        io::copy(&mut source, &mut file)?;
        file.rewind()?;
        let evidence = Evidence::measure(&mut file)?;
        source.rewind()?;
        let reread = Evidence::measure(&mut source)?;
        let after = source.metadata()?;
        let current = open_source(path)?.metadata()?;
        if before.dev() != current.dev()
            || before.ino() != current.ino()
            || before.len() != after.len()
            || before.len() != evidence.size
            || evidence != reread
            || before.mtime() != after.mtime()
            || before.mtime_nsec() != after.mtime_nsec()
            || before.ctime() != after.ctime()
            || before.ctime_nsec() != after.ctime_nsec()
        {
            return Err(Error::msg("Acquisition source changed while copying"));
        }
        file.rewind()?;
        Ok(Self::Acquired { file, evidence })
    }
}

fn open_source(path: &Path) -> Result<File> {
    if !path.is_absolute() {
        return Err(Error::msg(
            "An absolute local acquisition source is required",
        ));
    }
    let file = File::from(openat2(
        CWD,
        path,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )?);
    if !file.metadata()?.is_file() {
        return Err(Error::msg("Acquisition source must be a regular file"));
    }
    Ok(file)
}

pub(in crate::records_and_archives) struct Publication<'a> {
    pub vault: &'a Vault,
    _lock: File,
}

impl Vault {
    pub(in crate::records_and_archives) fn publication(&self) -> Result<Publication<'_>> {
        Ok(Publication {
            vault: self,
            _lock: self.lock_publication()?,
        })
    }

    pub(in crate::records_and_archives) fn lock_publication(&self) -> Result<File> {
        let transactions = self.transaction_directory()?;
        // The same stable inode is used by PHP Core's preservation transactions.
        let lock = File::from(openat2(
            &transactions,
            "authority.lock",
            OFlags::CREATE | OFlags::RDWR | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::RUSR | Mode::WUSR,
            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
        )?);
        if !lock.metadata()?.is_file() {
            return Err(Error::msg("Invalid Vault authority file"));
        }
        flock(&lock, FlockOperation::LockExclusive)?;
        Ok(lock)
    }

    pub(in crate::records_and_archives) fn transaction_directory(&self) -> Result<File> {
        let extensions = directory(&self.root, "extensions")?;
        directory(&extensions, "stashd-transactions")
    }
}

impl Publication<'_> {
    pub fn write_snapshot(
        &self,
        id: &str,
        files: BTreeMap<String, Payload>,
        validate_previous: impl FnOnce(Option<Version>) -> Result<()>,
    ) -> Result<Version> {
        let object = object_path(id)?;
        let mut directory_handle = self.vault.root.try_clone()?;
        for part in object.split('/') {
            directory_handle = directory(&directory_handle, part)?;
        }
        let names = directory_names(&directory_handle)?;
        let mut inventory = if names.is_empty() || names == [OBJECT_MARKER] {
            validate_previous(None)?;
            let root = descriptor_path(&directory_handle);
            if names.is_empty() {
                fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(root.join(OBJECT_MARKER))?
                    .write_all(b"ocfl_object_1.1\n")?;
            } else if read_small(&directory_handle, OBJECT_MARKER, 30)? != b"ocfl_object_1.1\n" {
                return Err(Error::msg("Invalid uncommitted Object declaration"));
            }
            Inventory {
                id: id.into(),
                spec: "https://ocfl.io/1.1/spec/#inventory".into(),
                head: String::new(),
                digest_algorithm: "sha512".into(),
                content_directory: "content".into(),
                manifest: BTreeMap::new(),
                versions: BTreeMap::new(),
                extra: BTreeMap::new(),
            }
        } else {
            let (inventory, issues) = acknowledged(id, &directory_handle)?;
            if !issues.is_empty() || !inventory.extra.is_empty() {
                return Err(Error::msg("Object publication requires reconciliation"));
            }
            verify_manifest(&directory_handle, &inventory)?;
            validate_previous(Some(inventory.head.parse()?))?;
            inventory
        };
        let version = Version::successor(inventory.head.parse().ok())?;
        inventory.head = version.to_string();

        let root = descriptor_path(&directory_handle);
        let stage = tempfile::Builder::new()
            .prefix(&format!("{version}.tmp-"))
            .tempdir_in(&root)?;
        let stage_handle = File::open(stage.path())?;
        let mut state = BTreeMap::<String, Vec<String>>::new();
        for (logical, payload) in files {
            let (mut input, digest): (Box<dyn io::Read>, String) = match payload {
                Payload::Acquired { file, evidence } => (Box::new(file), evidence.digest),
                Payload::Record(bytes) => {
                    let digest = sha512(&bytes);
                    (Box::new(io::Cursor::new(bytes)), digest)
                }
            };
            if let Entry::Vacant(entry) = inventory.manifest.entry(digest.clone()) {
                let physical = format!("content/{logical}");
                let staged = stage.path().join(&physical);
                fs::create_dir_all(staged.parent().expect("a child in the staging directory"))?;
                let mut output = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(staged)?;
                io::copy(&mut input, &mut output)?;
                drop(output);
                verify_file(&stage_handle, &physical, &digest)?;
                entry.insert(vec![format!("{version}/{physical}")]);
            }
            state.entry(digest).or_default().push(logical);
        }
        boundary("staged-content");
        inventory.versions.insert(
            version.to_string(),
            Revision {
                // PHP's inventory writer normalizes every timestamp to UTC seconds.
                created: Timestamp::from_second(Timestamp::now().as_second())?.to_string(),
                state,
                message: None,
                user: None,
            },
        );
        validate_inventory(id, &inventory)?;
        let bytes = serde_json::to_vec(&inventory)?;
        if bytes.len() as u64 > INVENTORY_LIMIT {
            return Err(Error::msg("Resulting inventory exceeds supported size"));
        }
        let sidecar = format!("{} {INVENTORY}\n", sha512(&bytes));
        fs::write(stage.path().join(INVENTORY), &bytes)?;
        fs::write(stage.path().join(SIDECAR), &sidecar)?;
        boundary("staged-inventory");
        renameat_with(
            CWD,
            stage.path(),
            &directory_handle,
            version.to_string(),
            RenameFlags::NOREPLACE,
        )?;
        boundary("version-renamed");

        replace(&root, INVENTORY, &bytes, "root-inventory-staged")?;
        boundary("root-inventory-renamed");
        replace(&root, SIDECAR, sidecar.as_bytes(), "root-sidecar-staged")?;
        boundary("root-sidecar-renamed");

        let (published, issues) = acknowledged(id, &directory_handle)?;
        if published.head != version.to_string() || !issues.is_empty() {
            return Err(Error::msg("Published Object did not verify"));
        }
        verify_manifest(&directory_handle, &published)?;
        Ok(version)
    }
}

fn directory(parent: &File, name: &str) -> Result<File> {
    match mkdirat(parent, name, Mode::RWXU) {
        Ok(()) | Err(rustix::io::Errno::EXIST) => {
            Ok(confined_open(parent, name, OFlags::DIRECTORY)?)
        }
        Err(error) => Err(error.into()),
    }
}

fn replace(directory: &Path, name: &str, bytes: &[u8], staged_boundary: &str) -> Result<()> {
    let mut temporary = tempfile::Builder::new()
        .prefix(&format!("{name}.tmp-"))
        .tempfile_in(directory)?;
    temporary.write_all(bytes)?;
    boundary(staged_boundary);
    temporary.persist(directory.join(name))?;
    Ok(())
}

#[cfg(feature = "publication-fault-injection")]
pub(in crate::records_and_archives) fn boundary(point: &str) {
    if std::env::var("STASHD_PUBLICATION_PAUSE").as_deref() == Ok(point) {
        // SAFETY: SIGSTOP is a process signal to our own process.
        unsafe { libc::raise(libc::SIGSTOP) };
    }
}

#[cfg(not(feature = "publication-fault-injection"))]
pub(in crate::records_and_archives) fn boundary(_: &str) {}
