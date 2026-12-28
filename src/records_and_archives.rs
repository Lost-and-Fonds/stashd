pub(crate) mod custody;
mod ocfl;
pub(crate) mod projection;
mod records;
mod transactions;

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

use jiff::Timestamp;
use laravel::{Error, Result};
use rustix::fs::{self, CWD, Dir, FlockOperation, Mode, OFlags, ResolveFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub(crate) use ocfl::boundary as publication_boundary;
pub use ocfl::{Evidence, Inspection, Version};
pub use projection::rebuild_projection;
pub use records::{AssetRecord, ItemRecord, Pin, asset_id};

const ROOT_MARKER: &str = "0=ocfl_1.1";
const ROOT_DECLARATION: &[u8] = b"ocfl_1.1\n";
const LAYOUT: &str = "0004-hashed-n-tuple-storage-layout";

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, laravel::Newtype)]
#[serde(transparent)]
pub(crate) struct VaultId(pub(crate) String);

impl std::fmt::Display for VaultId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, laravel::Newtype)]
#[serde(transparent)]
pub(crate) struct ItemObjectId(pub(crate) String);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, laravel::Newtype)]
#[serde(transparent)]
pub(crate) struct AssetObjectId(pub(crate) String);

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VaultIdentity {
    format: String,
    version: u32,
    identifier: String,
    created_at: Timestamp,
}

impl VaultIdentity {
    pub fn urn(&self) -> &str {
        &self.identifier
    }
}

#[derive(Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct Layout {
    extension_name: String,
    digest_algorithm: String,
    tuple_size: u8,
    number_of_tuples: u8,
    short_object_root: bool,
}

impl Default for Layout {
    fn default() -> Self {
        Self {
            extension_name: LAYOUT.into(),
            digest_algorithm: "sha256".into(),
            tuple_size: 2,
            number_of_tuples: 2,
            short_object_root: false,
        }
    }
}

pub struct Vault {
    root: File,
    identity: VaultIdentity,
}

impl Vault {
    pub fn open(path: &Path) -> Result<Self> {
        let root = root_directory(path)?;
        let identity: VaultIdentity =
            serde_json::from_slice(&read_small(&root, "identity.json", 4096)?)?;
        if identity.format != "stashd-vault"
            || identity.version != 1
            || !is_urn(&identity.identifier, "vault")
        {
            return Err(Error::msg("Unsupported Stashd Vault identity"));
        }
        if read_small(&root, ROOT_MARKER, 30)? != ROOT_DECLARATION {
            return Err(Error::msg("Invalid OCFL storage root declaration"));
        }
        let layout: Layout = serde_json::from_slice(&read_small(&root, "ocfl_layout.json", 4096)?)?;
        if layout != Layout::default() {
            return Err(Error::msg("Unsupported Stashd Vault layout"));
        }
        Ok(Self { root, identity })
    }

    /// Initialize only an explicitly designated, empty local storage root.
    pub fn initialize(path: &Path) -> Result<Self> {
        let root = root_directory(path)?;
        fs::flock(&root, FlockOperation::LockExclusive)?;
        if directory_names(&root)?.into_iter().next().is_some() {
            return Err(Error::msg(
                "Vault initialization requires an empty directory",
            ));
        }
        let identity = VaultIdentity {
            format: "stashd-vault".into(),
            version: 1,
            identifier: format!("urn:stashd:vault:{}", Uuid::new_v4()),
            created_at: Timestamp::now(),
        };
        // Publish identity last. A partial initialization must never be opened as a Vault.
        let directory = descriptor_path(&root);
        for (name, bytes) in [
            (ROOT_MARKER, ROOT_DECLARATION.to_vec()),
            (
                "ocfl_layout.json",
                serde_json::to_vec_pretty(&Layout::default())?,
            ),
            ("identity.json", serde_json::to_vec(&identity)?),
        ] {
            let mut staging = tempfile::NamedTempFile::new_in(&directory)?;
            staging.write_all(&bytes)?;
            staging.persist_noclobber(directory.join(name))?;
        }
        Self::open(path)
    }

    pub fn identity(&self) -> &VaultIdentity {
        &self.identity
    }

    fn object_directory(&self, id: &str) -> Result<File> {
        let path = object_path(id)?;
        confined_open(&self.root, &path, OFlags::DIRECTORY).map_err(Into::into)
    }
}

fn object_path(id: &str) -> Result<String> {
    if !is_urn(id, "item") && !is_urn(id, "asset") {
        return Err(Error::msg("Expected a canonical Stashd Item or Asset URN"));
    }
    let hash = format!("{:x}", Sha256::digest(id.as_bytes()));
    Ok(format!("{}/{}/{hash}", &hash[..2], &hash[2..4]))
}

fn descriptor_path(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

pub fn item_id(uri: &str) -> Result<String> {
    uriparse::URI::try_from(uri)?;
    if uri.split_once(':').is_none_or(|(_, rest)| rest.is_empty()) {
        return Err(Error::msg("Item identity requires a nonempty absolute URI"));
    }
    let id = Uuid::new_v5(
        &Uuid::NAMESPACE_URL,
        format!("stashd:item:exact-uri-v1:{uri}").as_bytes(),
    );
    Ok(format!("urn:stashd:item:{id}"))
}

fn is_urn(value: &str, kind: &str) -> bool {
    value
        .strip_prefix(&format!("urn:stashd:{kind}:"))
        .and_then(|id| Uuid::try_parse(id).ok().map(|uuid| uuid.to_string() == id))
        .unwrap_or(false)
}

fn root_directory(path: &Path) -> Result<File> {
    if !path.is_absolute() {
        return Err(Error::msg("Vault root must be an absolute path"));
    }
    Ok(fs::openat2(
        CWD,
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )?
    .into())
}

fn confined_open(root: &File, path: &str, flags: OFlags) -> std::io::Result<File> {
    Ok(fs::openat2(
        root,
        path,
        flags | OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
    )?
    .into())
}

fn open_regular(root: &File, path: &str) -> std::io::Result<File> {
    let file = confined_open(root, path, OFlags::empty())?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "Expected regular Vault file",
        ));
    }
    Ok(file)
}

fn read_small(root: &File, path: &str, limit: u64) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    open_regular(root, path)?
        .take(limit + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "Vault metadata exceeds supported size",
        ));
    }
    Ok(bytes)
}

fn directory_names(directory: &File) -> std::io::Result<Vec<String>> {
    Dir::read_from(directory)?
        .filter_map(|entry| match entry {
            Ok(entry) if matches!(entry.file_name().to_bytes(), b"." | b"..") => None,
            Ok(entry) => Some(
                entry
                    .file_name()
                    .to_str()
                    .map(str::to_owned)
                    .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err)),
            ),
            Err(error) => Some(Err(error.into())),
        })
        .collect()
}
