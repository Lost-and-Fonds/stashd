use std::collections::BTreeMap;
use std::path::PathBuf;

use laravel::db::{self, AnyTransaction, query};
use laravel::{Error, Result};
use serde::Serialize;
use serde_json::json;

use crate::records_and_archives::{Vault, Version, item_id};

pub async fn create_stash(name: &str) -> Result<String> {
    if name.trim().is_empty() {
        return Err(Error::msg("Stash name must not be empty"));
    }
    db::transaction(async |tx| {
        query!(
            tx,
            "INSERT INTO stashes (name) VALUES ({name}) RETURNING id::text"
        )
        .scalar()
        .await?
        .ok_or_else(|| Error::msg("No Stash returned"))
    })
    .await
}

pub async fn attach(stash: &str, input: &str) -> Result<()> {
    query!(
        "INSERT INTO stash_inputs (stash_id, input_id)
         VALUES ({stash}::text::uuid, {input}::text::uuid) ON CONFLICT DO NOTHING"
    )
    .insert()
    .await?;
    Ok(())
}

/// Stable source links survive the end of a Discovery Run or a missing path.
pub async fn observe(tx: &mut AnyTransaction<'_>, input: &str, batch: &str) -> Result<()> {
    query!(
        tx,
        "INSERT INTO catalogue_sources (input_id, source_id)
         SELECT {input}::text::uuid, item->>'id'
         FROM json_array_elements({batch}::text::json) item
         ON CONFLICT DO NOTHING"
    )
    .insert()
    .await?;
    Ok(())
}

pub async fn restore_filesystem(
    tx: &mut AnyTransaction<'_>,
    input: &str,
    claims: &BTreeMap<String, String>,
) -> Result<()> {
    let mut rows = Vec::with_capacity(100);
    let mut remaining = claims.iter().peekable();
    while let Some((path, uri)) = remaining.next() {
        rows.push(json!({"path":path,"uri":uri}));
        if rows.len() == 100 || remaining.peek().is_none() {
            let batch = serde_json::to_string(&rows)?;
            query!(
                tx,
                "INSERT INTO catalogue_sources (input_id,source_id,item_uri)
                 SELECT {input}::text::uuid, encode(sha256(convert_to(c.path,'UTF8')),'hex'), c.uri
                 FROM json_to_recordset({batch}::text::json) AS c(path text, uri text)"
            )
            .insert()
            .await?;
            rows.clear();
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

pub async fn members(stash: &str, after: &str, root: Option<PathBuf>) -> Result<Members> {
    if query!("SELECT EXISTS (SELECT 1 FROM stashes WHERE id={stash}::text::uuid)")
        .scalar::<bool>()
        .await?
        != Some(true)
    {
        return Err(Error::msg("Stash not found"));
    }
    let rows = query!(
        "SELECT s.item_uri FROM catalogue_sources s JOIN stash_inputs a USING (input_id)
         WHERE a.stash_id={stash}::text::uuid AND s.item_uri > {after} ORDER BY s.item_uri LIMIT 101"
    ).select_as::<String>().await?;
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
