use std::collections::HashSet;

use laravel::{Error, Result};
use serde_json::{Value, json};
use stashd_protocol::input_world::{
    input_host::{self as wire, Deficiency, DiscoveryFinish, DiscoveryProgress},
    io_host::PluginMetadata,
};
use stashd_protocol::rpc::{Payload, WireValue};

use super::rpc::record;
use crate::records_and_archives::custody::progressive::{DiscoveryObservation, MAX_CHANGES};

pub const MAX_DISCOVERIES: u32 = 100;

pub struct DiscoveryBatch {
    pub items: Vec<(String, Value)>,
    pub progress: Progress,
    pub expectations: Vec<(String, DiscoveryObservation)>,
}

pub enum Progress {
    More(String),
    Exhaustive(Option<String>),
    Incomplete(Value),
}

impl DiscoveryBatch {
    pub fn from_wire(mut original: Value, payload: Payload<'_>, progressive: bool) -> Result<Self> {
        let (items, progress, supplied) = if progressive {
            let batch = payload.decode::<wire::CommitDiscoveryBatchParams>()?.batch;
            (batch.items, batch.progress, batch.expectations)
        } else {
            // v0.19 has the same Item and progress types, but no expectations field.
            let fields = record(&original, &["items", "progress"])?;
            (
                decode(&fields["items"])?,
                decode(&fields["progress"])?,
                Vec::new(),
            )
        };
        let mut seen = HashSet::new();
        for item in &items {
            if !seen.insert(&item.id) {
                return Err(Error::msg("Batch contains a duplicate Item identity"));
            }
            if item.size_bytes.is_none() && item.size_estimated {
                return Err(Error::msg("Invalid discovered Item size"));
            }
            validate_metadata(&item.metadata)?;
        }
        let progress = match progress {
            DiscoveryProgress::More(token) => Progress::More(token.value),
            DiscoveryProgress::Finished(DiscoveryFinish::Exhaustive(refresh)) => {
                Progress::Exhaustive(refresh.map(|token| token.value))
            }
            DiscoveryProgress::Finished(DiscoveryFinish::Partial(deficiencies)) => {
                validate_deficiencies(&deficiencies)?;
                Progress::Incomplete(json!({
                    "kind": "partial",
                    "deficiencies": original["progress"]["value"]["value"].take(),
                }))
            }
            DiscoveryProgress::Finished(DiscoveryFinish::Indeterminate(diagnostic)) => {
                validate_metadata(&diagnostic.evidence)?;
                Progress::Incomplete(json!({
                    "kind": "indeterminate",
                    "diagnostic": original["progress"]["value"]["value"].take(),
                }))
            }
        };
        let mut expectations = Vec::new();
        let mut count = 0;
        for entry in supplied {
            count += entry.changes.len();
            if entry.changes.is_empty() || count > MAX_CHANGES {
                return Err(crate::integration::DiscoveryRejected(
                    "Discovery change count is outside its bound".into(),
                )
                .into());
            }
            expectations.push((
                entry.item_id,
                DiscoveryObservation {
                    basis: entry.capture_basis,
                    changes: entry.changes.into_iter().map(Into::into).collect(),
                },
            ));
        }
        // The observation writer has always retained peer member ordering.
        let Value::Array(original_items) = original["items"].take() else {
            unreachable!("Item list was validated")
        };
        Ok(Self {
            items: items
                .into_iter()
                .zip(original_items)
                .map(|(item, original)| (item.id, original))
                .collect(),
            progress,
            expectations,
        })
    }
}

pub(super) fn decode<T: WireValue>(value: &Value) -> Result<T> {
    Ok(stashd_protocol::rpc::decode(&serde_json::to_vec(value)?)?)
}

pub(super) fn deficiencies(value: &Value) -> Result<()> {
    validate_deficiencies(&decode::<Vec<Deficiency>>(value)?)
}

fn validate_deficiencies(entries: &[Deficiency]) -> Result<()> {
    if entries.is_empty() {
        return Err(Error::msg("Partial output must have a deficiency"));
    }
    entries
        .iter()
        .try_for_each(|entry| validate_metadata(&entry.diagnostic.evidence))
}

pub(super) fn validate_metadata(facets: &[PluginMetadata]) -> Result<()> {
    for facet in facets {
        if facet.schema.is_empty() || !crate::json::decode(facet.json.as_bytes())?.is_object() {
            return Err(Error::msg("Invalid WIT metadata facet"));
        }
    }
    Ok(())
}
