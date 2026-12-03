use std::collections::BTreeMap;
use std::fs::File;

use laravel::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{
    Accepted, Binding, Component, FailureKind, Outcome, ScopeId, failure, legacy::Legacy, text,
};
use crate::records_and_archives::ocfl::{Payload, Publication};
use crate::records_and_archives::{Evidence, Pin, Vault, asset_id, item_id};

pub(crate) const LINK: &str = "stashd.custody.capture";
pub(crate) const FILESYSTEM: &str = "stashd.filesystem.source";

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub(crate) enum Capture {
    Filesystem {
        input_id: uuid::Uuid,
        root: String,
        path: String,
    },
    LegacyV019 {
        partial: bool,
    },
}

impl Capture {
    pub(super) fn validate(&self) -> Result<()> {
        match self {
            Self::Filesystem {
                input_id,
                root,
                path,
            } => {
                text(root, 4096)?;
                text(path, 4096)?;
                if input_id.is_nil()
                    || !std::path::Path::new(root).is_absolute()
                    || !path.split('/').all(|part| !matches!(part, "." | ".." | ""))
                    || path.contains('\0')
                {
                    return Err(failure(
                        FailureKind::Invalid,
                        "Invalid Filesystem capture locator",
                    ));
                }
            }
            Self::LegacyV019 { .. } => {}
        }
        Ok(())
    }

    pub(super) fn check(&self, binding: Option<&Binding>, component: &Component) -> Result<()> {
        self.validate()?;
        let (producer, asset, name) = match self {
            Self::Filesystem { input_id, .. } => {
                (format!("filesystem/{input_id}"), "original", "data.bin")
            }
            Self::LegacyV019 { .. } => ("external/v0.19".to_owned(), "legacy-result", "bundle"),
        };
        if binding.is_none_or(|binding| binding.producer != producer)
            || component.asset != asset
            || component.component != name
        {
            return Err(failure(
                FailureKind::Conflict,
                "Capture does not match the authorised component",
            ));
        }
        if let Self::Filesystem { path, .. } = self
            && binding.is_none_or(|binding| {
                binding.source != format!("{:x}", Sha256::digest(path.as_bytes()))
            })
        {
            return Err(failure(
                FailureKind::Conflict,
                "Capture locator differs from the authorised source",
            ));
        }
        Ok(())
    }

    pub(super) fn outcome(&self, evidence: &Evidence) -> Outcome {
        match self {
            Self::LegacyV019 { partial: true } => Outcome::Partial(evidence.digest.clone()),
            _ => Outcome::Complete,
        }
    }

    pub(super) fn verify_payload(
        &self,
        file: &mut File,
        scope: ScopeId,
        binding: &Binding,
    ) -> Result<()> {
        if let Self::LegacyV019 { partial } = self {
            Legacy::read(file, scope, binding, *partial)?;
        }
        Ok(())
    }

    fn provenance(&self) -> Value {
        match self {
            Self::Filesystem {
                input_id,
                root,
                path,
            } => json!({
                "version":1,"input_id":input_id,"path":path,"root":root,"outcome":"complete",
            }),
            Self::LegacyV019 { .. } => unreachable!(),
        }
    }

    pub(super) fn publish(
        &self,
        publication: &Publication<'_>,
        scope: ScopeId,
        binding: &Binding,
        accepted: &Accepted,
        mut file: File,
    ) -> Result<Published> {
        let vault = publication.vault;
        let uri = &binding.item;
        let id = item_id(uri)?;
        let original = asset_id(uri, "original")?;
        let evidence = &accepted.receipt.evidence;
        let transaction = scope.to_string();
        let marker = link(accepted);
        if let Self::LegacyV019 { partial } = self {
            let manifest = Legacy::read(&mut file, scope, binding, *partial)?;
            let completion = vault.publish_captured(
                publication,
                &transaction,
                uri,
                manifest.files(file)?,
                manifest.metadata(marker),
            )?;
            return Ok(Published {
                status: if *partial {
                    Status::Partial
                } else {
                    Status::Preserved
                },
                transaction_id: scope,
                item: completion.item,
                pin: None,
            });
        }
        let provenance = self.provenance();
        if !vault.has_transaction(&transaction)?
            && let Some(head) = vault.verified_head(&id)?
        {
            let (_, item) = vault.read_item(&id, Some(head))?;
            if item.metadata.get(FILESYSTEM) == Some(&provenance)
                && let Some(pin) = item.pins.iter().find(|pin| pin.object_id == original)
                && vault
                    .read_asset(&pin.object_id, pin.version)?
                    .files
                    .get("data.bin")
                    == Some(evidence)
            {
                return Ok(Published {
                    status: Status::Unchanged,
                    transaction_id: scope,
                    item: Pin {
                        object_id: id,
                        version: head,
                    },
                    pin: Some(pin.clone()),
                });
            }
        }
        let metadata = json!({ (FILESYSTEM): provenance, (LINK): marker });
        let exact = Payload::Acquired {
            file,
            evidence: evidence.clone(),
        };
        let completion = vault.publish_captured(
            publication,
            &transaction,
            uri,
            BTreeMap::from([("original".into(), exact)]),
            metadata,
        )?;
        Ok(Published {
            status: Status::Preserved,
            transaction_id: scope,
            item: completion.item,
            pin: None,
        })
    }
}

fn link(accepted: &Accepted) -> Value {
    json!({"receipt":accepted.receipt.id, "sha512":accepted.receipt.evidence.digest})
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Status {
    Preserved,
    Partial,
    Unchanged,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Published {
    pub(super) status: Status,
    pub(super) transaction_id: ScopeId,
    pub(super) item: Pin,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) pin: Option<Pin>,
}

impl Published {
    pub(super) fn verify(
        &self,
        vault: &Vault,
        scope: ScopeId,
        binding: &Binding,
        capture: &Capture,
        accepted: &Accepted,
    ) -> Result<()> {
        let invalid = || {
            failure(
                FailureKind::Integrity,
                "Archived replacement contradicts accepted custody",
            )
        };
        if self.transaction_id != scope || self.item.object_id != item_id(&binding.item)? {
            return Err(invalid());
        }
        let (_, item) = vault.read_item(&self.item.object_id, Some(self.item.version))?;
        for pin in &item.pins {
            super::super::transactions::verify_pin(vault, &binding.item, pin)?;
        }
        if self.has_candidate()
            && (self.pin.is_some()
                || item.metadata.get(LINK) != Some(&link(accepted))
                || item
                    .transaction
                    .as_ref()
                    .is_none_or(|record| record.id != scope.to_string()))
        {
            return Err(invalid());
        }
        if let Capture::LegacyV019 { partial } = capture {
            if self.status
                != (if *partial {
                    Status::Partial
                } else {
                    Status::Preserved
                })
            {
                return Err(invalid());
            }
            return Legacy::archived(
                vault,
                &item,
                scope,
                binding,
                *partial,
                &accepted.receipt.evidence,
            );
        }
        if item.metadata.get(FILESYSTEM) != Some(&capture.provenance()) {
            return Err(invalid());
        }
        let original = asset_id(&binding.item, "original")?;
        let pin = item
            .pins
            .iter()
            .find(|pin| pin.object_id == original)
            .ok_or_else(invalid)?;
        match self.status {
            Status::Partial => return Err(invalid()),
            Status::Unchanged if self.pin.as_ref() != Some(pin) => return Err(invalid()),
            Status::Preserved | Status::Unchanged => {}
        }
        let asset = vault.read_asset(&pin.object_id, pin.version)?;
        if asset.item_uri != binding.item
            || asset.files.get("data.bin") != Some(&accepted.receipt.evidence)
        {
            return Err(invalid());
        }
        Ok(())
    }

    pub(super) fn has_candidate(&self) -> bool {
        self.status != Status::Unchanged
    }
}
