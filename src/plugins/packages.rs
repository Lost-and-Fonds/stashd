use std::collections::BTreeMap;
use std::fs::{self, File, Permissions};
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use laravel::{Error, Result};
use rustix::fs::{CWD, Mode, OFlags, RenameFlags, ResolveFlags, openat2, renameat_with};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use walkdir::WalkDir;

use crate::json;

const MANIFEST: &str = "stashd-plugin.json";
const CONTRACT: &str = "stashd:plugin@0.19.0";
const PROGRESSIVE_CONTRACT: &str = "stashd:plugin@0.20.0";
const MAX_BYTES: u64 = 256 * 1024 * 1024;

static SCHEMA: LazyLock<std::result::Result<jsonschema::Validator, String>> = LazyLock::new(|| {
    let schema = serde_json::from_str(include_str!("../../contracts/plugin-package.schema.json"))
        .map_err(|error| error.to_string())?;
    jsonschema::validator_for(&schema).map_err(|error| error.to_string())
});

#[derive(Deserialize)]
struct Manifest {
    id: String,
    version: String,
    contract: String,
    components: BTreeMap<String, Component>,
}

#[derive(Deserialize)]
struct Component {
    world: String,
    artifact: String,
    #[serde(default)]
    credential_slots: BTreeMap<String, CredentialSlot>,
}

#[derive(Deserialize)]
pub(super) struct CredentialSlot {
    pub required: bool,
}

#[derive(Serialize)]
pub struct Installed {
    id: String,
    version: String,
    revision: String,
    components: Vec<String>,
}

pub(super) struct Input {
    pub root: PathBuf,
    pub executable: PathBuf,
    pub credential_slots: BTreeMap<String, CredentialSlot>,
    pub progressive: bool,
}

pub(crate) struct Packages(PathBuf);

impl Packages {
    pub fn open(path: &Path) -> Result<Self> {
        if !path.is_absolute() {
            return Err(Error::msg(
                "Plugin store must be a private absolute directory",
            ));
        }
        let path = path.canonicalize()?;
        let metadata = fs::metadata(&path)?;
        // SAFETY: geteuid has no arguments and does not access Rust memory.
        let owner = unsafe { libc::geteuid() };
        if !metadata.is_dir() || metadata.mode() & 0o077 != 0 || metadata.uid() != owner {
            return Err(Error::msg(
                "Plugin store must be private to the Core service account",
            ));
        }
        Ok(Self(path))
    }

    pub fn install(&self, path: &Path) -> Result<Installed> {
        let source = path.canonicalize()?;
        if !source.is_dir() || source.starts_with(&self.0) || self.0.starts_with(&source) {
            return Err(Error::msg(
                "Choose an unpacked package outside the plugin store",
            ));
        }
        let staged = tempfile::tempdir_in(&self.0)?;
        copy_package(&source, staged.path())?;
        let revision = digest(staged.path())?;
        let manifest = load_manifest(staged.path())?;
        let destination = self.0.join(&revision);
        match renameat_with(
            CWD,
            staged.path(),
            CWD,
            &destination,
            RenameFlags::NOREPLACE,
        ) {
            Ok(()) | Err(rustix::io::Errno::EXIST) => {}
            Err(error) => return Err(error.into()),
        }
        self.verified(&revision)?;
        Ok(Installed {
            id: manifest.id,
            version: manifest.version,
            revision,
            components: manifest.components.into_keys().collect(),
        })
    }

    pub(super) fn input(&self, plugin: &str, revision: &str, component: &str) -> Result<Input> {
        let root = self.verified(revision)?;
        let mut manifest = load_manifest(&root)?;
        let component = manifest
            .components
            .remove(component)
            .filter(|entry| entry.world == "input-world");
        match component {
            Some(entry) if manifest.id == plugin => Ok(Input {
                executable: executable(&root, &entry.artifact)?,
                root,
                credential_slots: entry.credential_slots,
                progressive: manifest.contract == PROGRESSIVE_CONTRACT,
            }),
            _ => Err(Error::msg(
                "This revision does not contain the selected Input component",
            )),
        }
    }

    pub(crate) fn progressive_input(
        &self,
        plugin: &str,
        revision: &str,
        component: &str,
    ) -> Result<bool> {
        Ok(self.input(plugin, revision, component)?.progressive)
    }

    fn verified(&self, revision: &str) -> Result<PathBuf> {
        if revision.len() != 64
            || !revision
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(Error::msg("An exact SHA-256 package revision is required"));
        }
        let root = self.0.join(revision);
        if !fs::symlink_metadata(&root).is_ok_and(|meta| meta.is_dir())
            || digest(&root)? != revision
        {
            return Err(Error::msg(
                "Installed plugin revision is absent or has changed",
            ));
        }
        Ok(root)
    }
}

fn load_manifest(root: &Path) -> Result<Manifest> {
    let mut bytes = Vec::new();
    read_regular(&File::open(root)?, Path::new(MANIFEST))?
        .take(65_537)
        .read_to_end(&mut bytes)?;
    if bytes.len() > 65_536 {
        return Err(Error::msg("Plugin manifest exceeds 64 KiB"));
    }
    let value = json::decode(&bytes)?;
    let schema = SCHEMA.as_ref().map_err(|error| Error::msg(error.clone()))?;
    if !schema.is_valid(&value) {
        return Err(Error::msg("Invalid plugin component manifest"));
    }
    let manifest: Manifest = serde_json::from_value(value)?;
    if !matches!(manifest.contract.as_str(), CONTRACT | PROGRESSIVE_CONTRACT) {
        return Err(Error::msg("Unsupported plugin wire contract"));
    }
    for component in manifest.components.values() {
        executable(root, &component.artifact)?;
    }
    Ok(manifest)
}

fn executable(root: &Path, artifact: &str) -> Result<PathBuf> {
    if artifact.starts_with('/')
        || artifact.contains([':', '\\'])
        || artifact.bytes().any(|byte| byte.is_ascii_control())
    {
        return Err(Error::msg("Invalid component artifact path"));
    }
    let mut parts = Vec::new();
    for part in artifact.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts
                    .pop()
                    .ok_or_else(|| Error::msg("Component artifact escapes its package"))?;
            }
            _ => parts.push(part),
        }
    }
    let target = root.join(parts.join("/")).canonicalize()?;
    let path = target
        .strip_prefix(root)
        .map_err(|_| Error::msg("Component artifact escapes its package"))?;
    let metadata = fs::metadata(&target)?;
    if !metadata.is_file() || metadata.mode() & 0o100 == 0 {
        return Err(Error::msg(
            "Component artifact must be an executable regular file",
        ));
    }
    Ok(path.to_owned())
}

fn entries(root: &Path) -> impl Iterator<Item = Result<walkdir::DirEntry>> {
    WalkDir::new(root)
        .min_depth(1)
        .sort_by_file_name()
        .into_iter()
        .enumerate()
        .map(|(index, entry)| {
            let entry = entry?;
            if index >= 10_000 || entry.depth() > 65 {
                return Err(Error::msg(
                    "Plugin package exceeds its entry or depth limit",
                ));
            }
            Ok(entry)
        })
}

fn copy_package(source: &Path, staging: &Path) -> Result<()> {
    let root = File::open(source)?;
    let mut remaining = MAX_BYTES;
    for entry in entries(source) {
        let entry = entry?;
        let relative = entry.path().strip_prefix(source)?;
        let destination = staging.join(relative);
        let kind = entry.file_type();
        if kind.is_dir() {
            fs::create_dir(destination)?;
        } else if kind.is_symlink() {
            let target = entry.path().canonicalize()?;
            let inside = target
                .strip_prefix(source)
                .map_err(|_| Error::msg("Package link escapes its root"))?;
            let prefix = "../".repeat(entry.depth() - 1);
            symlink(Path::new(&prefix).join(inside), destination)?;
        } else if kind.is_file() {
            let file = read_regular(&root, relative)?;
            let executable = file.metadata()?.mode() & 0o111 != 0;
            let size = io::copy(
                &mut file.take(remaining + 1),
                &mut File::create(&destination)?,
            )?;
            remaining = remaining
                .checked_sub(size)
                .ok_or_else(|| Error::msg("Plugin package exceeds 256 MiB"))?;
            fs::set_permissions(
                destination,
                Permissions::from_mode(if executable { 0o500 } else { 0o400 }),
            )?;
        } else {
            return Err(Error::msg("Plugin package contains a special file"));
        }
    }
    Ok(())
}

fn digest(root: &Path) -> Result<String> {
    let directory = File::open(root)?;
    let mut tree = Sha256::new_with_prefix(b"stashd-rust-package-v1\0");
    let mut remaining = MAX_BYTES;
    for entry in entries(root) {
        let entry = entry?;
        let path = entry.path();
        let relative = path.strip_prefix(root)?;
        let name = relative.as_os_str().as_encoded_bytes();
        let kind = entry.file_type();
        tree.update((name.len() as u64).to_be_bytes());
        tree.update(name);
        if kind.is_dir() {
            tree.update(b"d");
        } else if kind.is_symlink() {
            if !path.canonicalize()?.starts_with(root) {
                return Err(Error::msg("Installed package link escapes its root"));
            }
            let target = path.read_link()?;
            let bytes = target.as_os_str().as_encoded_bytes();
            tree.update(b"l");
            tree.update((bytes.len() as u64).to_be_bytes());
            tree.update(bytes);
        } else if kind.is_file() {
            let file = read_regular(&directory, relative)?;
            let executable = file.metadata()?.mode() & 0o111 != 0;
            let mut digest = Sha256::new();
            let size = io::copy(&mut file.take(remaining + 1), &mut digest)?;
            remaining = remaining
                .checked_sub(size)
                .ok_or_else(|| Error::msg("Installed package exceeds 256 MiB"))?;
            tree.update(if executable { b"x" } else { b"f" });
            tree.update(digest.finalize());
        } else {
            return Err(Error::msg(
                "Installed plugin revision contains a special file",
            ));
        }
    }
    Ok(format!("{:x}", tree.finalize()))
}

fn read_regular(root: &File, relative: &Path) -> Result<File> {
    let file = File::from(openat2(
        root,
        relative,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
    )?);
    if !file.metadata()?.is_file() {
        return Err(Error::msg("Plugin package contains a special file"));
    }
    Ok(file)
}
