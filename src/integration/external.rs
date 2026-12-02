use std::path::PathBuf;
use std::time::Duration;

use laravel::db::{self, AnyTransaction, query};
use laravel::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::operations::{self, Attempt, Outcome};
use crate::plugins::{
    CommitDiscovery, DiscoveryBatch, DiscoveryProgress, InputMethod, MAX_DISCOVERIES, Packages,
    invoke_discovery, run_input,
};

use super::{Batch, Intent, encode_observations, save_batch};

pub const EXTERNAL_DISCOVERY: &str = "integration.external-discovery.v1";
pub(super) const DEADLINE: Duration = Duration::from_secs(20);

pub async fn configure_external(
    store: PathBuf,
    plugin: String,
    revision: String,
    component: String,
    reference: String,
) -> Result<Value> {
    let packages = Packages::open(&store)?;
    let probe = run_input(
        packages,
        plugin.clone(),
        revision.clone(),
        component.clone(),
        InputMethod::CanResolve,
        reference.clone(),
        DEADLINE,
    )
    .await?;
    if probe["result"] != true {
        return Err(Error::msg("Selected Input cannot resolve this source"));
    }
    let resolved = run_input(
        Packages::open(&store)?,
        plugin.clone(),
        revision.clone(),
        component.clone(),
        InputMethod::Resolve,
        reference,
        DEADLINE,
    )
    .await?;
    let id = resolved["result"]["ok"]["id"]
        .as_str()
        .ok_or_else(|| Error::msg("Selected Input returned a typed resolution failure"))?;
    let identity = serde_json::to_string(id)?;
    db::transaction(async |tx| {
        query!(tx, "LOCK TABLE external_input_pins IN SHARE ROW EXCLUSIVE MODE").statement().await?;
        let saved = query!(tx,
            "SELECT input_id::text FROM external_input_pins
             WHERE plugin={plugin} AND revision={revision} AND component={component}
                   AND resolved_key=sha256(convert_to({identity}, 'UTF8')) AND resolved={identity}"
        ).scalar::<String>().await?;
        let input = match saved {
            Some(input) => input,
            None => {
                let input = query!(tx, "INSERT INTO inputs (component) VALUES ('external') RETURNING id::text")
                    .scalar::<String>().await?.ok_or_else(|| Error::msg("External Input was not saved"))?;
                query!(tx,
                    "INSERT INTO external_input_pins (input_id,plugin,revision,component,resolved,resolved_key)
                     VALUES ({input}::text::uuid,{plugin},{revision},{component},{identity},
                             sha256(convert_to({identity}, 'UTF8')))"
                ).insert().await?;
                input
            }
        };
        Ok(json!({"id":input,"kind":"input","component":"external","plugin":plugin,"revision":revision,"entrypoint":component,"resolved":id}))
    }).await
}

#[derive(Serialize, Deserialize)]
pub(super) struct Job {
    pub(super) run: String,
    pub(super) input: String,
    pub(super) plugin: String,
    pub(super) revision: String,
    pub(super) component: String,
    resolved: String,
    intent: Intent,
    refresh: Option<String>,
}

pub(super) async fn job(
    tx: &mut AnyTransaction<'_>,
    input: &str,
    run: &str,
    intent: Intent,
) -> Result<Job> {
    let (plugin, revision, component, resolved, current) = query!(tx,
        "SELECT plugin, revision, component, resolved, refresh_state FROM external_input_pins WHERE input_id={input}::text::uuid"
    ).select_one_as::<(String,String,String,String,Option<String>)>().await?
        .ok_or_else(|| Error::msg("External Input pin not found"))?;
    Ok(Job {
        run: run.into(),
        input: input.into(),
        plugin,
        revision,
        component,
        intent,
        resolved: serde_json::from_str(&resolved)?,
        refresh: if intent == Intent::Refresh {
            current
                .map(|value| serde_json::from_str(&value))
                .transpose()?
        } else {
            None
        },
    })
}

pub async fn discover_external(
    attempt: &Attempt,
    store: impl FnOnce() -> Result<PathBuf>,
) -> Result<Outcome<Value>> {
    let job: Job = serde_json::from_str(attempt.input())?;
    let run = &job.run;
    let assignment = attempt.assignment().to_string();
    let (expected, coverage) = query!(
        "SELECT continuation, coverage::text FROM discovery_runs WHERE id={run}::text::uuid AND assignment_id={assignment}::text::uuid"
    ).select_one_as::<(Option<String>, Option<String>)>().await?
        .ok_or_else(|| Error::msg("External Discovery Run no longer belongs to this Assignment"))?;
    if let Some(coverage) = coverage {
        return Ok(Outcome::Succeeded(
            json!({"run_id":run,"coverage":serde_json::from_str::<Value>(&coverage)?}),
        ));
    }
    let request = json!({"request":{
        "input-id":job.resolved,"intent":job.intent,"options":[],
        "continuation":state(expected.as_deref())?,"refresh-state":job.refresh.map(|value| json!({"value":value})),
        "maximum-items-per-batch":MAX_DISCOVERIES,
    }, "credentials":[]});
    let result = invoke_discovery(
        Packages::open(&store()?)?,
        (job.plugin, job.revision, job.component),
        request,
        DEADLINE,
        Session {
            attempt,
            run,
            input: &job.input,
            expected,
            terminal: false,
        },
        operations::wait_for_revocation(attempt),
    )
    .await;
    // A terminal commit is authoritative even if the peer or its acknowledgement
    // failed. Re-read PostgreSQL because cancellation can land at COMMIT.
    let terminal = query!(
        "SELECT coverage::text FROM discovery_runs WHERE id={run}::text::uuid AND coverage IS NOT NULL"
    ).scalar::<String>().await?;
    if let Some(terminal) = terminal {
        if !result
            .as_ref()
            .is_ok_and(|reply| reply["result"].get("ok").is_some())
        {
            tracing::warn!(
                run,
                "External invocation ended after durable terminal discovery"
            );
        }
        return Ok(Outcome::Succeeded(
            json!({"run_id":run,"coverage":serde_json::from_str::<Value>(&terminal)?}),
        ));
    }
    let result = result?;
    if let Some(failure) = invocation_failure(&result, "discovery") {
        return Ok(failure);
    }
    Err(Error::msg(
        "External discovery ended without accepted terminal coverage",
    ))
}

pub(super) fn invocation_failure(result: &Value, lifecycle: &str) -> Option<Outcome<Value>> {
    let error = &result["result"]["error"];
    let tag = error["tag"].as_str()?;
    let reason = format!("External {lifecycle} returned {tag}");
    Some(if error["value"]["retryable"].as_bool() == Some(true) {
        Outcome::Retryable(reason)
    } else {
        Outcome::Failed(reason)
    })
}

struct Session<'a> {
    attempt: &'a Attempt,
    run: &'a str,
    input: &'a str,
    expected: Option<String>,
    terminal: bool,
}

impl CommitDiscovery for Session<'_> {
    async fn commit(&mut self, wire: Value) -> Result<Value> {
        if self.terminal
            || wire["items"]
                .as_array()
                .is_some_and(|items| items.len() > MAX_DISCOVERIES)
        {
            return Ok(json!({"error":"rejected"}));
        }
        let batch = DiscoveryBatch::from_wire(wire)?;
        let (continuation, terminal, refresh) = match batch.progress {
            DiscoveryProgress::More(value) => (Some(serde_json::to_string(&value)?), None, None),
            DiscoveryProgress::Exhaustive(refresh) => (
                None,
                Some(json!({"kind":"exhaustive","refresh_state":refresh}).to_string()),
                Some(
                    refresh
                        .map(|value| serde_json::to_string(&value))
                        .transpose()?,
                ),
            ),
            DiscoveryProgress::Partial(value) | DiscoveryProgress::Indeterminate(value) => {
                (None, Some(value.to_string()), None)
            }
        };
        let observations = encode_observations(batch.items.iter().map(|item| {
            let id = item["id"].as_str().expect("validated discovery identity");
            (format!("{:x}", Sha256::digest(id.as_bytes())), item)
        }))?;
        operations::renew(self.attempt, operations::ATTEMPT_LEASE).await?;
        save_batch(
            self.attempt,
            Batch {
                run: self.run,
                input: self.input,
                expected: self.expected.as_deref(),
                batch: &observations,
                continuation: continuation.as_deref(),
                coverage: terminal.as_deref(),
                refresh: refresh.as_ref().map(|value| value.as_deref()),
            },
        )
        .await?;
        self.expected = continuation;
        self.terminal = terminal.is_some();
        Ok(json!({"ok":null}))
    }
}

fn state(value: Option<&str>) -> Result<Option<Value>> {
    value
        .map(|encoded| Ok(json!({"value":serde_json::from_str::<String>(encoded)?})))
        .transpose()
}
