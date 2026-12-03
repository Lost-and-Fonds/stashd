use std::collections::BTreeMap;

use laravel::Result;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::capture::{LINK, Status};
use super::progressive::{Coverage, Position, Terminal};
use super::storage::Storage;
use super::{Accepted, Binding, Component, FailureKind, Published, ScopeId, failure};
use crate::records_and_archives::ocfl::{Payload, Publication};
use crate::records_and_archives::{Evidence, Vault, asset_id, item_id, transactions};

pub(super) struct ProgressiveCapture {
    pub binding: Binding,
    pub position: Position,
    pub terminal: Option<Terminal>,
    pub watermark: u64,
    pub accepted: BTreeMap<Component, Accepted>,
}

pub(super) struct Snapshot {
    pub position: Position,
    pub watermark: u64,
    pub published: Option<Published>,
}

pub(super) fn snapshot_id(scope: ScopeId, sequence: u64) -> ScopeId {
    ScopeId(uuid::Uuid::new_v5(&scope.0, &sequence.to_be_bytes()))
}

fn asset_key(namespace: &str, key: &str) -> Result<String> {
    let identity = serde_json::to_vec(&(namespace, key))?;
    Ok(format!("acquisition.v020.{:x}", Sha256::digest(identity)))
}

pub(crate) fn progressive_asset_id(binding: &Binding, key: &str) -> Result<String> {
    asset_id(&binding.item, &asset_key(&binding.producer, key)?)
}

fn component_path(key: &str) -> String {
    format!("component-{:x}", Sha256::digest(key.as_bytes()))
}

impl ProgressiveCapture {
    fn metadata(&self, scope: ScopeId) -> Result<Value> {
        let components = self.accepted.values().map(|entry| {
            let receipt = &entry.receipt;
            let descriptor = entry.descriptor.as_ref().expect("progressive checkpoint");
            Ok(json!({
                "asset_id": asset_id(&self.binding.item, &asset_key(&self.binding.producer, &receipt.key.asset)?)?,
                "key": receipt.key,
                "file": component_path(&receipt.key.component),
                "receipt": receipt.id,
                "sequence": receipt.sequence,
                "attempt": entry.prepared.request.grant.attempt,
                "size_bytes": receipt.evidence.size.to_string(),
                "sha512": receipt.evidence.digest,
                "media_type": descriptor.media_type,
                "metadata": descriptor.metadata,
            }))
        }).collect::<Result<Vec<_>>>()?;
        Ok(json!({ (LINK): {
            "contract": "stashd:plugin@0.20.0",
            "scope": scope,
            "binding": self.binding,
            "capture_basis": self.position.capture_basis,
            "scope_revision": self.position.revision,
            "enumeration": self.position.coverage,
            "watermark": self.watermark,
            "terminal": self.terminal,
            "components": components,
        }}))
    }

    fn status(&self) -> Status {
        if self
            .terminal
            .as_ref()
            .is_some_and(|result| matches!(result.outcome, Coverage::Complete))
        {
            Status::Preserved
        } else {
            Status::Partial
        }
    }

    pub(super) fn publish(
        &self,
        publication: &Publication<'_>,
        storage: &Storage,
        scope: ScopeId,
        transaction: ScopeId,
    ) -> Result<Published> {
        let mut data = BTreeMap::<_, BTreeMap<_, _>>::new();
        for (key, entry) in &self.accepted {
            let file = storage.verified_payload(&entry.prepared)?;
            if data
                .entry(asset_key(&self.binding.producer, &key.asset)?)
                .or_default()
                .insert(
                    component_path(&key.component),
                    Payload::Acquired {
                        file,
                        evidence: entry.receipt.evidence.clone(),
                    },
                )
                .is_some()
            {
                return Err(invalid());
            }
        }
        let completion = publication.vault.publish_components(
            publication,
            &transaction.to_string(),
            &self.binding.item,
            data,
            self.metadata(scope)?,
        )?;
        Ok(Published {
            status: self.status(),
            transaction_id: transaction,
            item: completion.item,
            pin: None,
        })
    }

    pub(super) fn verify(
        &self,
        vault: &Vault,
        scope: ScopeId,
        transaction: ScopeId,
        published: &Published,
    ) -> Result<()> {
        if published.transaction_id != transaction
            || published.item.object_id != item_id(&self.binding.item)?
            || published.status != self.status()
            || published.pin.is_some()
        {
            return Err(invalid());
        }
        let (_, item) = vault.read_item(&published.item.object_id, Some(published.item.version))?;
        let mut metadata = self.metadata(scope)?;
        transactions::compatible_metadata(&mut metadata)?;
        if item.metadata.get(LINK) != metadata.get(LINK)
            || item
                .transaction
                .as_ref()
                .is_none_or(|record| record.id != transaction.to_string())
        {
            return Err(invalid());
        }
        let mut expected = BTreeMap::<_, BTreeMap<_, &Evidence>>::new();
        for (key, entry) in &self.accepted {
            let id = asset_id(
                &self.binding.item,
                &asset_key(&self.binding.producer, &key.asset)?,
            )?;
            if expected
                .entry(id)
                .or_default()
                .insert(component_path(&key.component), &entry.receipt.evidence)
                .is_some()
            {
                return Err(invalid());
            }
        }
        for pin in &item.pins {
            let asset = vault.read_asset(&pin.object_id, pin.version)?;
            if asset.item_uri != self.binding.item {
                return Err(invalid());
            }
            if let Some(files) = expected.remove(&pin.object_id)
                && (asset.transaction != item.transaction
                    || asset.files.len() != files.len()
                    || files
                        .iter()
                        .any(|(path, evidence)| asset.files.get(path) != Some(*evidence)))
            {
                return Err(invalid());
            }
        }
        if !expected.is_empty() {
            return Err(invalid());
        }
        Ok(())
    }
}

fn invalid() -> laravel::Error {
    failure(
        FailureKind::Integrity,
        "Archived replacement contradicts progressive custody",
    )
}
