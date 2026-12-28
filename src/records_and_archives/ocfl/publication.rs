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
use crate::records_and_archives::{Vault, confined_open, descriptor_path, object_path};

pub(in crate::records_and_archives) enum Payload {
    Acquired { file: File, evidence: Evidence },
    Record(Vec<u8>),
}

impl Payload {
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
    durable: bool,
}

impl Vault {
    pub(in crate::records_and_archives) fn publication(&self) -> Result<Publication<'_>> {
        Ok(Publication {
            vault: self,
            _lock: self.lock_publication()?,
            durable: false,
        })
    }

    pub(in crate::records_and_archives) fn durable_publication(&self) -> Result<Publication<'_>> {
        let mut publication = self.publication()?;
        publication.durable = true;
        Ok(publication)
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
    pub fn sync(&self) -> Result<()> {
        if self.durable {
            // Establish the complete OCFL namespace, including reused historical
            // manifest files and the transaction directory, before release.
            rustix::fs::syncfs(&self.vault.root)?;
        }
        Ok(())
    }
    pub fn write_snapshot(
        &self,
        id: &str,
        files: BTreeMap<String, Payload>,
        recoverable: bool,
        validate_previous: impl FnOnce(Option<Version>) -> Result<()>,
    ) -> Result<Version> {
        let object = object_path(id)?;
        let (prefix, name) = object.rsplit_once('/').expect("canonical object layout");
        let mut parent = self.vault.root.try_clone()?;
        for part in prefix.split('/') {
            parent = directory(&parent, part)?;
        }
        let (directory_handle, mut inventory, first) =
            match confined_open(&parent, name, OFlags::DIRECTORY) {
                Ok(existing) => {
                    let (inventory, issues) = acknowledged(id, &existing)?;
                    if !issues.is_empty() || !inventory.extra.is_empty() {
                        return Err(Error::msg("Object publication requires reconciliation"));
                    }
                    verify_manifest(&existing, &inventory)?;
                    validate_previous(Some(inventory.head.parse()?))?;
                    (existing, inventory, None)
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    validate_previous(None)?;
                    let staging = self.scratch()?;
                    let pending = confined_open(&staging, "pending", OFlags::DIRECTORY)?;
                    fs::write(
                        descriptor_path(&pending).join(OBJECT_MARKER),
                        b"ocfl_object_1.1\n",
                    )?;
                    let inventory = Inventory {
                        id: id.into(),
                        spec: "https://ocfl.io/1.1/spec/#inventory".into(),
                        head: String::new(),
                        digest_algorithm: "sha512".into(),
                        content_directory: "content".into(),
                        manifest: BTreeMap::new(),
                        versions: BTreeMap::new(),
                        extra: BTreeMap::new(),
                    };
                    (pending, inventory, Some(staging))
                }
                Err(error) => return Err(error.into()),
            };
        let version = Version::successor(inventory.head.parse().ok())?;
        inventory.head = version.to_string();

        let root = descriptor_path(&directory_handle);
        let scratch = (first.is_none() && recoverable)
            .then(|| self.scratch())
            .transpose()?;
        let staging_root = scratch
            .as_ref()
            .map(|directory| descriptor_path(directory).join("pending"));
        let staging_root = staging_root.as_deref().unwrap_or(&root);
        let stage = tempfile::Builder::new()
            .prefix(&format!("{version}.tmp-"))
            .tempdir_in(staging_root)?;
        let stage_handle = File::open(stage.path())?;
        let mut state = BTreeMap::<String, Vec<String>>::new();
        for (logical, payload) in files {
            let digest = match &payload {
                Payload::Acquired { evidence, .. } => evidence.digest.clone(),
                Payload::Record(bytes) => sha512(bytes),
            };
            if let Entry::Vacant(entry) = inventory.manifest.entry(digest.clone()) {
                let physical = format!("content/{logical}");
                let staged = stage.path().join(&physical);
                fs::create_dir_all(staged.parent().expect("a child in the staging directory"))?;
                let mut output = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(staged)?;
                match payload {
                    // Keep both Files concrete so io::copy can use kernel offload.
                    // Erasing the reader issued a synchronous write per 8 KiB.
                    Payload::Acquired { mut file, .. } => {
                        io::copy(&mut file, &mut output)?;
                    }
                    Payload::Record(bytes) => output.write_all(&bytes)?,
                }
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
        self.sync()?;
        boundary("staged-inventory");
        renameat_with(
            CWD,
            stage.path(),
            &directory_handle,
            version.to_string(),
            RenameFlags::NOREPLACE,
        )?;
        boundary("version-renamed");
        self.sync()?;

        self.write_root_pair(&root, staging_root, &bytes, &sidecar)?;

        let (published, issues) = acknowledged(id, &directory_handle)?;
        if published.head != version.to_string() || !issues.is_empty() {
            return Err(Error::msg("Published Object did not verify"));
        }
        verify_manifest(&directory_handle, &published)?;
        if let Some(staging) = first {
            renameat_with(&staging, "pending", &parent, name, RenameFlags::NOREPLACE)?;
            boundary("object-renamed");
        }
        if let Some(scratch) = scratch {
            fs::remove_dir_all(descriptor_path(&scratch).join("pending"))?;
        }
        self.sync()?;
        Ok(version)
    }

    pub(in crate::records_and_archives) fn acknowledge_detached(
        &self,
        id: &str,
        version: Version,
        digest: &str,
    ) -> Result<()> {
        let directory = self.vault.object_directory(id)?;
        let bytes = super::read_small(
            &directory,
            &format!("{version}/{INVENTORY}"),
            INVENTORY_LIMIT,
        )?;
        if sha512(&bytes) != digest {
            return Err(Error::msg("Detached inventory changed after preflight"));
        }
        let scratch = self.scratch()?;
        let pending = descriptor_path(&scratch).join("pending");
        self.write_root_pair(
            &descriptor_path(&directory),
            &pending,
            &bytes,
            &format!("{digest} {INVENTORY}\n"),
        )?;
        fs::remove_dir_all(pending)?;
        self.sync()?;
        Ok(())
    }

    fn write_root_pair(
        &self,
        root: &Path,
        stage: &Path,
        bytes: &[u8],
        sidecar: &str,
    ) -> Result<()> {
        for (name, contents, staged, renamed) in [
            (
                INVENTORY,
                bytes,
                "root-inventory-staged",
                "root-inventory-renamed",
            ),
            (
                SIDECAR,
                sidecar.as_bytes(),
                "root-sidecar-staged",
                "root-sidecar-renamed",
            ),
        ] {
            let mut temporary = tempfile::Builder::new()
                .prefix(&format!("{name}.tmp-"))
                .tempfile_in(stage)?;
            temporary.write_all(contents)?;
            if self.durable {
                temporary.as_file().sync_all()?;
            }
            boundary(staged);
            temporary.persist(root.join(name))?;
            if self.durable {
                File::open(root)?.sync_all()?;
            }
            boundary(renamed);
        }
        Ok(())
    }

    fn scratch(&self) -> Result<File> {
        let staging = directory(&self.vault.transaction_directory()?, "first-publication")?;
        // The Vault lock excludes other Rust publishers. Scratch never holds
        // custody or acknowledged bytes and is safe to replace after death.
        match fs::remove_dir_all(descriptor_path(&staging).join("pending")) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        mkdirat(&staging, "pending", Mode::RWXU)?;
        Ok(staging)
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

#[cfg(feature = "publication-fault-injection")]
pub(crate) fn boundary(point: &str) {
    if std::env::var("STASHD_PUBLICATION_PAUSE").as_deref() == Ok(point) {
        // SAFETY: SIGSTOP is a process signal to our own process.
        unsafe { libc::raise(libc::SIGSTOP) };
    }
}

#[cfg(not(feature = "publication-fault-injection"))]
pub(crate) fn boundary(_: &str) {}
