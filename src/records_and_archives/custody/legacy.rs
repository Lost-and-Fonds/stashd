use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read, Seek, Write};

use laravel::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256, Sha512};

use super::{Binding, FailureKind, ScopeId, failure, storage};
use crate::records_and_archives::ocfl::Payload;
use crate::records_and_archives::records::ItemRecord;
use crate::records_and_archives::{Evidence, Vault, asset_id};

pub(super) const METADATA: &str = "stashd.external.acquisition";
const MAGIC: &[u8; 8] = b"STASHD19";
const MAX_HEADER: u64 = 16 * 1024 * 1024;
const MAX_PAYLOAD: u64 = 16 * 1024 * 1024;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Legacy {
    binding: Value,
    outcome: Value,
    artifacts: Vec<Artifact>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Artifact {
    asset_key: String,
    descriptor: Value,
}

fn invalid() -> Error {
    failure(
        FailureKind::Integrity,
        "Invalid or contradictory v0.19 custody bundle",
    )
}

pub(crate) fn legacy_binding(uri: String, provenance: &Value) -> Result<Binding> {
    Ok(Binding {
        item: uri,
        producer: "external/v0.19".into(),
        source: format!("{:x}", Sha256::digest(serde_json::to_vec(provenance)?)),
    })
}

/// Called only with a fully validated result from the hosted v0.19 lifecycle.
pub(crate) fn pack_legacy(
    scope: ScopeId,
    binding: Value,
    outcome: Value,
    files: Vec<(File, Value)>,
) -> Result<File> {
    let mut inputs = Vec::with_capacity(files.len());
    let artifacts = files
        .into_iter()
        .enumerate()
        .map(|(index, (file, descriptor))| {
            inputs.push(file);
            Artifact {
                asset_key: format!("acquisition.{scope}.{index}"),
                descriptor,
            }
        })
        .collect();
    let mut metadata = serde_json::to_value(Legacy {
        binding,
        outcome,
        artifacts,
    })?;
    crate::records_and_archives::transactions::compatible_metadata(&mut metadata)?;
    let manifest: Legacy = serde_json::from_value(metadata)?;
    manifest.validate(scope)?;
    let mut bundle = tempfile::tempfile()?;
    bundle.write_all(&manifest.header()?)?;
    for (mut file, artifact) in inputs.into_iter().zip(&manifest.artifacts) {
        file.rewind()?;
        let size = artifact.size()?;
        if io::copy(&mut (&file).take(size + 1), &mut bundle)? != size {
            return Err(invalid());
        }
    }
    bundle.rewind()?;
    Ok(bundle)
}

impl Artifact {
    fn size(&self) -> Result<u64> {
        let value = self.descriptor["size-bytes"].as_str().ok_or_else(invalid)?;
        value
            .parse::<u64>()
            .ok()
            .filter(|size| size.to_string() == value && *size <= MAX_PAYLOAD)
            .ok_or_else(invalid)
    }
}

impl Legacy {
    pub(super) fn partial(&self) -> bool {
        self.outcome.as_str() != Some("complete")
    }

    fn validate(&self, scope: ScopeId) -> Result<u64> {
        if self.partial()
            && (self.outcome["tag"].as_str() != Some("partial")
                || self.outcome["value"].as_array().is_none_or(Vec::is_empty))
        {
            return Err(invalid());
        }
        let mut total: u64 = 0;
        for (index, artifact) in self.artifacts.iter().enumerate() {
            if artifact.asset_key != format!("acquisition.{scope}.{index}")
                || artifact.descriptor.get("reference").is_some()
            {
                return Err(invalid());
            }
            total = total
                .checked_add(artifact.size()?)
                .filter(|total| *total <= MAX_PAYLOAD)
                .ok_or_else(invalid)?;
        }
        Ok(total)
    }

    fn header(&self) -> Result<Vec<u8>> {
        let manifest = serde_json::to_vec(self)?;
        let size = manifest.len() as u64;
        if size > MAX_HEADER {
            return Err(invalid());
        }
        let mut header = Vec::with_capacity(16 + manifest.len());
        header.extend_from_slice(MAGIC);
        header.extend_from_slice(&size.to_be_bytes());
        header.extend(manifest);
        Ok(header)
    }

    pub(super) fn read(
        file: &mut File,
        scope: ScopeId,
        binding: &Binding,
        partial: bool,
    ) -> Result<Self> {
        let mut prefix = [0; 16];
        file.read_exact(&mut prefix)?;
        let size = u64::from_be_bytes(prefix[8..].try_into().expect("fixed header prefix"));
        if &prefix[..8] != MAGIC || size > MAX_HEADER {
            return Err(invalid());
        }
        let mut bytes = vec![0; size as usize];
        file.read_exact(&mut bytes)?;
        let manifest: Self = storage::decode(&bytes)?;
        let payload = manifest.validate(scope)?;
        if manifest.partial() != partial
            || legacy_binding(binding.item.clone(), &manifest.binding)? != *binding
            || 16 + size + payload != file.metadata()?.len()
            || manifest.header()?[16..] != bytes
        {
            return Err(invalid());
        }
        Ok(manifest)
    }

    pub(super) fn files(&self, mut file: File) -> Result<BTreeMap<String, Payload>> {
        self.artifacts
            .iter()
            .map(|artifact| {
                let mut saved = tempfile::tempfile()?;
                let size = artifact.size()?;
                if io::copy(&mut (&mut file).take(size), &mut saved)? != size {
                    return Err(invalid());
                }
                saved.rewind()?;
                let evidence = Evidence::measure(&mut saved)?;
                saved.rewind()?;
                Ok((
                    artifact.asset_key.clone(),
                    Payload::Acquired {
                        file: saved,
                        evidence,
                    },
                ))
            })
            .collect()
    }

    pub(super) fn archived(
        vault: &Vault,
        item: &ItemRecord,
        scope: ScopeId,
        binding: &Binding,
        partial: bool,
        expected: &Evidence,
    ) -> Result<()> {
        let manifest: Self =
            serde_json::from_value(item.metadata.get(METADATA).cloned().ok_or_else(invalid)?)?;
        let size = manifest.validate(scope)?;
        let header = manifest.header()?;
        if manifest.partial() != partial
            || legacy_binding(binding.item.clone(), &manifest.binding)? != *binding
            || header.len() as u64 + size != expected.size
        {
            return Err(invalid());
        }
        let mut hash = Sha512::new();
        hash.update(header);
        for artifact in &manifest.artifacts {
            let id = asset_id(&binding.item, &artifact.asset_key)?;
            let pin = item
                .pins
                .iter()
                .find(|pin| pin.object_id == id)
                .ok_or_else(invalid)?;
            let asset = vault.read_asset(&id, pin.version)?;
            if asset.item_uri != binding.item
                || asset.asset_key != artifact.asset_key
                || asset.files.len() != 1
                || asset.transaction.as_ref() != item.transaction.as_ref()
            {
                return Err(invalid());
            }
            let mut file = vault.read_file(&id, pin.version, "data.bin")?;
            if io::copy(&mut file, &mut hash)? != artifact.size()? {
                return Err(invalid());
            }
        }
        if format!("{:x}", hash.finalize()) != expected.digest {
            return Err(invalid());
        }
        Ok(())
    }

    pub(super) fn metadata(&self, link: Value) -> Value {
        json!({ (METADATA): self, (super::capture::LINK): link })
    }
}
