use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::{self, BufRead, BufReader, BufWriter, Seek, Write};
use std::path::{Path, PathBuf};

use laravel::db::{self, AnyTransaction};
use laravel::model::model;
use laravel::{Error, Result, task};
use laravel_postgres::{self as pg, Insert, Update};
use rustix::fs::OFlags;
use serde::{Deserialize, Serialize};
use serde_json::{Value, value::RawValue};

use crate::identifiers::uuid_ids;
use crate::operations::models::Document;

use super::{
    AssetObjectId, ItemObjectId, Pin, Vault, VaultId, Version, confined_open, directory_names,
    is_urn, object_path, read_small,
};

uuid_ids!(pub(crate), pub(super), ArchiveItemId, ArchivePinId, ArchiveIncidentId);

#[model(table = "archive_snapshots")]
pub(crate) struct ArchiveSnapshot {
    #[key]
    pub vault_id: VaultId,
    pub indexed_at: laravel::time::Timestamp,
    pub versions: i64,
    pub incidents: i64,
}

#[model(table = "archive_items")]
pub(crate) struct ArchiveItem {
    #[key]
    model_id: ArchiveItemId,
    pub vault_id: VaultId,
    pub object_id: ItemObjectId,
    pub version: Version,
    pub uri: String,
    pub metadata: Document,
    pub head: bool,
    pub ordinal: i64,
    pub transaction_id: Option<String>,
}

#[model(table = "archive_pins")]
pub(crate) struct ArchivePin {
    #[key]
    model_id: ArchivePinId,
    // The owner is referenced by the Vault, Item and version together.
    pub vault_id: VaultId,
    pub item_id: ItemObjectId,
    pub item_version: Version,
    pub asset_id: AssetObjectId,
    pub asset_version: Version,
    pub files: Option<Document>,
}

#[model(table = "archive_incidents")]
struct ArchiveIncident {
    #[key]
    model_id: ArchiveIncidentId,
    vault_id: VaultId,
    path: String,
    object_id: Option<ItemObjectId>,
    item_version: Option<Version>,
    dependency_id: Option<AssetObjectId>,
    dependency_version: Option<Version>,
    reason: String,
}

#[derive(Serialize)]
pub struct Report {
    vault_id: VaultId,
    items: u64,
    incidents: u64,
}

#[derive(Serialize, Deserialize)]
struct Item {
    object_id: String,
    version: Version,
    uri: String,
    metadata: Box<RawValue>,
    pins: Vec<Pin>,
    head: bool,
    transaction_id: Option<String>,
    files: BTreeMap<String, String>,
}

#[derive(Default, Serialize, Deserialize)]
struct Incident {
    path: String,
    object_id: Option<String>,
    item_version: Option<Version>,
    dependency_id: Option<String>,
    dependency_version: Option<Version>,
    reason: String,
}

#[derive(Serialize, Deserialize)]
enum Entry {
    Item(Item),
    Incident(Incident),
}

/// Replace one Vault's disposable SQL projection from verified filesystem evidence.
pub async fn rebuild_projection(root: PathBuf) -> Result<Report> {
    let (lock, report, spool) = task::spawn_blocking(move || {
        let vault = Vault::open(&root)?;
        let lock = vault.lock_publication()?;
        let (report, spool) = scan(&vault)?;
        Ok::<_, Error>((lock, report, spool))
    })
    .await??;
    let vault_id = &report.vault_id;
    let (send, mut receive) = tokio::sync::mpsc::channel(2);
    // The spool contains only verified rows. The channel bounds buffered entries.
    let reader = task::spawn_blocking(move || -> Result<()> {
        for line in BufReader::new(spool).lines() {
            let line = line?;
            if send
                .blocking_send(serde_json::from_str::<Entry>(&line)?)
                .is_err()
            {
                break;
            }
        }
        Ok(())
    });
    let published = db::transaction(async |tx| {
        ArchiveIncident::query()
            .filter(ArchiveIncident::vault_id.eq(vault_id))
            .delete()
            .await?;
        ArchiveItem::query()
            .filter(ArchiveItem::vault_id.eq(vault_id))
            .delete()
            .await?;
        while let Some(entry) = receive.recv().await {
            write_projection(tx, vault_id, entry).await?;
        }
        // A local spool error or reader panic must abort the same transaction.
        reader.await??;
        ArchiveSnapshot::query()
            .filter(ArchiveSnapshot::vault_id.eq(vault_id))
            .delete()
            .await?;
        Insert::new()
            .value(ArchiveSnapshot::vault_id, vault_id)
            .value(ArchiveSnapshot::versions, i64::try_from(report.items)?)
            .value(ArchiveSnapshot::incidents, i64::try_from(report.incidents)?)
            .statement()?
            .on(tx)?
            .insert()
            .await?;
        Ok(())
    })
    .await;
    drop(lock);
    published?;
    Ok(report)
}

/// Incrementally project one verified Item while retaining the Vault's other rows.
pub(crate) async fn refresh_item(
    root: PathBuf,
    expected: String,
    id: String,
    minimum: Version,
) -> Result<()> {
    let (lock, vault_id, object_id, items) = task::spawn_blocking(move || {
        let vault = Vault::open(&root)?;
        if vault.identity().urn() != expected.as_str() {
            return Err(Error::msg(
                "Vault identity does not match the expected publication",
            ));
        }
        let lock = vault.lock_publication()?;
        let mut witness = Incident {
            object_id: Some(id.clone()),
            ..Default::default()
        };
        let items = item_history(&vault, &id, &mut witness)?;
        let head = items
            .iter()
            .find(|item| item.head)
            .ok_or_else(|| Error::msg("Verified Item has no head version"))?;
        if head.version < minimum {
            return Err(Error::msg(
                "Verified Item head does not satisfy the required minimum version",
            ));
        }
        Ok::<_, Error>((
            lock,
            VaultId(vault.identity().urn().into()),
            ItemObjectId(id),
            items,
        ))
    })
    .await??;
    let vault_id = &vault_id;
    let object_id = &object_id;
    let published = db::transaction(async |tx| {
        ArchiveItem::query()
            .filter(ArchiveItem::vault_id.eq(vault_id))
            .filter(ArchiveItem::object_id.eq(object_id))
            .delete()
            .await?;
        for item in items {
            write_projection(tx, vault_id, Entry::Item(item)).await?;
        }
        let count = ArchiveItem::query()
            .filter(ArchiveItem::vault_id.eq(vault_id))
            .select_column(db::col("*").count());
        let versions = pg::compile(&count)?
            .on(tx)?
            .scalar::<i64>()
            .await?
            .unwrap_or(0);
        // An absent snapshot remains absent; other snapshot state is unchanged.
        Update::new()
            .set(ArchiveSnapshot::versions, versions)
            .filter(ArchiveSnapshot::vault_id.eq(vault_id))
            .statement()?
            .on(tx)?
            .update()
            .await?;
        Ok(())
    })
    .await;
    drop(lock);
    published
}

async fn write_projection(
    tx: &mut AnyTransaction<'_>,
    vault_id: &VaultId,
    entry: Entry,
) -> Result<()> {
    match entry {
        Entry::Item(item) => {
            let object_id = ItemObjectId(item.object_id);
            Insert::new()
                .value(ArchiveItem::vault_id, vault_id)
                .value(ArchiveItem::object_id, &object_id)
                .value(ArchiveItem::version, item.version)
                .value(ArchiveItem::uri, item.uri)
                .value(ArchiveItem::head, item.head)
                .value(ArchiveItem::transaction_id, item.transaction_id)
                .expression(
                    ArchiveItem::metadata,
                    pg::json_text(Some(item.metadata.get())),
                )
                .statement()?
                .on(tx)?
                .insert()
                .await?;
            // Keep large histories below PostgreSQL's parameter limit.
            for pins in item.pins.chunks(1000) {
                let rows = pins.iter().map(|pin| {
                    Insert::new()
                        .value(ArchivePin::vault_id, vault_id)
                        .value(ArchivePin::item_id, &object_id)
                        .value(ArchivePin::item_version, item.version)
                        .value(ArchivePin::asset_id, AssetObjectId(pin.object_id.clone()))
                        .value(ArchivePin::asset_version, pin.version)
                        .expression(
                            ArchivePin::files,
                            pg::json_text(item.files.get(&pin.object_id).map(String::as_str)),
                        )
                });
                if let Some(batch) = Insert::batch(rows)? {
                    batch.statement()?.on(tx)?.insert().await?;
                }
            }
        }
        Entry::Incident(incident) => {
            Insert::new()
                .value(ArchiveIncident::vault_id, vault_id)
                .value(ArchiveIncident::path, incident.path)
                .value(
                    ArchiveIncident::object_id,
                    incident.object_id.map(ItemObjectId),
                )
                .value(ArchiveIncident::item_version, incident.item_version)
                .value(
                    ArchiveIncident::dependency_id,
                    incident.dependency_id.map(AssetObjectId),
                )
                .value(
                    ArchiveIncident::dependency_version,
                    incident.dependency_version,
                )
                .value(ArchiveIncident::reason, incident.reason)
                .statement()?
                .on(tx)?
                .insert()
                .await?;
        }
    }
    Ok(())
}

impl Vault {
    pub(crate) fn restore_filesystem_claims(
        &self,
        input: &str,
        valid_path: fn(&str) -> bool,
    ) -> Result<BTreeMap<String, String>> {
        let _publication = self.publication()?;
        let expected = self.verify_filesystem_journals(input, valid_path)?;
        let relevant = expected
            .values()
            .map(|uri| super::item_id(uri))
            .collect::<Result<HashSet<_>>>()?;
        let (_, spool) = scan(self)?;
        let mut claims = BTreeMap::new();
        for line in BufReader::new(spool).lines() {
            match serde_json::from_str::<Entry>(&line?)? {
                Entry::Item(item) => {
                    let metadata = crate::json::decode(item.metadata.get().as_bytes())?;
                    if let Some(path) = filesystem_path(&metadata, input, valid_path)? {
                        insert_source_claim(&mut claims, path, &item.uri)?;
                    }
                }
                Entry::Incident(incident)
                    if incident
                        .object_id
                        .as_ref()
                        .is_some_and(|id| relevant.contains(id)) =>
                {
                    return Err(Error::msg(
                        "Relevant Filesystem history could not be verified",
                    ));
                }
                Entry::Incident(_) => {}
            }
        }
        if expected
            .iter()
            .any(|(path, uri)| claims.get(path) != Some(uri))
        {
            return Err(Error::msg(
                "Recovered Filesystem journals lack matching canonical provenance",
            ));
        }
        if claims.is_empty() {
            return Err(Error::msg(
                "Vault has no verified source claims for this Input",
            ));
        }
        Ok(claims)
    }
}

pub(super) fn filesystem_path<'a>(
    metadata: &'a Value,
    input: &str,
    valid_path: fn(&str) -> bool,
) -> Result<Option<&'a str>> {
    let source = &metadata["stashd.filesystem.source"];
    if source["input_id"].as_str() != Some(input) {
        return Ok(None);
    }
    let path = source["path"].as_str().filter(|path| valid_path(path));
    match path {
        Some(path)
            if source["version"].as_u64() == Some(1)
                && source["root"]
                    .as_str()
                    .is_some_and(|root| Path::new(root).is_absolute())
                && source["outcome"].as_str() == Some("complete") =>
        {
            Ok(Some(path))
        }
        _ => Err(Error::msg(
            "Relevant archived Filesystem provenance is malformed",
        )),
    }
}

pub(super) fn insert_source_claim(
    claims: &mut BTreeMap<String, String>,
    path: &str,
    uri: &str,
) -> Result<()> {
    if claims.get(path).is_some_and(|saved| saved != uri) {
        return Err(Error::msg(
            "Conflicting canonical claims for a Filesystem source path",
        ));
    }
    claims.insert(path.into(), uri.into());
    Ok(())
}

fn scan(vault: &Vault) -> Result<(Report, File)> {
    let mut report = Report {
        vault_id: VaultId(vault.identity().urn().into()),
        items: 0,
        incidents: 0,
    };
    let mut spool = BufWriter::new(tempfile::tempfile()?);
    let mut directories = walkdir::WalkDir::new(super::descriptor_path(&vault.root))
        .min_depth(1)
        .into_iter();
    while let Some(entry) = directories.next() {
        let entry = entry?;
        if entry.depth() == 1 && entry.file_name() == "extensions" {
            directories.skip_current_dir();
            continue;
        }
        if !entry.file_type().is_dir() {
            if entry.file_type().is_symlink() {
                return Err(Error::msg("Unexpected symlink during Vault scan"));
            }
            continue;
        }
        let path = entry
            .path()
            .strip_prefix(super::descriptor_path(&vault.root))?
            .to_str()
            .ok_or_else(|| Error::msg("Non-UTF-8 Vault directory name"))?;
        let directory = confined_open(&vault.root, path, OFlags::DIRECTORY)?;
        let names = directory_names(&directory)?;
        if !names
            .iter()
            .any(|name| matches!(name.as_str(), "0=ocfl_object_1.1" | "inventory.json"))
        {
            continue;
        }
        directories.skip_current_dir();
        let object_id = identify(&directory, path, &names)?;
        if object_id.as_ref().is_some_and(|id| !is_urn(id, "item")) {
            continue;
        }
        let mut witness = Incident {
            path: path.into(),
            object_id,
            ..Default::default()
        };
        let items = match witness.object_id.clone() {
            Some(id) => item_history(vault, &id, &mut witness),
            None => Err(Error::msg("Cannot identify Object at its layout path")),
        };
        match items {
            Ok(items) => {
                for item in items {
                    serde_json::to_writer(&mut spool, &Entry::Item(item))?;
                    spool.write_all(b"\n")?;
                    report.items += 1;
                }
            }
            Err(error) => {
                if unavailable(&error) {
                    return Err(error);
                }
                witness.reason = error.to_string();
                serde_json::to_writer(&mut spool, &Entry::Incident(witness))?;
                spool.write_all(b"\n")?;
                report.incidents += 1;
            }
        }
    }
    spool.flush()?;
    let mut spool = spool.into_inner().map_err(|error| error.into_error())?;
    spool.rewind()?;
    Ok((report, spool))
}

fn identify(directory: &File, physical_path: &str, names: &[String]) -> Result<Option<String>> {
    #[derive(Deserialize)]
    struct IdentityHint {
        id: String,
    }
    let root = names
        .iter()
        .any(|name| name == "inventory.json")
        .then_some("inventory.json".to_owned());
    let history = names
        .iter()
        .filter(|name| name.parse::<Version>().is_ok())
        .map(|version| format!("{version}/inventory.json"));
    for path in root.into_iter().chain(history) {
        let exists = if path == "inventory.json" {
            true
        } else {
            match rustix::fs::statat(
                directory,
                path.as_str(),
                rustix::fs::AtFlags::SYMLINK_NOFOLLOW,
            ) {
                Ok(_) => true,
                Err(rustix::io::Errno::NOENT) => false,
                Err(error) => return Err(error.into()),
            }
        };
        if !exists {
            continue;
        }
        let bytes = match read_small(directory, &path, 64 * 1024 * 1024) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::InvalidData => continue,
            Err(error) => return Err(error.into()),
        };
        if let Ok(hint) = serde_json::from_slice::<IdentityHint>(&bytes)
            && object_path(&hint.id).is_ok_and(|path| path == physical_path)
        {
            return Ok(Some(hint.id));
        }
    }
    Ok(None)
}

fn item_history(vault: &Vault, id: &str, witness: &mut Incident) -> Result<Vec<Item>> {
    let inspection = vault.inspect_object(id)?;
    if !inspection.issues.is_empty() {
        return Err(Error::msg("Cannot project unreconciled Item publication"));
    }
    let mut rows = Vec::new();
    for version in inspection.versions {
        let version: Version = version.parse()?;
        witness.item_version = Some(version);
        witness.dependency_id = None;
        witness.dependency_version = None;
        let (_, record) = vault.read_item(id, Some(version))?;
        let mut files = BTreeMap::new();
        for pin in &record.pins {
            witness.dependency_id = Some(pin.object_id.clone());
            witness.dependency_version = Some(pin.version);
            if !vault.inspect_object(&pin.object_id)?.issues.is_empty() {
                return Err(Error::msg(
                    "Pinned Asset has unreconciled publication evidence",
                ));
            }
            let asset = vault.read_asset(&pin.object_id, pin.version)?;
            if asset.item_uri != record.uri || asset.item_object_id != id {
                return Err(Error::msg("Pinned Asset belongs to a different Item"));
            }
            files.insert(pin.object_id.clone(), serde_json::to_string(&asset.files)?);
        }
        rows.push(Item {
            files,
            transaction_id: record.transaction.map(|binding| binding.id),
            head: false,
            object_id: id.into(),
            version,
            uri: record.uri,
            metadata: serde_json::value::to_raw_value(&record.metadata)?,
            pins: record.pins,
        });
    }
    if let Some(head) = rows.iter_mut().max_by_key(|row| row.version) {
        head.head = true;
    }
    Ok(rows)
}

fn unavailable(error: &Error) -> bool {
    error
        .downcast_ref::<io::Error>()
        .is_some_and(unavailable_io)
        || error.downcast_ref::<walkdir::Error>().is_some()
        || error
            .downcast_ref::<rustix::io::Errno>()
            .is_some_and(|error| {
                !matches!(
                    *error,
                    rustix::io::Errno::NOENT | rustix::io::Errno::NOTDIR | rustix::io::Errno::LOOP,
                )
            })
}

pub(super) fn unavailable_io(error: &io::Error) -> bool {
    !matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory | io::ErrorKind::InvalidData,
    )
}
