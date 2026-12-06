use std::collections::HashSet;
use std::fs::File;
use std::io::{self, BufWriter, Seek, Write};

use laravel::{Error, Result};
use rustix::fs::{Dir, OFlags};
use serde_json::{Value, json};

use super::{
    Candidate, Completion, MAX_JOURNAL, Plan, Release, StepProgress, TransactionBinding, Vault,
    asset_progress, bucket, candidate_from, confined_open, custody_files, decode, evidence,
    item_id, item_progress, present, read_small, validate_plan, verify_custody,
};
use crate::records_and_archives::Pin;

impl Vault {
    /// Enumerate retained evidence without writing to the Vault. Use a quiescent
    /// Vault or a consistent snapshot: inspection does not take writer authority.
    pub fn audit_transactions(&self) -> Result<File> {
        let mut report = BufWriter::new(tempfile::tempfile()?);
        let journals = match confined_open(
            &self.root,
            "extensions/stashd-transactions",
            OFlags::DIRECTORY,
        ) {
            Ok(directory) => directory,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(report.into_inner()?);
            }
            Err(error) => return Err(error.into()),
        };
        for entry in Dir::read_from(&journals)? {
            let entry = entry?;
            let name = entry.file_name().to_bytes();
            let label = String::from_utf8_lossy(name);
            let row = match label.as_ref() {
                "." | ".." | "authority.lock" => continue,
                "retained-legacy" => {
                    let retained = confined_open(&journals, "retained-legacy", OFlags::DIRECTORY)?;
                    for entry in Dir::read_from(&retained)? {
                        let entry = entry?;
                        let name = entry.file_name().to_string_lossy();
                        if matches!(name.as_ref(), "." | "..") {
                            continue;
                        }
                        let row = match self.audit_journal(&retained, &name, true) {
                            Ok(row) => row,
                            Err(error) => json!({
                                "directory":format!("retained-legacy/{name}"),
                                "state":"unverified","reason":error.to_string()
                            }),
                        };
                        serde_json::to_writer(&mut report, &row)?;
                        report.write_all(b"\n")?;
                    }
                    continue;
                }
                "first-publication" => {
                    let result = (|| {
                        let scratch = confined_open(&journals, label.as_ref(), OFlags::DIRECTORY)?;
                        present(&scratch, "pending")
                    })();
                    match result {
                        Ok(false) => continue,
                        Ok(true) => json!({"directory":label,"state":"unpublished_object_scratch"}),
                        Err(error) => {
                            json!({"directory":label,"state":"unverified","reason":error.to_string()})
                        }
                    }
                }
                label
                    if label
                        .split_once(".preparing-")
                        .is_some_and(|(key, _)| is_bucket(key)) =>
                {
                    json!({"directory":label,"state":"unsealed_preparation"})
                }
                label => {
                    let audited = if is_bucket(label) {
                        self.audit_journal(&journals, label, false)
                    } else {
                        Err(Error::msg("Unrecognized journal entry"))
                    };
                    match audited {
                        Ok(row) => row,
                        Err(error) => {
                            json!({"directory":label,"state":"unverified","reason":error.to_string()})
                        }
                    }
                }
            };
            serde_json::to_writer(&mut report, &row)?;
            report.write_all(b"\n")?;
        }
        report.flush()?;
        let mut file = report.into_inner()?;
        file.rewind()?;
        Ok(file)
    }

    fn audit_journal(&self, journals: &File, name: &str, retained: bool) -> Result<Value> {
        let directory = confined_open(journals, name, OFlags::DIRECTORY)?;
        let bytes = read_small(&directory, "candidate.json", MAX_JOURNAL)?;
        let id = decode::<Candidate>(&bytes)?.delta.id;
        if bucket(&id)? != name {
            return Err(Error::msg(
                "Candidate is filed under a different transaction ID",
            ));
        }
        let (candidate, digest) = candidate_from(&directory, self, &id)?;
        let planned = present(&directory, "plan.json")?;
        let complete = present(&directory, "complete.json")?;
        let authorized = present(&directory, "custody-release.json")?;
        if retained && (planned || complete || authorized) {
            return Err(Error::msg(
                "Retained legacy seal has unexpected publication evidence",
            ));
        }
        if (complete && !planned) || (authorized && !complete) {
            return Err(Error::msg(
                "Completion or release has missing predecessor evidence",
            ));
        }
        let mut copies = 0;
        let mut names = HashSet::new();
        for change in custody_files(&candidate.delta) {
            super::validate_custody_name(&change.file)?;
            if !names.insert(&change.file) {
                return Err(Error::msg("Duplicate sealed custody file identity"));
            }
            if !authorized || present(&directory, &change.file)? {
                verify_custody(&directory, change)?;
                copies += 1;
            }
        }
        let mut state = "sealed";
        if planned {
            let (plan, plan_digest) = evidence::<Plan>(&directory, "plan.json")?;
            if plan.candidate != digest {
                return Err(Error::msg("Plan does not bind the sealed candidate"));
            }
            validate_plan(self, &candidate, &plan)?;
            let binding = TransactionBinding {
                id: id.clone(),
                candidate: digest.clone(),
                plan: plan_digest,
            };
            let mut outstanding_assets = false;
            let mut detached = false;
            for ((key, change), (_, step)) in candidate.delta.changes.iter().zip(plan.assets.iter())
            {
                let progress = asset_progress(self, &candidate, key, change, step, &binding)?;
                outstanding_assets |= !matches!(progress, StepProgress::Published);
                detached |= matches!(progress, StepProgress::Detached(_));
            }
            let item = item_progress(self, &plan, &binding, outstanding_assets)?;
            if complete && !matches!(item, StepProgress::Published) {
                return Err(Error::msg(
                    "Expected publication does not match verified Object evidence",
                ));
            }
            detached |= matches!(item, StepProgress::Detached(_));
            state = if detached {
                "acknowledgement_pending"
            } else {
                "planned"
            };
            if complete {
                let completion = evidence::<Completion>(&directory, "complete.json")?.0;
                if completion.status != "complete"
                    || completion.transaction_id != id
                    || completion.item
                        != (Pin {
                            object_id: plan.item.object_id.clone(),
                            version: plan.item.version,
                        })
                {
                    return Err(Error::msg("Completion does not match the retained plan"));
                }
                state = "complete";
                if authorized {
                    let release = evidence::<Release>(&directory, "custody-release.json")?.0;
                    if release.candidate != digest || release.completion != completion {
                        return Err(Error::msg(
                            "Custody release contradicts retained completion",
                        ));
                    }
                    state = if copies == 0 {
                        "released"
                    } else {
                        "release_incomplete"
                    };
                }
            }
        } else if !retained
            && self.verified_head(&item_id(&candidate.delta.uri)?)? != candidate.base
        {
            return Err(Error::msg(
                "Sealed candidate has a different Item predecessor",
            ));
        }
        let metadata = &candidate.delta.metadata;
        if !complete
            && metadata.get(super::super::custody::CAPTURE_LINK).is_none()
            && (metadata.get("stashd.filesystem.source").is_some()
                || metadata.get("stashd.external.acquisition").is_some())
        {
            state = "ambiguous_legacy_acquisition";
        }
        let directory = if retained {
            state = "retained_legacy";
            format!("retained-legacy/{name}")
        } else {
            name.to_owned()
        };
        Ok(
            json!({"directory":directory,"transaction_id":id,"state":state,"custody_files":copies,
            "candidate_sha512":digest}),
        )
    }
}

fn is_bucket(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}
