mod audit;

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, Seek, Write};
use std::path::PathBuf;

use laravel::{Error, Result};
use rustix::fs::{AtFlags, CWD, OFlags, RenameFlags, renameat_with, statat, unlinkat};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use super::ocfl::{Payload, PlannedPublication, Publication, boundary, sha512};
use super::records::{
    AssetRecord, ItemRecord, TransactionBinding, escaped_json, verified_asset, verified_item,
};
use super::{
    Evidence, Pin, Vault, Version, asset_id, confined_open, descriptor_path, directory_names,
    item_id, open_regular, read_small,
};

const MAX_JOURNAL: u64 = 16 * 1024 * 1024;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Candidate {
    format: String,
    vault: String,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    base: Option<Version>,
    delta: Delta,
}

#[derive(Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Delta {
    id: String,
    uri: String,
    changes: Named<Change>,
    #[serde(deserialize_with = "strict_value")]
    metadata: Value,
    preconditions: Value,
}

#[derive(Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct FileChange {
    file: String,
    size: u64,
    digest: String,
}

#[derive(Deserialize, PartialEq, Serialize)]
#[serde(untagged, deny_unknown_fields)]
enum Change {
    Single(FileChange),
    Compound {
        components: BTreeMap<String, FileChange>,
    },
}

impl Change {
    fn files(&self) -> impl Iterator<Item = (&str, &FileChange)> {
        let (single, compound) = match self {
            Self::Single(file) => (Some(("data.bin", file)), None),
            Self::Compound { components } => (None, Some(components.iter())),
        };
        single.into_iter().chain(
            compound
                .into_iter()
                .flatten()
                .map(|(name, file)| (name.as_str(), file)),
        )
    }
}

fn custody_files(delta: &Delta) -> impl Iterator<Item = &FileChange> {
    delta
        .changes
        .iter()
        .flat_map(|(_, change)| change.files().map(|(_, file)| file))
}

type AssetPayloads = BTreeMap<String, BTreeMap<String, Payload>>;

fn single_file_assets(data: BTreeMap<String, Payload>) -> AssetPayloads {
    data.into_iter()
        .map(|(key, payload)| (key, BTreeMap::from([("data.bin".into(), payload)])))
        .collect()
}

#[derive(Deserialize, PartialEq, Serialize)]
#[serde(untagged)]
enum Named<T> {
    Fields(BTreeMap<String, T>),
    Empty([(); 0]),
}

impl<T> Named<T> {
    fn new(entries: BTreeMap<String, T>) -> Self {
        if entries.is_empty() {
            Self::Empty([])
        } else {
            Self::Fields(entries)
        }
    }

    fn iter(&self) -> impl Iterator<Item = (&String, &T)> {
        match self {
            Self::Fields(values) => Some(values.iter()),
            Self::Empty([]) => None,
        }
        .into_iter()
        .flatten()
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Plan {
    candidate: String,
    assets: Named<Step>,
    item: Step,
    #[serde(deserialize_with = "strict_value")]
    metadata: Value,
    pins: Vec<Pin>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Step {
    object_id: String,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    before: Option<Version>,
    version: Version,
}

impl Step {
    fn plan(vault: &Vault, object_id: String, id: &str) -> Result<Self> {
        let before = vault.verified_head(&object_id)?;
        if before.is_some() {
            for version in vault.inspect_object(&object_id)?.versions {
                let version = version.parse()?;
                let binding = if object_id.starts_with("urn:stashd:item:") {
                    vault.read_item(&object_id, Some(version))?.1.transaction
                } else {
                    vault.read_asset(&object_id, version)?.transaction
                };
                if binding.as_ref().is_some_and(|binding| binding.id == id) {
                    return Err(Error::msg(
                        "Published transaction has lost its immutable plan",
                    ));
                }
            }
        }
        Ok(Self {
            object_id,
            before,
            version: Version::successor(before)?,
        })
    }

    fn check(&self, expected_id: &str) -> Result<()> {
        if self.object_id != expected_id || self.version != Version::successor(self.before)? {
            return Err(Error::msg(
                "Publication plan names a different Object or version",
            ));
        }
        Ok(())
    }

    fn progress(&self, vault: &Vault) -> Result<PlannedPublication> {
        vault.planned_publication(&self.object_id, self.before, self.version)
    }
}

enum StepProgress {
    Unstarted,
    Detached(String),
    Published,
}

#[derive(Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Completion {
    status: String,
    transaction_id: String,
    pub(super) item: Pin,
}

#[derive(Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Release {
    completion: Completion,
    candidate: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    sha512: String,
    json: String,
}

#[derive(Serialize)]
pub struct Seal {
    status: &'static str,
    transaction_id: String,
    candidate_sha512: String,
}

struct PreparedCandidate {
    candidate: Candidate,
    digest: String,
    item: String,
    bucket: String,
    // TempDir cleanup still needs the directory descriptor in its path.
    staged: tempfile::TempDir,
    transactions: File,
}

impl Vault {
    /// Operator decision to retain a seal and allow a fresh capture. A plan
    /// requires case-by-case reconciliation because it can have physical effects.
    pub(crate) fn retain_ambiguous_acquisition(&self, id: &str, expected: &str) -> Result<()> {
        let publication = self.durable_publication()?;
        let name = bucket(id)?;
        let directory = self.journal_directory(id)?;
        let (candidate, digest) = candidate_from(&directory, self, id)?;
        if digest != expected
            || candidate
                .delta
                .metadata
                .get(super::custody::CAPTURE_LINK)
                .is_some()
            || !(candidate
                .delta
                .metadata
                .get("stashd.filesystem.source")
                .is_some()
                || candidate
                    .delta
                    .metadata
                    .get("stashd.external.acquisition")
                    .is_some())
            || present(&directory, "plan.json")?
            || present(&directory, "complete.json")?
            || present(&directory, "custody-release.json")?
            || self.verified_head(&item_id(&candidate.delta.uri)?)? != candidate.base
        {
            return Err(Error::msg(
                "Retention requires the exact unplanned legacy acquisition seal and unchanged Item head",
            ));
        }
        for change in custody_files(&candidate.delta) {
            verify_custody(&directory, change)?;
        }
        let journals = self.transaction_directory()?;
        match rustix::fs::mkdirat(&journals, "retained-legacy", rustix::fs::Mode::RWXU) {
            Ok(()) | Err(rustix::io::Errno::EXIST) => {}
            Err(error) => return Err(error.into()),
        }
        let retained = confined_open(&journals, "retained-legacy", OFlags::DIRECTORY)?;
        publication.sync()?;
        renameat_with(
            &journals,
            name.as_str(),
            &retained,
            name.as_str(),
            RenameFlags::NOREPLACE,
        )?;
        publication.sync()
    }

    pub(crate) fn historical_filesystem(
        &self,
        id: &str,
        uri: &str,
        provenance: &Value,
    ) -> Result<Option<Value>> {
        if !self.has_transaction(id)? {
            return Ok(None);
        }
        let directory = self.journal_directory(id)?;
        let (candidate, _) = candidate_from(&directory, self, id)?;
        if candidate
            .delta
            .metadata
            .get(super::custody::CAPTURE_LINK)
            .is_some()
        {
            return Ok(None);
        }
        if candidate.delta.uri != uri
            || candidate.delta.metadata.get("stashd.filesystem.source") != Some(provenance)
        {
            return Err(Error::msg(
                "Sealed transaction does not belong to this Filesystem source",
            ));
        }
        let completion = verified_legacy_completion(self, &directory, id)?;
        Ok(Some(serde_json::json!({
            "status":"preserved","transaction_id":id,"item":completion.item,
        })))
    }

    pub(super) fn has_transaction(&self, id: &str) -> Result<bool> {
        present(
            &self.root,
            &format!("extensions/stashd-transactions/{}", bucket(id)?),
        )
    }

    pub(super) fn publish_captured(
        &self,
        publication: &Publication<'_>,
        id: &str,
        uri: &str,
        data: BTreeMap<String, Payload>,
        metadata: Value,
    ) -> Result<Completion> {
        self.publish_components(publication, id, uri, single_file_assets(data), metadata)
    }

    pub(super) fn publish_components(
        &self,
        publication: &Publication<'_>,
        id: &str,
        uri: &str,
        data: AssetPayloads,
        metadata: Value,
    ) -> Result<Completion> {
        let expected = data
            .iter()
            .map(|(key, files)| {
                let files = files
                    .iter()
                    .map(|(logical, payload)| match payload {
                        Payload::Acquired { evidence, .. } => {
                            Ok((logical.clone(), evidence.clone()))
                        }
                        _ => Err(Error::msg(
                            "Captured preservation requires exact accepted files",
                        )),
                    })
                    .collect::<Result<BTreeMap<_, _>>>()?;
                Ok((key.clone(), files))
            })
            .collect::<Result<BTreeMap<_, _>>>()?;
        if !self.has_transaction(id)? {
            let prepared =
                self.stage_candidate(id.into(), uri.into(), data, metadata.clone(), Vec::new())?;
            publication.sync()?;
            self.accept_candidate(prepared)?;
            publication.sync()?;
        }
        let directory = self.journal_directory(id)?;
        let (saved, _) = candidate_from(&directory, self, id)?;
        let mut metadata = metadata;
        compatible_metadata(&mut metadata)?;
        if saved.delta.uri != uri
            || saved.delta.metadata != metadata
            || saved.delta.changes.iter().count() != expected.len()
            || saved.delta.changes.iter().any(|(key, change)| {
                expected.get(key).is_none_or(|files| {
                    files.len() != change.files().count()
                        || change.files().any(|(logical, file)| {
                            files.get(logical).is_none_or(|evidence| {
                                (evidence.size, &evidence.digest) != (file.size, &file.digest)
                            })
                        })
                })
            })
        {
            return Err(Error::msg(
                "Preservation candidate conflicts with accepted custody",
            ));
        }
        recover(publication, id, &directory)
    }

    pub(super) fn release_captured(&self, publication: &Publication<'_>, id: &str) -> Result<()> {
        let directory = self.journal_directory(id)?;
        self.release_under_lock(publication, id, &directory)?;
        publication.sync()
    }

    /// Copy producer bytes into private custody and seal an immutable candidate.
    /// This does not publish any Item or Asset version.
    pub fn prepare_transaction(
        &self,
        id: String,
        uri: String,
        sources: BTreeMap<String, PathBuf>,
        metadata: Value,
        pins: Vec<Pin>,
    ) -> Result<Seal> {
        if metadata.get(super::custody::CAPTURE_LINK).is_some() {
            return Err(Error::msg("Reserved authority capture metadata"));
        }
        let sources = sources
            .into_iter()
            .map(|(key, path)| Ok((key, Payload::acquire(&path)?)))
            .collect::<Result<_>>()?;
        self.seal_transaction(id, uri, sources, metadata, pins)
    }

    fn seal_transaction(
        &self,
        id: String,
        uri: String,
        sources: BTreeMap<String, Payload>,
        metadata: Value,
        pins: Vec<Pin>,
    ) -> Result<Seal> {
        let prepared =
            self.stage_candidate(id, uri, single_file_assets(sources), metadata, pins)?;
        let _publication = self.publication()?;
        self.accept_candidate(prepared)
    }

    fn stage_candidate(
        &self,
        id: String,
        uri: String,
        sources: AssetPayloads,
        mut metadata: Value,
        pins: Vec<Pin>,
    ) -> Result<PreparedCandidate> {
        let bucket = bucket(&id)?;
        let item = item_id(&uri)?;
        for name in named_metadata(&metadata)?.keys() {
            validate_metadata_name(name)?;
        }
        compatible_metadata(&mut metadata)?;
        for pin in &pins {
            if !super::is_urn(&pin.object_id, "asset") {
                return Err(Error::msg("Precondition must pin an exact Asset version"));
            }
        }
        let before = self.verified_head(&item)?;
        let transactions = self.transaction_directory()?;
        let staged = tempfile::Builder::new()
            .prefix(&format!("{bucket}.preparing-"))
            .tempdir_in(descriptor_path(&transactions))?;
        let mut changes = BTreeMap::new();
        let mut count = 0;
        for (key, files) in sources {
            asset_id(&uri, &key)?;
            validate_metadata_name(&key)?;
            let mut components = BTreeMap::new();
            for (logical, payload) in files {
                let Payload::Acquired { mut file, evidence } = payload else {
                    return Err(Error::msg("Expected an acquired file"));
                };
                validate_component_path(&logical)?;
                let name = format!("custody-{count}");
                count += 1;
                let destination = staged.path().join(&name);
                io::copy(&mut file, &mut File::create(&destination)?)?;
                if Evidence::measure(File::open(&destination)?)? != evidence {
                    return Err(Error::msg(
                        "Private custody copy does not match acquisition",
                    ));
                }
                components.insert(
                    logical,
                    FileChange {
                        file: name,
                        size: evidence.size,
                        digest: evidence.digest,
                    },
                );
            }
            if components.is_empty() {
                return Err(Error::msg("Asset requires a custody file"));
            }
            let change = if components.len() == 1 {
                match components.remove("data.bin") {
                    Some(file) => Change::Single(file),
                    None => Change::Compound { components },
                }
            } else {
                Change::Compound { components }
            };
            changes.insert(key, change);
        }
        let preconditions = if pins.is_empty() {
            Value::Array(Vec::new())
        } else {
            serde_json::json!({ "pins": pins })
        };
        let candidate = Candidate {
            format: candidate_format(changes.values()).into(),
            vault: self.identity().urn().into(),
            base: before,
            delta: Delta {
                id: id.clone(),
                uri,
                changes: Named::new(changes),
                metadata,
                preconditions,
            },
        };
        let bytes = escaped_json(&candidate)?;
        if bytes.len() as u64 > MAX_JOURNAL {
            return Err(Error::msg("Transaction candidate exceeds supported size"));
        }
        let digest = sha512(bytes.as_bytes());
        fs::write(staged.path().join("candidate.json"), bytes)?;
        fs::write(staged.path().join("candidate.sha512"), &digest)?;
        boundary("transaction-candidate-ready");
        Ok(PreparedCandidate {
            candidate,
            digest,
            item,
            bucket,
            transactions,
            staged,
        })
    }

    fn accept_candidate(&self, prepared: PreparedCandidate) -> Result<Seal> {
        let PreparedCandidate {
            candidate,
            digest,
            item,
            bucket,
            transactions,
            staged,
        } = prepared;
        let id = &candidate.delta.id;
        let saved_digest = if present(&transactions, &bucket)? {
            let existing = confined_open(&transactions, &bucket, OFlags::DIRECTORY)?;
            let (saved, saved_digest) = candidate_from(&existing, self, id)?;
            if saved.delta != candidate.delta {
                return Err(Error::msg(
                    "An immutable candidate with different input already uses this ID",
                ));
            }
            if !present(&existing, "complete.json")? {
                for change in custody_files(&saved.delta) {
                    verify_custody(&existing, change)?;
                }
            }
            saved_digest
        } else {
            if self.object_head(&item, false)? != candidate.base {
                return Err(Error::msg(
                    "Item predecessor changed before transaction sealing",
                ));
            }
            renameat_with(
                CWD,
                staged.path(),
                &transactions,
                &bucket,
                RenameFlags::NOREPLACE,
            )?;
            boundary("transaction-candidate-sealed");
            digest
        };
        Ok(Seal {
            status: "sealed",
            transaction_id: id.clone(),
            candidate_sha512: saved_digest,
        })
    }

    pub(crate) fn historical_external(
        &self,
        id: &str,
        uri: &str,
        binding: &Value,
    ) -> Result<Option<Value>> {
        let path = format!("extensions/stashd-transactions/{}", bucket(id)?);
        if !present(&self.root, &path)? {
            return Ok(None);
        }
        let directory = self.journal_directory(id)?;
        let (candidate, _) = candidate_from(&directory, self, id)?;
        if candidate
            .delta
            .metadata
            .get(super::custody::CAPTURE_LINK)
            .is_some()
        {
            return Ok(None);
        }
        let provenance = &candidate.delta.metadata["stashd.external.acquisition"];
        if candidate.delta.uri != uri || &provenance["binding"] != binding {
            return Err(Error::msg(
                "Sealed transaction does not belong to this external acquisition",
            ));
        }
        let outcome = &provenance["outcome"];
        let status = match (outcome.as_str(), outcome["tag"].as_str()) {
            (Some("complete"), _) => "preserved",
            (_, Some("partial")) => "partial",
            _ => return Err(Error::msg("Invalid sealed acquisition outcome")),
        };
        let completion = verified_legacy_completion(self, &directory, id)?;
        Ok(Some(serde_json::json!({
            "status":status,"transaction_id":id,"item":completion.item,
        })))
    }

    /// Replay the exact plan in a sealed local journal, adopting only verified
    /// versions bound to this transaction. Refuse missing or contradictory
    /// intent without promoting, replacing, or deleting evidence.
    pub fn recover_transaction(&self, id: &str) -> Result<Completion> {
        let publication = self.publication()?;
        let directory = self.journal_directory(id)?;
        self.require_manual_transaction(&directory, id)?;
        recover(&publication, id, &directory)
    }

    /// Release only candidate-owned copies after verifying the committed vault
    /// and persisting an immutable authorization. Replays can finish an
    /// interrupted release without requiring already removed copies.
    pub fn release_transaction_custody(&self, id: &str) -> Result<Completion> {
        let publication = self.durable_publication()?;
        let directory = self.journal_directory(id)?;
        self.require_manual_transaction(&directory, id)?;
        let released = self.release_under_lock(&publication, id, &directory)?;
        publication.sync()?;
        Ok(released)
    }

    fn require_manual_transaction(&self, directory: &File, id: &str) -> Result<()> {
        let (candidate, _) = candidate_from(directory, self, id)?;
        let metadata = &candidate.delta.metadata;
        if metadata.get(super::custody::CAPTURE_LINK).is_some() {
            return Err(Error::msg(
                "Acquisition publication and release must go through Vault custody",
            ));
        }
        if metadata.get("stashd.filesystem.source").is_some()
            || metadata.get("stashd.external.acquisition").is_some()
        {
            verified_legacy_completion(self, directory, id)?;
        }
        Ok(())
    }

    fn release_under_lock(
        &self,
        publication: &Publication<'_>,
        id: &str,
        directory: &File,
    ) -> Result<Completion> {
        if !present(directory, "complete.json")? {
            return Err(Error::msg(
                "Cannot release custody before verified completion",
            ));
        }
        let completion = recover(publication, id, directory)?;
        let (candidate, digest) = candidate_from(directory, self, id)?;
        let release = Release {
            completion,
            candidate: digest,
        };
        let authorized = present(directory, "custody-release.json")?;
        if authorized && evidence::<Release>(directory, "custody-release.json")?.0 != release {
            return Err(Error::msg("Custody release contradicts completed evidence"));
        }
        let mut remove = Vec::new();
        for change in custody_files(&candidate.delta) {
            validate_custody_name(&change.file)?;
            if present(directory, &change.file)? {
                verify_custody(directory, change)?;
                remove.push(change.file.as_str());
            } else if !authorized {
                return Err(Error::msg("Missing custody requires containment"));
            }
        }
        if !authorized {
            publication.sync()?;
            save_evidence(directory, "custody-release.json", &release)?;
        }
        publication.sync()?;
        boundary("transaction-custody-authorized");
        for file in remove {
            unlinkat(directory, file, AtFlags::empty())?;
            boundary("transaction-custody-unlinked");
        }
        Ok(Completion {
            status: "released".into(),
            ..release.completion
        })
    }

    fn journal_directory(&self, id: &str) -> Result<File> {
        let path = format!("extensions/stashd-transactions/{}", bucket(id)?);
        Ok(confined_open(&self.root, &path, OFlags::DIRECTORY)?)
    }

    pub(super) fn verify_filesystem_journals(
        &self,
        input: &str,
        valid_path: fn(&str) -> bool,
    ) -> Result<BTreeMap<String, String>> {
        use super::projection::{filesystem_path, insert_source_claim, unavailable_io};

        let journals = self.transaction_directory()?;
        let mut claims = BTreeMap::new();
        let mut relevant = Vec::new();
        for name in directory_names(&journals)? {
            if name.len() != 64 || !name.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                continue;
            }
            let directory = match confined_open(&journals, &name, OFlags::DIRECTORY) {
                Ok(directory) => directory,
                Err(error)
                    if !unavailable_io(&error) || error.raw_os_error() == Some(libc::ELOOP) =>
                {
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            let bytes = match read_small(&directory, "candidate.json", MAX_JOURNAL) {
                Ok(bytes) => bytes,
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::InvalidData
                    ) =>
                {
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            let Ok(witness) = crate::json::decode(&bytes) else {
                // Unreadable bytes cannot establish which Input owns this journal.
                continue;
            };
            let Some(path) = filesystem_path(&witness["delta"]["metadata"], input, valid_path)?
            else {
                continue;
            };
            let candidate: Candidate = decode(&bytes)?;
            let id = candidate.delta.id;
            if bucket(&id)? != name {
                return Err(Error::msg(
                    "Relevant transaction journal is in the wrong bucket",
                ));
            }
            candidate_from(&directory, self, &id)?;
            insert_source_claim(&mut claims, path, &candidate.delta.uri)?;
            relevant.push(id);
        }
        for id in relevant {
            let directory = self.journal_directory(&id)?;
            verified_legacy_completion(self, &directory, &id)?;
        }
        Ok(claims)
    }
}

fn ambiguous(id: &str) -> Error {
    Error::msg(format!(
        "Ambiguous legacy acquisition seal {id}; evidence retained for reconciliation"
    ))
}

fn verified_legacy_completion(vault: &Vault, directory: &File, id: &str) -> Result<Completion> {
    if !present(directory, "complete.json")? {
        return Err(ambiguous(id));
    }
    let (candidate, digest) = candidate_from(directory, vault, id)?;
    let (plan, plan_digest) = evidence::<Plan>(directory, "plan.json")?;
    if plan.candidate != digest {
        return Err(Error::msg(
            "Completed legacy plan contradicts its candidate",
        ));
    }
    validate_plan(vault, &candidate, &plan)?;
    let binding = TransactionBinding {
        id: id.into(),
        candidate: digest,
        plan: plan_digest,
    };
    for ((key, change), (_, step)) in candidate.delta.changes.iter().zip(plan.assets.iter()) {
        verify_asset(vault, &candidate, key, change, step, &binding)?;
    }
    verify_item(vault, &plan, &binding)?;
    let expected = Completion {
        status: "complete".into(),
        transaction_id: id.into(),
        item: Pin {
            object_id: plan.item.object_id,
            version: plan.item.version,
        },
    };
    let (saved, _) = evidence::<Completion>(directory, "complete.json")?;
    if saved != expected {
        return Err(Error::msg(
            "Completed legacy evidence contradicts its exact publication",
        ));
    }
    Ok(saved)
}

fn bucket(id: &str) -> Result<String> {
    if id.is_empty() || id.len() > 512 || id.bytes().any(|b| b.is_ascii_control()) {
        return Err(Error::msg("Expected a bounded preservation transaction ID"));
    }
    Ok(format!("{:x}", Sha256::digest(id)))
}

fn candidate_from(directory: &File, vault: &Vault, id: &str) -> Result<(Candidate, String)> {
    let bytes = read_small(directory, "candidate.json", MAX_JOURNAL)?;
    let candidate_digest = sha512(&bytes);
    if read_small(directory, "candidate.sha512", 128)? != candidate_digest.as_bytes() {
        return Err(Error::msg("Candidate seal differs from the retained bytes"));
    }
    let candidate: Candidate = decode(&bytes)?;
    if candidate.format
        != candidate_format(candidate.delta.changes.iter().map(|(_, change)| change))
        || candidate.vault != vault.identity().urn()
        || candidate.delta.id != id
    {
        return Err(Error::msg(
            "Candidate does not match the requested transaction or Vault",
        ));
    }
    for (_, change) in candidate.delta.changes.iter() {
        if change.files().count() == 0 {
            return Err(Error::msg("Asset requires a custody file"));
        }
        for (logical, _) in change.files() {
            validate_component_path(logical)?;
        }
    }
    Ok((candidate, candidate_digest))
}

fn candidate_format<'a>(mut changes: impl Iterator<Item = &'a Change>) -> &'static str {
    if changes.any(|change| matches!(change, Change::Compound { .. })) {
        "stashd-transaction-2"
    } else {
        "stashd-transaction-1"
    }
}

fn recover(publication: &Publication<'_>, id: &str, directory: &File) -> Result<Completion> {
    let vault = publication.vault;
    let (candidate, candidate_digest) = candidate_from(directory, vault, id)?;
    let completion_exists = present(directory, "complete.json")?;
    let (plan, plan_digest) = if present(directory, "plan.json")? {
        evidence::<Plan>(directory, "plan.json")?
    } else {
        if completion_exists {
            return Err(Error::msg("Completion has no immutable publication plan"));
        }
        let plan = create_plan(vault, &candidate, &candidate_digest, directory)?;
        let digest = save_evidence(directory, "plan.json", &plan)?;
        publication.sync()?;
        boundary("transaction-plan-saved");
        (plan, digest)
    };
    if plan.candidate != candidate_digest {
        return Err(Error::msg("Plan does not bind the sealed candidate"));
    }
    validate_plan(vault, &candidate, &plan)?;
    let completion = Completion {
        status: "complete".into(),
        transaction_id: id.into(),
        item: Pin {
            object_id: plan.item.object_id.clone(),
            version: plan.item.version,
        },
    };
    if completion_exists && evidence::<Completion>(directory, "complete.json")?.0 != completion {
        return Err(Error::msg(
            "Completion evidence contradicts planned publication",
        ));
    }
    let binding = TransactionBinding {
        id: id.into(),
        candidate: candidate_digest,
        plan: plan_digest,
    };
    let mut pending_assets = BTreeMap::new();
    // Preflight every step and still-required custody before publishing even
    // one Object. Passing the intended version number is never sufficient.
    let mut seen = BTreeSet::new();
    for ((key, change), (_, step)) in candidate.delta.changes.iter().zip(plan.assets.iter()) {
        let mut custody = BTreeMap::new();
        for (logical, file) in change.files() {
            validate_custody_name(&file.file)?;
            if !seen.insert(&file.file) {
                return Err(Error::msg("Custody file names must be unique"));
            }
            if !completion_exists {
                custody.insert(logical.to_owned(), verify_custody(directory, file)?);
            }
        }
        let progress = asset_progress(vault, &candidate, key, change, step, &binding)?;
        if !matches!(progress, StepProgress::Published) {
            if completion_exists {
                return Err(Error::msg(
                    "Completed transaction lost an acknowledged Asset version",
                ));
            }
            pending_assets.insert(key, (step, change, custody, progress));
        }
    }
    let item = item_progress(vault, &plan, &binding, !pending_assets.is_empty())?;
    if completion_exists && !matches!(item, StepProgress::Published) {
        return Err(Error::msg(
            "Completed transaction lost its acknowledged Item version",
        ));
    }
    for (key, (step, change, payloads, progress)) in pending_assets {
        if let StepProgress::Detached(digest) = progress {
            publication.acknowledge_detached(&step.object_id, step.version, &digest)?;
        } else {
            publication.publish_asset(
                candidate.delta.uri.clone(),
                key.clone(),
                payloads,
                Some(binding.clone()),
            )?;
        }
        verify_asset(vault, &candidate, key, change, step, &binding)?;
        boundary("transaction-asset-verified");
    }
    match item {
        StepProgress::Published => {}
        StepProgress::Detached(digest) => {
            publication.acknowledge_detached(&plan.item.object_id, plan.item.version, &digest)?;
            verify_item(vault, &plan, &binding)?;
        }
        StepProgress::Unstarted => {
            publication.publish_item(
                candidate.delta.uri.clone(),
                plan.metadata.clone(),
                plan.pins.clone(),
                Some(binding.clone()),
            )?;
            boundary("transaction-item-published");
            verify_item(vault, &plan, &binding)?;
        }
    }
    if !completion_exists {
        save_evidence(directory, "complete.json", &completion)?;
        publication.sync()?;
        boundary("transaction-complete");
    }
    Ok(completion)
}

fn validate_plan(vault: &Vault, candidate: &Candidate, plan: &Plan) -> Result<()> {
    let uri = &candidate.delta.uri;
    plan.item.check(&item_id(uri)?)?;
    if candidate.base != plan.item.before
        || !plan.assets.iter().map(|(key, _)| key).eq(candidate
            .delta
            .changes
            .iter()
            .map(|(key, _)| key))
    {
        return Err(Error::msg(
            "Plan predecessor or Asset set differs from the sealed candidate",
        ));
    }
    let (metadata, pins) = outcome(vault, candidate, &plan.item.object_id, &plan.assets)?;
    if metadata != plan.metadata || pins != plan.pins {
        return Err(Error::msg(
            "Plan is not the sealed delta applied to its predecessor",
        ));
    }
    Ok(())
}

fn create_plan(
    vault: &Vault,
    candidate: &Candidate,
    digest: &str,
    directory: &File,
) -> Result<Plan> {
    let id = &candidate.delta.id;
    let uri = &candidate.delta.uri;
    let item = Step::plan(vault, item_id(uri)?, id)?;
    if item.before != candidate.base {
        return Err(Error::msg("Item predecessor changed before preservation"));
    }
    let mut assets = BTreeMap::new();
    let mut seen = BTreeSet::new();
    for (key, change) in candidate.delta.changes.iter() {
        for (_, file) in change.files() {
            if !seen.insert(&file.file) {
                return Err(Error::msg("Custody file names must be unique"));
            }
        }
        assets.insert(key.clone(), Step::plan(vault, asset_id(uri, key)?, id)?);
        for (_, file) in change.files() {
            verify_custody(directory, file)?;
        }
    }
    let assets = Named::new(assets);
    let (metadata, pins) = outcome(vault, candidate, &item.object_id, &assets)?;
    Ok(Plan {
        candidate: digest.into(),
        assets,
        item,
        metadata,
        pins,
    })
}

fn outcome(
    vault: &Vault,
    candidate: &Candidate,
    item: &str,
    assets: &Named<Step>,
) -> Result<(Value, Vec<Pin>)> {
    let uri = &candidate.delta.uri;
    let (base_metadata, mut pins) = if let Some(version) = candidate.base {
        let (_, prior) = vault.read_item(item, Some(version))?;
        (prior.metadata, prior.pins)
    } else {
        (Value::Array(Vec::new()), Vec::new())
    };
    let preconditions = named_metadata(&candidate.delta.preconditions)?;
    if preconditions.keys().any(|key| key != "pins") {
        return Err(Error::msg("Unsupported transaction precondition"));
    }
    if let Some(required) = preconditions.get("pins") {
        let required: Vec<Pin> = serde_json::from_value(required.clone())?;
        if required.iter().any(|pin| !pins.contains(pin)) {
            return Err(Error::msg(
                "Exact-pin precondition does not match the predecessor",
            ));
        }
    }
    for pin in &pins {
        verify_pin(vault, uri, pin)?;
    }
    let delta = named_metadata(&candidate.delta.metadata)?;
    let mut metadata = match base_metadata {
        Value::Array(values) => values
            .into_iter()
            .enumerate()
            .map(|(index, value)| (index.to_string(), value))
            .collect(),
        Value::Object(fields) => fields,
        _ => return Err(Error::msg("Invalid predecessor metadata")),
    };
    for (key, value) in delta {
        validate_metadata_name(&key)?;
        metadata.insert(key, value);
    }
    for (key, step) in assets.iter() {
        step.check(&asset_id(uri, key)?)?;
        let pin = Pin {
            object_id: step.object_id.clone(),
            version: step.version,
        };
        if let Some(previous) = pins
            .iter_mut()
            .find(|previous| previous.object_id == pin.object_id)
        {
            *previous = pin;
        } else {
            pins.push(pin);
        }
    }
    let mut metadata = Value::Object(metadata);
    compatible_metadata(&mut metadata)?;
    Ok((metadata, pins))
}

fn validate_metadata_name(name: &str) -> Result<()> {
    if name
        .parse::<i64>()
        .is_ok_and(|index| index.to_string() == name)
    {
        return Err(Error::msg("Transaction keys must be named fields"));
    }
    Ok(())
}

pub(super) fn compatible_metadata(value: &mut Value) -> Result<()> {
    match value {
        Value::Object(fields) => {
            for (_, value) in fields.iter_mut() {
                compatible_metadata(value)?;
            }
            // The v1 plan hash is over the PHP JSON encoding. An ordered
            // object with keys 0..n becomes a list on PHP's round trip.
            if fields
                .keys()
                .enumerate()
                .all(|(index, key)| index.to_string() == *key)
            {
                *value = Value::Array(std::mem::take(fields).into_values().collect());
            }
        }
        Value::Array(values) => {
            for value in values {
                compatible_metadata(value)?;
            }
        }
        Value::Number(number) if !number.is_i64() => {
            let value = number
                .as_f64()
                .filter(|value| value.is_finite())
                .ok_or_else(|| Error::msg("Transaction metadata number is outside v1 range"))?;
            let scientific = format!("{value:e}");
            let (fraction, exponent) = scientific.split_once('e').expect("scientific number");
            let exponent: i32 = exponent.parse()?;
            let canonical = if (-4..=16).contains(&exponent) {
                let mut fixed = value.to_string();
                if !fixed.contains('.') {
                    fixed.push_str(".0");
                }
                fixed
            } else {
                let decimal = if fraction.contains('.') { "" } else { ".0" };
                format!("{fraction}{decimal}e{exponent:+}")
            };
            *number = canonical.parse()?;
        }
        _ => {}
    }
    Ok(())
}

fn named_metadata(value: &Value) -> Result<Map<String, Value>> {
    match value {
        Value::Object(fields) => Ok(fields.clone()),
        Value::Array(values) if values.is_empty() => Ok(Map::new()),
        _ => Err(Error::msg(
            "Transaction requires named metadata or preconditions",
        )),
    }
}

fn verify_custody(directory: &File, change: &FileChange) -> Result<Payload> {
    validate_custody_name(&change.file)?;
    let mut file = open_regular(directory, &change.file)?;
    let evidence = Evidence::measure(&mut file)?;
    if evidence.size != change.size || evidence.digest != change.digest {
        return Err(Error::msg("Custody bytes differ from the sealed candidate"));
    }
    file.rewind()?;
    Ok(Payload::Acquired { file, evidence })
}

fn validate_component_path(path: &str) -> Result<()> {
    // Progressive callers encode components as flat logical files, so there
    // is no collision with the Asset record or a file/directory prefix.
    if !super::ocfl::safe_path(path) || path.contains('/') {
        return Err(Error::msg("Invalid logical component path"));
    }
    Ok(())
}

fn validate_custody_name(name: &str) -> Result<()> {
    let digits = name.strip_prefix("custody-");
    if !digits
        .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err(Error::msg("Unsafe custody identity"));
    }
    Ok(())
}

fn verify_asset(
    vault: &Vault,
    candidate: &Candidate,
    key: &str,
    change: &Change,
    step: &Step,
    binding: &TransactionBinding,
) -> Result<()> {
    let asset = vault.read_asset(&step.object_id, step.version)?;
    verify_asset_record(&asset, candidate, key, change, binding)
}

fn asset_progress(
    vault: &Vault,
    candidate: &Candidate,
    key: &str,
    change: &Change,
    step: &Step,
    binding: &TransactionBinding,
) -> Result<StepProgress> {
    Ok(match step.progress(vault)? {
        PlannedPublication::Unstarted => StepProgress::Unstarted,
        PlannedPublication::Published => {
            verify_asset(vault, candidate, key, change, step, binding)?;
            StepProgress::Published
        }
        PlannedPublication::Detached(snapshot, digest) => {
            let (record, _) = verified_asset(&step.object_id, *snapshot, None)?;
            verify_asset_record(&record, candidate, key, change, binding)?;
            StepProgress::Detached(digest)
        }
    })
}

fn item_progress(
    vault: &Vault,
    plan: &Plan,
    binding: &TransactionBinding,
    outstanding_assets: bool,
) -> Result<StepProgress> {
    Ok(match plan.item.progress(vault)? {
        PlannedPublication::Unstarted => StepProgress::Unstarted,
        _ if outstanding_assets => {
            return Err(Error::msg("Item was published without all required Assets"));
        }
        PlannedPublication::Published => {
            verify_item(vault, plan, binding)?;
            StepProgress::Published
        }
        PlannedPublication::Detached(snapshot, digest) => {
            if snapshot.state.len() != 1 {
                return Err(Error::msg(
                    "Detached Item contains unexpected logical files",
                ));
            }
            let (_, record) = verified_item(&plan.item.object_id, *snapshot)?;
            verify_item_record(vault, &record, plan, binding)?;
            StepProgress::Detached(digest)
        }
    })
}

fn verify_asset_record(
    asset: &AssetRecord,
    candidate: &Candidate,
    key: &str,
    change: &Change,
    binding: &TransactionBinding,
) -> Result<()> {
    if asset.transaction.as_ref() != Some(binding)
        || asset.item_uri != candidate.delta.uri
        || asset.asset_key != key
        || asset.files.len() != change.files().count()
        || change.files().any(|(logical, expected)| {
            asset
                .files
                .get(logical)
                .is_none_or(|file| file.size != expected.size || file.digest != expected.digest)
        })
    {
        return Err(Error::msg(
            "Planned Asset lacks the exact accepted custody and transaction binding",
        ));
    }
    Ok(())
}

fn verify_item(vault: &Vault, plan: &Plan, binding: &TransactionBinding) -> Result<()> {
    let (_, item) = vault.read_item(&plan.item.object_id, Some(plan.item.version))?;
    verify_item_record(vault, &item, plan, binding)
}

fn verify_item_record(
    vault: &Vault,
    item: &ItemRecord,
    plan: &Plan,
    binding: &TransactionBinding,
) -> Result<()> {
    if item.transaction.as_ref() != Some(binding)
        || item.pins != plan.pins
        || item.metadata != plan.metadata
    {
        return Err(Error::msg(
            "Published Item does not match the exact plan and transaction binding",
        ));
    }
    for pin in &item.pins {
        verify_pin(vault, &item.uri, pin)?;
    }
    Ok(())
}

pub(super) fn verify_pin(vault: &Vault, uri: &str, pin: &Pin) -> Result<()> {
    if vault.read_asset(&pin.object_id, pin.version)?.item_uri != uri {
        return Err(Error::msg("Pinned Asset belongs to a different Item"));
    }
    Ok(())
}

fn present(parent: &File, name: &str) -> Result<bool> {
    match statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(_) => Ok(true),
        Err(rustix::io::Errno::NOENT) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn evidence<T: DeserializeOwned>(directory: &File, name: &str) -> Result<(T, String)> {
    let envelope: Envelope = decode(&read_small(directory, name, MAX_JOURNAL)?)?;
    if sha512(envelope.json.as_bytes()) != envelope.sha512 {
        return Err(Error::msg("Transaction evidence checksum differs"));
    }
    Ok((decode(envelope.json.as_bytes())?, envelope.sha512))
}

fn save_evidence(directory: &File, name: &str, record: &impl Serialize) -> Result<String> {
    let json = escaped_json(record)?;
    let digest = sha512(json.as_bytes());
    let envelope = Envelope {
        sha512: digest.clone(),
        json,
    };
    let bytes = serde_json::to_vec(&envelope)?;
    if bytes.len() as u64 > MAX_JOURNAL {
        return Err(Error::msg("Transaction journal exceeds supported size"));
    }
    let root = descriptor_path(directory);
    let mut staging = tempfile::Builder::new()
        .prefix(&format!("{name}.tmp-"))
        .tempfile_in(&root)?;
    staging.write_all(&bytes)?;
    staging.persist_noclobber(root.join(name))?;
    Ok(digest)
}

fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    crate::json::decode(bytes)?;
    Ok(serde_json::from_slice(bytes)?)
}

fn strict_value<'de, D: serde::Deserializer<'de>>(
    decoder: D,
) -> std::result::Result<Value, D::Error> {
    let value = Box::<serde_json::value::RawValue>::deserialize(decoder)?;
    crate::json::decode(value.get().as_bytes()).map_err(serde::de::Error::custom)
}
