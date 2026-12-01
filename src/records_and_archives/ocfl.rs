use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::Read;
use std::str::FromStr;

use laravel::{Error, Result};
use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha512};

use super::{Vault, directory_names, open_regular, read_small};

const OBJECT_MARKER: &str = "0=ocfl_object_1.1";
const INVENTORY: &str = "inventory.json";
const SIDECAR: &str = "inventory.json.sha512";
// shortcut: inventory JSON is decoded in memory, move to a streaming index for larger histories.
const INVENTORY_LIMIT: u64 = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Version(u32);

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

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "v{}", self.0)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Inventory {
    id: String,
    #[serde(rename = "type")]
    spec: String,
    head: String,
    digest_algorithm: String,
    #[serde(default = "default_content")]
    content_directory: String,
    #[serde(deserialize_with = "unique_map")]
    manifest: BTreeMap<String, Vec<String>>,
    #[serde(deserialize_with = "unique_map")]
    versions: BTreeMap<String, Revision>,
}

#[derive(Deserialize, PartialEq)]
struct Revision {
    created: jiff::Timestamp,
    #[serde(deserialize_with = "unique_map")]
    state: BTreeMap<String, Vec<String>>,
    message: Option<String>,
    user: Option<serde_json::Value>,
}

fn default_content() -> String {
    "content".into()
}

#[derive(Serialize)]
pub struct Inspection {
    pub object_id: String,
    pub head: String,
    pub versions: Vec<String>,
    pub issues: Vec<String>,
}

impl Vault {
    /// Inspect the acknowledged OCFL snapshot and hash its archived payloads.
    pub fn inspect_object(&self, id: &str) -> Result<Inspection> {
        let directory = self.object_directory(id)?;
        let (inventory, issues) = acknowledged(id, &directory)?;
        for (digest, paths) in &inventory.manifest {
            for path in paths {
                verify_file(&directory, path, digest)?;
            }
        }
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
        let directory = self.object_directory(id)?;
        let (inventory, _) = acknowledged(id, &directory)?;
        let revision = inventory
            .versions
            .get(&version.to_string())
            .ok_or_else(|| Error::msg("Requested version is not acknowledged"))?;
        let (digest, _) = revision
            .state
            .iter()
            .find(|(_, paths)| paths.iter().any(|path| path == logical_path))
            .ok_or_else(|| Error::msg("Logical path does not exist in the requested version"))?;
        let candidate = inventory.manifest[digest]
            .iter()
            .find(|path| {
                physical_version(path, &inventory.content_directory).is_ok_and(|v| v <= version)
            })
            .ok_or_else(|| Error::msg("No physical content for the requested version"))?;
        verify_file(&directory, candidate, digest)
    }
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

fn safe_path(path: &str) -> bool {
    !path.contains(['\\', '\0']) && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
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

fn sha512(bytes: &[u8]) -> String {
    format!("{:x}", Sha512::digest(bytes))
}

fn verify_file(directory: &File, path: &str, expected: &str) -> Result<File> {
    use std::io::Seek;

    let mut file = open_regular(directory, path)?;
    let mut digest = Sha512::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        let length = file.read(&mut buffer)?;
        if length == 0 {
            break;
        }
        digest.update(&buffer[..length]);
    }
    if format!("{:x}", digest.finalize()) != expected {
        return Err(Error::msg(format!(
            "OCFL payload checksum mismatch: {path}"
        )));
    }
    file.rewind()?;
    Ok(file)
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
