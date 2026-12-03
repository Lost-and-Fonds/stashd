use std::collections::BTreeMap;
use std::path::PathBuf;

use laravel::db::AnyTransaction;
use laravel::model::{BelongsTo, HasMany, model};
use laravel::{Error, Result};
use laravel_postgres::{self as pg, Insert};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::identifiers::uuid_ids;
use crate::integration::models::{CatalogueSource, Input, InputId, SourceId};
use crate::records_and_archives::{Vault, Version, item_id};

uuid_ids!(pub(crate) StashId, StashInputId);

#[model(table = "stashes")]
pub(crate) struct Stash {
    pub id: StashId,
    pub name: String,
    #[has_many]
    pub inputs: HasMany<StashInput>,
}

#[model(table = "stash_inputs")]
pub(crate) struct StashInput {
    #[key]
    pub model_id: StashInputId,
    pub stash_id: StashId,
    pub input_id: InputId,
    #[belongs_to]
    pub stash: BelongsTo<Stash>,
    #[belongs_to]
    pub input: BelongsTo<Input>,
}

pub async fn create_stash(name: &str) -> Result<StashId> {
    if name.trim().is_empty() {
        return Err(Error::msg("Stash name must not be empty"));
    }
    Ok(Stash::create().name(name).await?.id)
}

pub async fn attach(stash: StashId, input: InputId) -> Result<()> {
    Insert::new()
        .value(StashInput::stash_id, stash)
        .value(StashInput::input_id, input)
        .ignore_conflicts()?
        .query()?
        .insert()
        .await?;
    Ok(())
}

/// Stable source links survive the end of a Discovery Run or a missing path.
pub async fn observe<'a>(
    tx: &mut AnyTransaction<'_>,
    input: InputId,
    sources: impl IntoIterator<Item = &'a SourceId>,
) -> Result<()> {
    let rows = sources.into_iter().map(|source| {
        Insert::new()
            .value(CatalogueSource::input_id, input)
            .value(CatalogueSource::source_id, source)
    });
    if let Some(batch) = Insert::batch(rows)? {
        batch.ignore_conflicts()?.on(tx)?.insert().await?;
    }
    Ok(())
}

pub async fn restore_filesystem(
    tx: &mut AnyTransaction<'_>,
    input: InputId,
    claims: &BTreeMap<String, String>,
) -> Result<()> {
    let mut rows = Vec::with_capacity(100);
    let mut remaining = claims.iter().peekable();
    while let Some((path, uri)) = remaining.next() {
        rows.push(
            Insert::new()
                .value(CatalogueSource::input_id, input)
                .value(
                    CatalogueSource::source_id,
                    SourceId(format!("{:x}", Sha256::digest(path.as_bytes()))),
                )
                .value(CatalogueSource::item_uri, uri),
        );
        if (rows.len() == 100 || remaining.peek().is_none())
            && let Some(batch) = Insert::batch(rows.drain(..))?
        {
            batch.statement()?.on(tx)?.insert().await?;
        }
    }
    Ok(())
}

#[derive(Serialize)]
pub struct Members {
    items: Vec<Member>,
    next: Option<String>,
}

#[derive(Serialize)]
struct Member {
    uri: String,
    object_id: String,
    availability: Availability,
}

#[derive(Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum Availability {
    Unpublished,
    Available { version: Version },
    Unverified,
}

pub async fn members(stash: StashId, after: &str, root: Option<PathBuf>) -> Result<Members> {
    if !Stash::query().filter(Stash::id.eq(stash)).exists().await? {
        return Err(Error::msg("Stash not found"));
    }
    let query = CatalogueSource::query()
        .join(
            "stash_inputs",
            StashInput::input_id.eq(CatalogueSource::input_id),
        )
        .filter(StashInput::stash_id.eq(stash))
        .filter(CatalogueSource::item_uri.gt(after))
        .order_by(CatalogueSource::item_uri.asc())
        .limit(101)
        .select_column(CatalogueSource::item_uri);
    let rows = pg::compile(&query)?.query()?.select_as::<String>().await?;
    let next = (rows.len() > 100).then(|| rows[99].clone());
    let items = laravel::task::spawn_blocking(move || {
        let vault = root.map(|root| Vault::open(&root)).transpose()?;
        rows.into_iter()
            .take(100)
            .map(|uri| {
                let object_id = item_id(&uri)?;
                let availability = match vault
                    .as_ref()
                    .map(|vault| vault.verified_item_head(&object_id))
                {
                    Some(Ok(Some(version))) => Availability::Available { version },
                    Some(Ok(None)) => Availability::Unpublished,
                    _ => Availability::Unverified,
                };
                Ok(Member {
                    uri,
                    object_id,
                    availability,
                })
            })
            .collect::<Result<Vec<_>>>()
    })
    .await??;
    Ok(Members { next, items })
}
