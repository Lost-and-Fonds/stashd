use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::path::PathBuf;

use laravel::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use super::ocfl::{Evidence, Payload, Publication, Snapshot, Version, safe_path};
use super::{Vault, is_urn, item_id};

const ITEM_RECORD: &str = "item.json";
const ITEM_IDENTITY: &str = "exact-uri-v1";
const ASSET_RECORD: &str = ".stashd/asset.json";
const ASSET_IDENTITY: &str = "exact-item-uri-key-v1";

pub fn asset_id(uri: &str, key: &str) -> Result<String> {
    let item = item_id(uri)?;
    if !safe_path(key) {
        return Err(Error::msg("Asset key must be a safe relative path"));
    }
    // The identity hashes the published v1 JSON preimage, including escaped
    // slashes and lowercase UTF-16 escapes inherited from its first producer.
    let preimage = format!(
        "stashd:asset:{ASSET_IDENTITY}:{}",
        escaped_json(&[item.as_str(), key])?
    );
    Ok(format!(
        "urn:stashd:asset:{}",
        Uuid::new_v5(&Uuid::NAMESPACE_URL, preimage.as_bytes())
    ))
}

pub(super) fn escaped_json(input: &impl Serialize) -> Result<String> {
    let mut text = String::new();
    for ch in serde_json::to_string(input)?.chars() {
        match ch {
            '/' => text.push_str("\\/"),
            ch if ch.is_ascii() => text.push(ch),
            ch => {
                use std::fmt::Write;
                for code in ch.encode_utf16(&mut [0; 2]) {
                    write!(&mut text, "\\u{code:04x}")?;
                }
            }
        }
    }
    Ok(text)
}

#[derive(Deserialize, Serialize)]
pub struct AssetRecord {
    format: String,
    schema_version: u32,
    identity_policy: String,
    pub object_id: String,
    pub item_object_id: String,
    pub item_uri: String,
    pub asset_key: String,
    acquisition: String,
    pub files: BTreeMap<String, Evidence>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) transaction: Option<TransactionBinding>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Pin {
    pub object_id: String,
    pub version: Version,
}

#[derive(Deserialize, Serialize)]
pub struct ItemRecord {
    format: String,
    version: u32,
    identity_policy: String,
    pub object_id: String,
    pub uri: String,
    pub metadata: Value,
    pub pins: Vec<Pin>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) transaction: Option<TransactionBinding>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TransactionBinding {
    pub id: String,
    pub candidate: String,
    pub plan: String,
}

impl Vault {
    /// Preserve a complete Asset snapshot. All source files are acquired into
    /// private file handles before the Vault is locked.
    pub fn preserve_asset(
        &self,
        uri: String,
        key: String,
        sources: BTreeMap<String, PathBuf>,
    ) -> Result<(Version, AssetRecord)> {
        asset_id(&uri, &key)?;
        if sources.is_empty() {
            return Err(Error::msg("An Asset must contain at least one file"));
        }
        for logical in sources.keys() {
            if !asset_path(logical)
                || logical
                    .match_indices('/')
                    .any(|(end, _)| sources.contains_key(&logical[..end]))
            {
                return Err(Error::msg("Invalid or conflicting Asset logical path"));
            }
        }
        let mut payloads = BTreeMap::new();
        for (logical, source) in sources {
            let payload = Payload::acquire(&source)?;
            payloads.insert(logical, payload);
        }
        self.publication()?.publish_asset(uri, key, payloads, None)
    }

    pub fn read_asset(&self, object_id: &str, version: Version) -> Result<AssetRecord> {
        verified_asset(object_id, self.snapshot(object_id, Some(version))?, None)
            .map(|(record, _)| record)
    }

    /// Verify the entire exact version of an Asset, returning the owned file
    /// for a logical path in that snapshot.
    pub fn read_asset_file(
        &self,
        object_id: &str,
        version: Version,
        path: &str,
    ) -> Result<(File, Evidence)> {
        let (_, file) = verified_asset(
            object_id,
            self.snapshot(object_id, Some(version))?,
            Some(path),
        )?;
        file.ok_or_else(|| Error::msg("Logical path is absent from the requested Asset version"))
    }

    pub fn commit_item(
        &self,
        uri: String,
        metadata: Value,
        pins: Vec<Pin>,
    ) -> Result<(Version, ItemRecord)> {
        self.publication()?.publish_item(uri, metadata, pins, None)
    }

    pub fn read_item(
        &self,
        object_id: &str,
        version: Option<Version>,
    ) -> Result<(Version, ItemRecord)> {
        verified_item(object_id, self.snapshot(object_id, version)?)
    }

    pub(crate) fn verified_item_head(&self, object_id: &str) -> Result<Option<Version>> {
        let Some(head) = self.object_head(object_id, false)? else {
            return Ok(None);
        };
        let (_, item) = self.read_item(object_id, Some(head))?;
        for pin in &item.pins {
            super::transactions::verify_pin(self, &item.uri, pin)?;
        }
        Ok(Some(head))
    }
}

impl Publication<'_> {
    pub(super) fn publish_asset(
        &self,
        uri: String,
        key: String,
        mut payloads: BTreeMap<String, Payload>,
        transaction: Option<TransactionBinding>,
    ) -> Result<(Version, AssetRecord)> {
        let mut files = BTreeMap::new();
        for (logical, payload) in &payloads {
            match payload {
                Payload::Acquired { evidence, .. } => {
                    files.insert(logical.clone(), evidence.clone())
                }
                Payload::Record(_) => {
                    return Err(Error::msg("Asset payload must carry acquisition evidence"));
                }
            };
        }
        let record = AssetRecord {
            format: "stashd-asset".into(),
            schema_version: 1,
            identity_policy: ASSET_IDENTITY.into(),
            object_id: asset_id(&uri, &key)?,
            item_object_id: item_id(&uri)?,
            item_uri: uri,
            asset_key: key,
            acquisition: "local-copy".into(),
            files,
            transaction,
        };
        payloads.insert(
            ASSET_RECORD.into(),
            Payload::Record(serde_json::to_vec(&record)?),
        );
        let version = self.write_snapshot(
            &record.object_id,
            payloads,
            record.transaction.is_some(),
            |previous| {
                if let Some(previous) = previous {
                    let archived = self.vault.read_asset(&record.object_id, previous)?;
                    if archived.item_uri != record.item_uri
                        || archived.asset_key != record.asset_key
                    {
                        return Err(Error::msg("Existing Asset belongs to a different identity"));
                    }
                }
                Ok(())
            },
        )?;
        let receipt = self.vault.read_asset(&record.object_id, version)?;
        if receipt.files != record.files {
            return Err(Error::msg("Archived Asset differs from acquired bytes"));
        }
        Ok((version, receipt))
    }

    pub(super) fn publish_item(
        &self,
        uri: String,
        metadata: Value,
        pins: Vec<Pin>,
        transaction: Option<TransactionBinding>,
    ) -> Result<(Version, ItemRecord)> {
        let record = ItemRecord {
            format: "stashd-item".into(),
            version: 1,
            identity_policy: ITEM_IDENTITY.into(),
            object_id: item_id(&uri)?,
            uri,
            metadata,
            pins,
            transaction,
        };
        validate_item(&record, &record.object_id)?;
        for pin in &record.pins {
            let asset = self.vault.read_asset(&pin.object_id, pin.version)?;
            if asset.item_object_id != record.object_id || asset.item_uri != record.uri {
                return Err(Error::msg("Pinned Asset belongs to a different Item"));
            }
        }
        let payloads = BTreeMap::from([(
            ITEM_RECORD.into(),
            Payload::Record(serde_json::to_vec(&record)?),
        )]);
        let version = self.write_snapshot(
            &record.object_id,
            payloads,
            record.transaction.is_some(),
            |previous| {
                if let Some(previous) = previous {
                    let (_, archived) = self.vault.read_item(&record.object_id, Some(previous))?;
                    if archived.uri != record.uri {
                        return Err(Error::msg(
                            "Existing Item belongs to a different canonical URI",
                        ));
                    }
                }
                Ok(())
            },
        )?;
        self.vault.read_item(&record.object_id, Some(version))
    }
}

fn asset_path(value: &str) -> bool {
    safe_path(value) && value != ".stashd" && !value.starts_with(".stashd/")
}

pub(super) fn verified_item(object_id: &str, snapshot: Snapshot) -> Result<(Version, ItemRecord)> {
    let mut value = crate::json::decode(&snapshot.read_json(ITEM_RECORD)?)?;
    // Preserve opaque objects that spell serde's private number marker.
    let metadata = value.get_mut("metadata").map(Value::take);
    let mut record: ItemRecord = serde_json::from_value(value)?;
    record.metadata = metadata.ok_or_else(|| Error::msg("Missing Item metadata"))?;
    validate_item(&record, object_id)?;
    Ok((snapshot.version, record))
}

pub(super) fn verified_asset(
    id: &str,
    snapshot: Snapshot,
    logical: Option<&str>,
) -> Result<(AssetRecord, Option<(File, Evidence)>)> {
    let record: AssetRecord =
        serde_json::from_value(crate::json::decode(&snapshot.read_json(ASSET_RECORD)?)?)?;
    if record.format != "stashd-asset"
        || record.schema_version != 1
        || record.identity_policy != ASSET_IDENTITY
        || record.object_id != id
        || record.object_id != asset_id(&record.item_uri, &record.asset_key)?
        || record.item_object_id != item_id(&record.item_uri)?
        || record.files.is_empty()
        || snapshot.state.len() != record.files.len() + 1
    {
        return Err(Error::msg("Unsupported or inconsistent archived Asset"));
    }
    let mut requested = None;
    for (path, expected) in &record.files {
        if !asset_path(path) || snapshot.state.get(path) != Some(&expected.digest) {
            return Err(Error::msg("Asset file evidence differs from OCFL state"));
        }
        let (file, actual) = snapshot.read_file(path)?;
        if actual != *expected {
            return Err(Error::msg(
                "Archived payload differs from accepted file evidence",
            ));
        }
        if logical == Some(path.as_str()) {
            requested = Some((file, actual));
        }
    }
    Ok((record, requested))
}

fn validate_item(record: &ItemRecord, id: &str) -> Result<()> {
    if record.format != "stashd-item"
        || record.version != 1
        || record.identity_policy != ITEM_IDENTITY
        || record.object_id != id
        || item_id(&record.uri)? != id
        || !(record.metadata.is_object() || record.metadata.is_array())
    {
        return Err(Error::msg("Unsupported or inconsistent archived Item"));
    }
    let mut seen = BTreeSet::new();
    for pin in &record.pins {
        if !is_urn(&pin.object_id, "asset") || !seen.insert(&pin.object_id) {
            return Err(Error::msg(
                "Item pins must identify distinct exact Asset versions",
            ));
        }
    }
    Ok(())
}
