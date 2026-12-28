//! Positive selection only: never forward raw plugin, path, URL or diagnostic fields.
use super::*;
use crate::records_and_archives::Evidence;
use std::collections::BTreeMap;

fn label(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 512
        && !s.chars().any(char::is_control)
        && !s.contains('\\')
        && !(s.contains('=') && s.contains(['?', '&']))
        && !s.contains("//")
        && s.match_indices('/').all(|(i, _)| {
            s[..i]
                .chars()
                .next_back()
                .is_some_and(char::is_alphanumeric)
        })
}
fn token(s: &str) -> bool {
    s.len() <= 256
        && !s.is_empty()
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b".:_-+@".contains(&c))
}
fn atom(value: &Value) -> Option<&str> {
    value.as_str().filter(|s| token(s))
}

pub(super) fn observation(doc: Option<&Document>) -> Option<Value> {
    let source: Value = serde_json::from_str(doc?.0.get()).ok()?;
    let facets = source["metadata"]
        .as_array()
        .into_iter()
        .flatten()
        .take(8)
        .filter_map(|facet| {
            let schema = atom(&facet["schema"])?;
            let data = facet["json"]
                .as_str()
                .filter(|s| s.len() <= 16384)
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .unwrap_or_default();
            Some(json!({
                "schema": schema, "title": data["title"].as_str().filter(|s| label(s)),
                "published": atom(&data["published"]), "channel": atom(&data["channel"])
            }))
        })
        .collect::<Vec<_>>();
    Some(json!({"id":atom(&source["id"]),"facets":facets}))
}

pub(super) async fn record(item: ArchiveItem) -> Result<Value> {
    if item_id(&item.uri)? != item.object_id.0 {
        return Err(Error::msg("Inconsistent projected identity"));
    }
    let metadata: Value = serde_json::from_str(item.metadata.0.get())?;
    let capture = &metadata["stashd.custody.capture"];
    let pins = ArchivePin::query()
        .filter(
            ArchivePin::vault_id.eq(&item.vault_id)
                & ArchivePin::item_id.eq(&item.object_id)
                & ArchivePin::item_version.eq(item.version),
        )
        .order_by(ArchivePin::asset_id.asc())
        .limit(101)
        .get()
        .await?;
    let mut assets = Vec::new();
    let truncated = pins.len() > 100;
    for pin in pins.into_iter().take(100) {
        let files: BTreeMap<String, Evidence> = serde_json::from_str(
            pin.files
                .as_ref()
                .ok_or_else(|| Error::msg("Missing file evidence"))?
                .0
                .get(),
        )?;
        let more = files.len() > 100;
        let mut components = Vec::new();
        for (file, proof) in files.into_iter().take(100) {
            let key = capture["components"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|c| {
                    c["asset_id"] == pin.asset_id.0
                        && c["file"] == file
                        && c["sha512"] == proof.digest
                });
            let c = key.unwrap_or(&Value::Null);
            components.push(json!({"file":token(&file).then_some(file),"name":atom(&c["key"]["component"]),"asset":atom(&c["key"]["asset"]),"bytes":proof.size.to_string(),"algorithm":proof.algorithm,"digest":proof.digest,"receipt":atom(&c["receipt"]),"attempt":atom(&c["attempt"]),"media_type":c["media_type"].as_str().filter(|s|s.split_once('/').is_some_and(|(a,b)|token(a)&&token(b)))}));
        }
        assets.push(json!({"id":pin.asset_id,"version":pin.asset_version,"components":components,"truncated":more}));
    }
    let basis = capture["capture_basis"]
        .as_str()
        .filter(|s| s.len() <= 256 && s.split('/').all(token));
    Ok(
        json!({"id":item.object_id,"version":item.version,"assets":assets,"truncated":truncated,
        "transaction":item.transaction_id.filter(|s|Uuid::parse_str(s).is_ok()),"scope":atom(&capture["scope"]),"basis":basis,
        "contract":atom(&capture["contract"]),"outcome":atom(&capture["terminal"]["outcome"]),"enumeration":atom(&capture["enumeration"]),
        "title":metadata["title"].as_str().filter(|s|label(s))}),
    )
}
