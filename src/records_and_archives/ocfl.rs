mod publication;

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::Read;
use std::str::FromStr;

use laravel::{Error, Result};
use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha512};

use super::{Vault, confined_open, descriptor_path, directory_names, open_regular, read_small};

const OBJECT_MARKER: &str = "0=ocfl_object_1.1";
const INVENTORY: &str = "inventory.json";
const SIDECAR: &str = "inventory.json.sha512";
// shortcut: inventory JSON is decoded in memory, move to a streaming index for larger histories.
const INVENTORY_LIMIT: u64 = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Version(u32);

impl Serialize for Version {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Version {
    fn deserialize<D: Deserializer<'de>>(decoder: D) -> std::result::Result<Self, D::Error> {
        String::deserialize(decoder)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

impl FromStr for Version {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self> {
        let number = value
            .strip_prefix('v')
            .and_then(|digits| digits.parse::<u32>().ok())
            .map(Self)
            .filter(|number| number.0 > 0 && number.to_string() == value)
            .ok_or_else(|| Error::msg("Expected a canonical OCFL version such as v1"))?;
        Ok(number)
    }
}

impl laravel::db::Decode for Version {
    fn decode(row: &laravel::db::AnyRow, index: usize) -> Result<Self> {
        String::decode(row, index)?.parse()
    }
}

impl From<Version> for laravel::db::Value<'_> {
    fn from(version: Version) -> Self {
        version.to_string().into()
    }
}

impl From<&Version> for laravel::db::Value<'_> {
    fn from(version: &Version) -> Self {
        (*version).into()
    }
}

impl laravel::db::Nullable for Version {
    fn null() -> laravel::db::Value<'static> {
        None::<String>.into()
    }
}

impl Version {
    pub(crate) fn number(self) -> u32 {
        self.0
    }

    pub(super) fn successor(previous: Option<Self>) -> Result<Self> {
        previous
            .map_or(Some(1), |version| version.0.checked_add(1))
            .map(Self)
            .ok_or_else(|| Error::msg("OCFL version number exhausted"))
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "v{}", self.0)
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Inventory {
    id: String,
    #[serde(rename = "type")]
    spec: String,
    head: String,
    digest_algorithm: String,
    #[serde(
        default = "default_content",
        skip_serializing_if = "is_default_content"
    )]
    content_directory: String,
    #[serde(deserialize_with = "unique_map")]
    manifest: BTreeMap<String, Vec<String>>,
    #[serde(deserialize_with = "unique_map")]
    versions: BTreeMap<String, Revision>,
    #[serde(flatten)]
    extra: BTreeMap<String, serde_json::Value>,
}

#[derive(Deserialize, PartialEq, Serialize)]
struct Revision {
    created: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
    #[serde(deserialize_with = "unique_map")]
    state: BTreeMap<String, Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    user: Option<serde_json::Value>,
}

fn default_content() -> String {
    "content".into()
}

fn is_default_content(value: &str) -> bool {
    value == "content"
}

#[derive(Serialize)]
pub struct Inspection {
    pub object_id: String,
    pub head: String,
    pub versions: Vec<String>,
    pub issues: Vec<String>,
}

pub(super) enum PlannedPublication {
    Unstarted,
    Published,
    Detached(Box<Snapshot>, String),
}

impl Vault {
    pub(crate) fn inspection_watermark(&self, id: &str) -> Option<Version> {
        // Admission also accepts missing or damaged Objects for diagnosis.
        self.object_head(id, false).ok().flatten()
    }

    pub(super) fn verified_head(&self, id: &str) -> Result<Option<Version>> {
        self.object_head(id, true)
    }

    pub(super) fn object_head(&self, id: &str, verify_payloads: bool) -> Result<Option<Version>> {
        let Some((directory, inventory, issues)) = self.acknowledged_object(id)? else {
            return Ok(None);
        };
        if !issues.is_empty() {
            return Err(Error::msg("Object publication requires reconciliation"));
        }
        if verify_payloads {
            verify_manifest(&directory, &inventory)?;
        }
        Ok(Some(inventory.head.parse()?))
    }

    fn acknowledged_object(&self, id: &str) -> Result<Option<(File, Inventory, Vec<String>)>> {
        let directory = match self.object_directory(id) {
            Ok(directory) => directory,
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let names = directory_names(&directory)?;
        if names.is_empty()
            || (names == [OBJECT_MARKER]
                && read_small(&directory, OBJECT_MARKER, 30)? == b"ocfl_object_1.1\n")
        {
            return Ok(None);
        }
        let (inventory, issues) = acknowledged(id, &directory)?;
        Ok(Some((directory, inventory, issues)))
    }

    /// Inspect the acknowledged OCFL snapshot and hash its archived payloads.
    pub fn inspect_object(&self, id: &str) -> Result<Inspection> {
        let directory = self.object_directory(id)?;
        let (inventory, issues) = acknowledged(id, &directory)?;
        verify_manifest(&directory, &inventory)?;
        let head: Version = inventory.head.parse()?;
        Ok(Inspection {
            object_id: id.into(),
            head: inventory.head,
            versions: (1..=head.0).map(|i| Version(i).to_string()).collect(),
            issues,
        })
    }

    /// Verify an exact historical logical file, then return that open stream.
    pub fn read_file(&self, id: &str, version: Version, logical_path: &str) -> Result<File> {
        self.snapshot(id, Some(version))?
            .read_file(logical_path)
            .map(|(file, _)| file)
    }

    pub(super) fn snapshot(&self, id: &str, version: Option<Version>) -> Result<Snapshot> {
        let directory = self.object_directory(id)?;
        let (inventory, _) = acknowledged(id, &directory)?;
        let version = version.unwrap_or(inventory.head.parse()?);
        Snapshot::new(directory, inventory, version)
    }

    /// Return a fully verified, detached successor only for the exact planned
    /// predecessor. The caller still has to verify its Stashd transaction binding.
    pub(super) fn planned_publication(
        &self,
        id: &str,
        before: Option<Version>,
        version: Version,
    ) -> Result<PlannedPublication> {
        if let Some((directory, ack, issues)) = self.acknowledged_object(id)? {
            let head = ack.head.parse::<Version>()?;
            if head >= version {
                return Ok(PlannedPublication::Published);
            }
            if Some(head) != before {
                return Err(Error::msg("Publication predecessor changed"));
            }
            if !issues.is_empty() {
                let (snapshot, digest) = detached(id, directory, ack, issues, version)?;
                return Ok(PlannedPublication::Detached(Box::new(snapshot), digest));
            }
            verify_manifest(&directory, &ack)?;
        } else if before.is_some() {
            return Err(Error::msg("Publication predecessor changed"));
        }
        Ok(PlannedPublication::Unstarted)
    }
}

fn detached(
    id: &str,
    directory: File,
    ack: Inventory,
    issues: Vec<String>,
    version: Version,
) -> Result<(Snapshot, String)> {
    let next = version.to_string();
    let bytes = read_small(&directory, &format!("{next}/{INVENTORY}"), INVENTORY_LIMIT)?;
    let digest = sha512(&bytes);
    if sidecar(&directory, &format!("{next}/{SIDECAR}"))? != digest {
        return Err(Error::msg("Detached inventory checksum mismatch"));
    }
    let root = read_small(&directory, INVENTORY, INVENTORY_LIMIT)?;
    let root_advanced = root == bytes;
    if (!root_advanced && sha512(&root) != sidecar(&directory, SIDECAR)?)
        || issues.len() != 1 + usize::from(root_advanced)
        || !issues.contains(&format!("Unacknowledged Object entry: {next}"))
    {
        return Err(Error::msg("Ambiguous detached Object publication"));
    }
    let inventory: Inventory = serde_json::from_slice(&bytes)?;
    if validate_inventory(id, &inventory)? != version
        || !ack.extra.is_empty()
        || !inventory.extra.is_empty()
        || ack
            .versions
            .iter()
            .any(|(key, entry)| inventory.versions.get(key) != Some(entry))
    {
        return Err(Error::msg(
            "Detached version disagrees with acknowledged history",
        ));
    }
    let mut historical_paths = BTreeMap::new();
    let mut next_paths = BTreeSet::new();
    for (digest, paths) in &inventory.manifest {
        for path in paths {
            if physical_version(path, &inventory.content_directory)? < version {
                historical_paths
                    .entry(digest)
                    .or_insert_with(Vec::new)
                    .push(path);
            } else {
                if ack.manifest.contains_key(digest)
                    || !next_paths.insert(digest)
                    || !inventory.versions[&next].state.contains_key(digest)
                {
                    return Err(Error::msg(
                        "Detached version has unexpected new physical content",
                    ));
                }
            }
        }
    }
    if historical_paths.len() != ack.manifest.len()
        || ack.manifest.iter().any(|(digest, paths)| {
            historical_paths
                .get(digest)
                .is_none_or(|old| !old.iter().copied().eq(paths))
        })
    {
        return Err(Error::msg(
            "Detached version changes the historical manifest",
        ));
    }
    verify_manifest(&directory, &inventory)?;
    Ok((Snapshot::new(directory, inventory, version)?, digest))
}

pub(crate) use publication::boundary;
pub(super) use publication::{Payload, Publication};

pub(super) struct Snapshot {
    directory: File,
    inventory: Inventory,
    pub version: Version,
    pub state: BTreeMap<String, String>,
}

impl Snapshot {
    fn new(directory: File, inventory: Inventory, version: Version) -> Result<Self> {
        let state = inventory
            .versions
            .get(&version.to_string())
            .ok_or_else(|| Error::msg("Requested version is not acknowledged"))?
            .state
            .iter()
            .flat_map(|(digest, paths)| {
                paths.iter().map(move |path| (path.clone(), digest.clone()))
            })
            .collect();
        Ok(Self {
            directory,
            inventory,
            version,
            state,
        })
    }
    pub fn read_file(&self, logical_path: &str) -> Result<(File, Evidence)> {
        let digest = self
            .state
            .get(logical_path)
            .ok_or_else(|| Error::msg("Logical path does not exist in the requested version"))?;
        let candidate = self.inventory.manifest[digest]
            .iter()
            .find(|path| {
                physical_version(path, &self.inventory.content_directory)
                    .is_ok_and(|v| v <= self.version)
            })
            .ok_or_else(|| Error::msg("No physical content for the requested version"))?;
        verify_file(&self.directory, candidate, digest)
    }

    pub fn read_json(&self, path: &str) -> Result<Vec<u8>> {
        let (file, evidence) = self.read_file(path)?;
        if evidence.size > INVENTORY_LIMIT {
            return Err(Error::msg("Archival record exceeds supported size"));
        }
        let mut bytes = Vec::new();
        file.take(INVENTORY_LIMIT + 1).read_to_end(&mut bytes)?;
        if sha512(&bytes) != evidence.digest {
            return Err(Error::msg("Archival record changed while reading"));
        }
        Ok(bytes)
    }
}

fn verify_manifest(directory: &File, inventory: &Inventory) -> Result<()> {
    use rustix::fs::OFlags;

    let mut expected = BTreeSet::new();
    for (digest, paths) in &inventory.manifest {
        for path in paths {
            verify_file(directory, path, digest)?;
            expected.insert(path.as_str());
        }
    }
    for version in inventory.versions.keys() {
        let version_dir = confined_open(directory, version, OFlags::DIRECTORY)?;
        let root = descriptor_path(&version_dir);
        for entry in walkdir::WalkDir::new(&root).min_depth(1) {
            let entry = entry?;
            let relative = entry.path().strip_prefix(&root)?;
            let path = relative
                .to_str()
                .ok_or_else(|| Error::msg("Non-UTF-8 OCFL entry"))?;
            let physical = format!("{version}/{path}");
            let kind = entry.file_type();
            if kind.is_file()
                && (matches!(path, INVENTORY | SIDECAR) || expected.contains(physical.as_str()))
            {
                continue;
            }
            if kind.is_dir()
                && (path == inventory.content_directory || {
                    let prefix = format!("{physical}/");
                    expected
                        .range(prefix.as_str()..)
                        .next()
                        .is_some_and(|candidate| candidate.starts_with(&prefix))
                })
            {
                continue;
            }
            return Err(Error::msg(format!(
                "Unexpected archived content entry: {physical}"
            )));
        }
    }
    Ok(())
}

fn acknowledged(id: &str, directory: &File) -> Result<(Inventory, Vec<String>)> {
    if read_small(directory, OBJECT_MARKER, 30)? != b"ocfl_object_1.1\n" {
        return Err(Error::msg("Invalid OCFL Object declaration"));
    }
    let checksum = sidecar(directory, SIDECAR)?;
    let names = directory_names(directory)?;
    let root = match read_small(directory, INVENTORY, INVENTORY_LIMIT) {
        Ok(bytes) if sha512(&bytes) == checksum => Some(bytes),
        Ok(_) => None,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let mut issues = Vec::new();
    let inventory: Inventory = if let Some(bytes) = root {
        serde_json::from_slice(&bytes)?
    } else {
        issues.push("Root inventory does not match the acknowledgement sidecar".into());
        let mut matching = None;
        for name in names.iter().filter(|name| name.parse::<Version>().is_ok()) {
            let path = format!("{name}/{INVENTORY}");
            let bytes = match read_small(directory, &path, INVENTORY_LIMIT) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            if sha512(&bytes) == checksum {
                let candidate: Inventory = serde_json::from_slice(&bytes)?;
                if candidate.head != *name || matching.replace(candidate).is_some() {
                    return Err(Error::msg("Ambiguous OCFL acknowledgement"));
                }
            }
        }
        matching.ok_or_else(|| Error::msg("Sidecar does not acknowledge an inventory"))?
    };
    let head = validate_inventory(id, &inventory)?;
    for number in 1..=head.0 {
        let version = Version(number).to_string();
        let bytes = read_small(
            directory,
            &format!("{version}/{INVENTORY}"),
            INVENTORY_LIMIT,
        )?;
        let expected = sidecar(directory, &format!("{version}/{SIDECAR}"))?;
        if sha512(&bytes) != expected || (number == head.0 && expected != checksum) {
            return Err(Error::msg(format!(
                "Inventory checksum mismatch at {version}"
            )));
        }
        let history: Inventory = serde_json::from_slice(&bytes)?;
        if validate_inventory(id, &history)? != Version(number)
            || history.content_directory != inventory.content_directory
            || !history
                .versions
                .iter()
                .all(|(name, entry)| inventory.versions.get(name) == Some(entry))
            || !history.manifest.iter().all(|(hash, paths)| {
                inventory
                    .manifest
                    .get(hash)
                    .is_some_and(|current| paths.iter().all(|path| current.contains(path)))
            })
        {
            return Err(Error::msg(format!(
                "Historical inventory disagrees at {version}"
            )));
        }
    }
    for name in names {
        if !matches!(name.as_str(), OBJECT_MARKER | INVENTORY | SIDECAR)
            && !name.parse::<Version>().is_ok_and(|version| version <= head)
        {
            issues.push(format!("Unacknowledged Object entry: {name}"));
        }
    }
    issues.sort();
    Ok((inventory, issues))
}

fn validate_inventory(id: &str, inventory: &Inventory) -> Result<Version> {
    let head: Version = inventory.head.parse()?;
    if inventory.id != id
        || inventory.spec != "https://ocfl.io/1.1/spec/#inventory"
        || inventory.digest_algorithm != "sha512"
        || inventory.content_directory != "content"
        || inventory.versions.len() != head.0 as usize
    {
        return Err(Error::msg("Unsupported or inconsistent OCFL inventory"));
    }
    let mut physical_paths = BTreeSet::new();
    let mut first_copies = BTreeMap::new();
    for (digest, paths) in &inventory.manifest {
        if !is_digest(digest) || paths.is_empty() {
            return Err(Error::msg("Invalid OCFL manifest digest or empty path set"));
        }
        let mut first = head;
        for path in paths {
            let version = physical_version(path, &inventory.content_directory)?;
            if version > head || !physical_paths.insert(path) {
                return Err(Error::msg(
                    "Ambiguous or unacknowledged manifest content path",
                ));
            }
            first = first.min(version);
        }
        first_copies.insert(digest, first);
    }
    for number in 1..=head.0 {
        let version = Version(number);
        let revision = inventory
            .versions
            .get(&version.to_string())
            .ok_or_else(|| Error::msg("Missing historical inventory state"))?;
        revision.created.parse::<jiff::Timestamp>()?;
        let mut logical_paths = BTreeSet::new();
        for (digest, paths) in &revision.state {
            if paths.is_empty()
                || first_copies
                    .get(digest)
                    .is_none_or(|first| *first > version)
            {
                return Err(Error::msg("Inventory state has no content at its version"));
            }
            for path in paths {
                if !safe_path(path) || !logical_paths.insert(path.as_str()) {
                    return Err(Error::msg("Unsafe or duplicate OCFL logical path"));
                }
            }
        }
        for path in &logical_paths {
            if path
                .match_indices('/')
                .any(|(end, _)| logical_paths.contains(&path[..end]))
            {
                return Err(Error::msg("OCFL logical file also names a directory"));
            }
        }
    }
    Ok(head)
}

fn physical_version(path: &str, content: &str) -> Result<Version> {
    let mut parts = path.splitn(3, '/');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(version), Some(dirname), Some(relative))
            if dirname == content && safe_path(relative) =>
        {
            version.parse()
        }
        _ => Err(Error::msg("Invalid OCFL manifest path")),
    }
}

pub(super) fn safe_path(path: &str) -> bool {
    let drive = path
        .as_bytes()
        .get(..2)
        .is_some_and(|prefix| prefix[0].is_ascii_alphabetic() && prefix[1] == b':');
    !drive
        && !path.contains('\\')
        && !path.bytes().any(|b| b.is_ascii_control())
        && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

fn is_digest(value: &str) -> bool {
    value.len() == 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

fn sidecar(directory: &File, path: &str) -> Result<String> {
    let bytes = read_small(directory, path, 256)?;
    let text = std::str::from_utf8(&bytes)?;
    let mut fields = text.split_ascii_whitespace();
    match (fields.next(), fields.next(), fields.next()) {
        (Some(digest), Some(name), None) if is_digest(digest) && name == INVENTORY => {
            Ok(digest.into())
        }
        _ => Err(Error::msg("Invalid OCFL inventory sidecar")),
    }
}

pub(super) fn sha512(bytes: &[u8]) -> String {
    format!("{:x}", Sha512::digest(bytes))
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Evidence {
    pub size: u64,
    pub algorithm: String,
    pub digest: String,
}

impl Evidence {
    pub fn measure(mut reader: impl Read) -> Result<Self> {
        let mut hash = Sha512::new();
        let size = std::io::copy(&mut reader, &mut hash)?;
        Ok(Self {
            size,
            algorithm: "sha512".into(),
            digest: format!("{:x}", hash.finalize()),
        })
    }
}

fn verify_file(directory: &File, path: &str, expected: &str) -> Result<(File, Evidence)> {
    use std::io::Seek;

    let mut file = open_regular(directory, path)?;
    let evidence = Evidence::measure(&mut file)?;
    if evidence.digest != expected {
        return Err(Error::msg(format!(
            "OCFL payload checksum mismatch: {path}"
        )));
    }
    file.rewind()?;
    Ok((file, evidence))
}

fn unique_map<'de, D, T>(decoder: D) -> std::result::Result<BTreeMap<String, T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    use serde::de::{Error, MapAccess, Visitor};
    use std::fmt;
    use std::marker::PhantomData;

    struct Unique<T>(PhantomData<T>);
    impl<'de, T: Deserialize<'de>> Visitor<'de> for Unique<T> {
        type Value = BTreeMap<String, T>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("an object with unique member names")
        }

        fn visit_map<A: MapAccess<'de>>(
            self,
            mut map: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let mut output = BTreeMap::new();
            while let Some((key, value)) = map.next_entry()? {
                if output.insert(key, value).is_some() {
                    return Err(A::Error::custom("duplicate inventory member"));
                }
            }
            Ok(output)
        }
    }
    decoder.deserialize_map(Unique(PhantomData))
}
