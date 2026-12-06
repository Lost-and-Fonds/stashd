use std::collections::HashSet;

use laravel::{Error, Result};
use serde_json::{Value, json};

use super::rpc::{canonical_u64, record};
use crate::records_and_archives::custody::progressive::{DiscoveryObservation, MAX_CHANGES};

pub const MAX_DISCOVERIES: usize = 100;

pub struct DiscoveryBatch {
    pub items: Vec<Value>,
    pub progress: DiscoveryProgress,
    pub expectations: Vec<(String, DiscoveryObservation)>,
}

pub enum DiscoveryProgress {
    More(String),
    Exhaustive(Option<String>),
    Partial(Value),
    Indeterminate(Value),
}

impl DiscoveryBatch {
    pub fn from_wire(value: Value, progressive: bool) -> Result<Self> {
        let fields = if progressive {
            &["items", "progress", "expectations"][..]
        } else {
            &["items", "progress"]
        };
        let batch = record(&value, fields)?;
        let items = batch["items"]
            .as_array()
            .ok_or_else(|| Error::msg("Expected discovery Items"))?;
        let mut seen = HashSet::new();
        for item in items {
            let value = record(
                item,
                &[
                    "id",
                    "reference",
                    "source",
                    "size-bytes",
                    "size-estimated",
                    "metadata",
                ],
            )?;
            let id = text(&value["id"])?;
            if !seen.insert(id) {
                return Err(Error::msg("Batch contains a duplicate Item identity"));
            }
            text(&value["reference"])?;
            if !value["source"].is_null() {
                source(&value["source"])?;
            }
            let estimated = value["size-estimated"]
                .as_bool()
                .ok_or_else(|| Error::msg("Invalid Item size estimate"))?;
            let bytes = &value["size-bytes"];
            if !(bytes.as_str().is_some_and(canonical_u64) || bytes.is_null() && !estimated) {
                return Err(Error::msg("Invalid discovered Item size"));
            }
            metadata(&value["metadata"])?;
        }
        let progress = variant(&batch["progress"])?;
        let progress = match progress {
            ("more", value) => DiscoveryProgress::More(opaque(value)?),
            ("finished", value) => match variant(value)? {
                ("exhaustive", value) => DiscoveryProgress::Exhaustive(
                    (!value.is_null()).then(|| opaque(value)).transpose()?,
                ),
                ("partial", value) => {
                    deficiencies(value)?;
                    DiscoveryProgress::Partial(json!({"kind":"partial","deficiencies":value}))
                }
                ("indeterminate", value) => {
                    diagnostic(value)?;
                    DiscoveryProgress::Indeterminate(
                        json!({"kind":"indeterminate","diagnostic":value}),
                    )
                }
                _ => return Err(Error::msg("Invalid discovery coverage")),
            },
            _ => return Err(Error::msg("Invalid discovery progress variant")),
        };
        let mut expectations = Vec::new();
        if progressive {
            let supplied = batch["expectations"]
                .as_array()
                .ok_or_else(|| Error::msg("Expected discovery expectations"))?;
            let mut count = 0;
            for entry in supplied {
                let fields = record(entry, &["item-id", "capture-basis", "changes"])?;
                let changes = fields["changes"]
                    .as_array()
                    .ok_or_else(|| Error::msg("Expected discovery expectation changes"))?;
                count += changes.len();
                if changes.is_empty() || count > MAX_CHANGES {
                    return Err(crate::integration::DiscoveryRejected(
                        "Discovery change count is outside its bound".into(),
                    )
                    .into());
                }
                expectations.push((
                    text(&fields["item-id"])?.into(),
                    DiscoveryObservation {
                        basis: text(&fields["capture-basis"])?.into(),
                        changes: changes
                            .iter()
                            .map(super::progressive::expectation_change)
                            .collect::<Result<_>>()?,
                    },
                ));
            }
        }
        Ok(Self {
            items: items.clone(),
            progress,
            expectations,
        })
    }
}

pub(super) fn deficiencies(value: &Value) -> Result<()> {
    let entries = value
        .as_array()
        .filter(|list| !list.is_empty())
        .ok_or_else(|| Error::msg("Partial output must have a deficiency"))?;
    for entry in entries {
        let entry = record(entry, &["disposition", "diagnostic"])?;
        if !matches!(
            entry["disposition"].as_str(),
            Some("retryable" | "terminal" | "unknown")
        ) {
            return Err(Error::msg("Invalid deficiency disposition"));
        }
        diagnostic(&entry["diagnostic"])?;
    }
    Ok(())
}

fn variant(value: &Value) -> Result<(&str, &Value)> {
    let shape = record(value, &["tag", "value"])?;
    Ok((text(&shape["tag"])?, &shape["value"]))
}

fn text(value: &Value) -> Result<&str> {
    value
        .as_str()
        .ok_or_else(|| Error::msg("Expected a WIT string"))
}

fn opaque(value: &Value) -> Result<String> {
    Ok(text(&record(value, &["value"])?["value"])?.to_owned())
}

fn diagnostic(value: &Value) -> Result<()> {
    let value = record(value, &["message", "evidence"])?;
    text(&value["message"])?;
    metadata(&value["evidence"])
}

pub(super) fn metadata(value: &Value) -> Result<()> {
    let values = value
        .as_array()
        .ok_or_else(|| Error::msg("Expected WIT metadata list"))?;
    for value in values {
        let facet = record(value, &["schema", "json"])?;
        if text(&facet["schema"])?.is_empty()
            || !crate::json::decode(text(&facet["json"])?.as_bytes())?.is_object()
        {
            return Err(Error::msg("Invalid WIT metadata facet"));
        }
    }
    Ok(())
}

fn source(value: &Value) -> Result<()> {
    let source = record(value, &["reference", "values"])?;
    if !source["reference"].is_null() {
        text(&source["reference"])?;
    }
    let values = source["values"]
        .as_array()
        .ok_or_else(|| Error::msg("Expected source-value list"))?;
    for value in values {
        let value = record(value, &["key", "value"])?;
        text(&value["key"])?;
        match variant(&value["value"])? {
            ("boolean", value) if value.is_boolean() => {}
            ("text", value) if value.is_string() => {}
            ("number", value)
                if value.as_str().is_some_and(|value| {
                    value
                        .parse::<i64>()
                        .is_ok_and(|number| number.to_string() == value)
                }) => {}
            _ => return Err(Error::msg("Invalid source option value")),
        }
    }
    Ok(())
}
