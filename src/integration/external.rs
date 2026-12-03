use std::path::PathBuf;
use std::time::Duration;

use laravel::db::{self, AnyTransaction};
use laravel::model::{BelongsTo, Model, model};
use laravel::{Error, Result};
use laravel_postgres::{self as pg, Insert, Update};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::operations::{self, Attempt, Outcome};
use crate::plugins::{
    CommitDiscovery, DiscoveryBatch, DiscoveryProgress, InputMethod, MAX_DISCOVERIES, Packages,
    invoke_discovery, run_input,
};

use super::models::{Component, DiscoveryRun, Input, InputId, RunId, SourceId};
use super::{Batch, Intent, Observation, current_run, save_batch};

pub const EXTERNAL_DISCOVERY: &str = "integration.external-discovery.v1";
pub(super) const DEADLINE: Duration = Duration::from_secs(20);

// Keep the existing text encoding: a protocol token may contain NUL.
#[derive(Clone, Debug, Deserialize, Serialize, laravel::Newtype)]
#[serde(transparent)]
pub(super) struct EncodedToken(String);

impl EncodedToken {
    fn encode(value: &str) -> Result<Self> {
        Ok(Self(serde_json::to_string(value)?))
    }

    fn decode(&self) -> Result<String> {
        Ok(serde_json::from_str(&self.0)?)
    }
}

#[model(table = "external_input_pins")]
struct ExternalInputPin {
    #[key]
    input_id: InputId,
    plugin: String,
    revision: String,
    component: String,
    resolved: EncodedToken,
    resolved_key: Vec<u8>,
    refresh_state: Option<EncodedToken>,
    producer_namespace: Option<ProducerNamespace>,
    #[belongs_to]
    input: BelongsTo<Input>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, laravel::Newtype)]
#[serde(transparent)]
pub(super) struct ProducerNamespace(pub(super) String);

pub async fn configure_external(
    store: PathBuf,
    plugin: String,
    revision: String,
    component: String,
    reference: String,
    producer_namespace: Option<String>,
) -> Result<Value> {
    let packages = Packages::open(&store)?;
    let progressive = packages.progressive_input(&plugin, &revision, &component)?;
    let producer_namespace = match (progressive, producer_namespace) {
        (true, Some(domain))
            if !domain.is_empty()
                && domain.len() <= 255
                && !domain
                    .chars()
                    .any(|ch| ch.is_whitespace() || ch.is_control()) =>
        {
            Some(ProducerNamespace(domain))
        }
        (true, _) => {
            return Err(Error::msg(
                "v0.20 Input requires an explicit producer namespace",
            ));
        }
        (false, None) => None,
        (false, Some(_)) => {
            return Err(Error::msg(
                "A producer namespace applies only to a v0.20 Input",
            ));
        }
    };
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
    let identity = EncodedToken::encode(id)?;
    let key = Sha256::digest(identity.0.as_bytes()).to_vec();
    db::transaction(async |tx| {
        pg::share_row_exclusive(&[ExternalInputPin::META.table])?.on(tx)?.statement().await?;
        let saved = ExternalInputPin::query().filter(
            ExternalInputPin::plugin.eq(&plugin) & ExternalInputPin::revision.eq(&revision)
                & ExternalInputPin::component.eq(&component) & ExternalInputPin::resolved_key.eq(&key)
                & ExternalInputPin::resolved.eq(&identity),
        );
        let saved = pg::compile(&saved)?.on(tx)?.select_one_as::<ExternalInputPin>().await?;
        let input = match saved {
            Some(saved) if saved.producer_namespace == producer_namespace => saved.input_id,
            Some(_) => return Err(Error::msg("Pinned Input already belongs to a different producer namespace")),
            None => {
                let input = Insert::new().value(Input::component, Component::External)
                    .returning([Input::id])?.on(tx)?.scalar::<InputId>().await?
                    .ok_or_else(|| Error::msg("External Input was not saved"))?;
                Insert::new().value(ExternalInputPin::input_id, input)
                    .value(ExternalInputPin::plugin, &plugin).value(ExternalInputPin::revision, &revision)
                    .value(ExternalInputPin::component, &component).value(ExternalInputPin::resolved, &identity)
                    .value(ExternalInputPin::producer_namespace, &producer_namespace)
                    .value(ExternalInputPin::resolved_key, &key).statement()?.on(tx)?.insert().await?;
                input
            }
        };
        Ok(json!({"id":input,"kind":"input","component":"external","plugin":plugin,"revision":revision,"entrypoint":component,"resolved":id,"producer_namespace":producer_namespace}))
    }).await
}

#[derive(Serialize, Deserialize)]
pub(super) struct Job {
    pub(super) run: RunId,
    pub(super) input: InputId,
    pub(super) plugin: String,
    pub(super) revision: String,
    pub(super) component: String,
    pub(super) resolved: String,
    intent: Intent,
    refresh: Option<String>,
    #[serde(default)]
    pub(super) producer_namespace: Option<ProducerNamespace>,
}

pub(super) async fn job(
    tx: &mut AnyTransaction<'_>,
    input: InputId,
    run: RunId,
    intent: Intent,
) -> Result<Job> {
    let query = ExternalInputPin::query().filter(ExternalInputPin::input_id.eq(input));
    let pin = pg::compile(&query)?
        .on(tx)?
        .select_one_as::<ExternalInputPin>()
        .await?
        .ok_or_else(|| Error::msg("External Input pin not found"))?;
    Ok(Job {
        run,
        input,
        plugin: pin.plugin,
        revision: pin.revision,
        component: pin.component,
        intent,
        resolved: pin.resolved.decode()?,
        producer_namespace: pin.producer_namespace,
        refresh: if intent == Intent::Refresh {
            pin.refresh_state
                .as_ref()
                .map(EncodedToken::decode)
                .transpose()?
        } else {
            None
        },
    })
}

pub(super) async fn save_refresh(
    tx: &mut AnyTransaction<'_>,
    input: InputId,
    refresh: &Option<EncodedToken>,
) -> Result<()> {
    Update::new()
        .set(ExternalInputPin::refresh_state, refresh)
        .filter(ExternalInputPin::input_id.eq(input))
        .statement()?
        .on(tx)?
        .update()
        .await?;
    Ok(())
}

pub async fn discover_external(
    attempt: &Attempt,
    store: impl FnOnce() -> Result<PathBuf>,
) -> Result<Outcome<Value>> {
    let job: Job = serde_json::from_str(attempt.input())?;
    let run = job.run;
    let saved = current_run(run, attempt.assignment())
        .await?
        .ok_or_else(|| Error::msg("External Discovery Run no longer belongs to this Assignment"))?;
    if let Some(coverage) = saved.coverage {
        return Ok(Outcome::Succeeded(
            json!({"run_id":run,"coverage":serde_json::from_str::<Value>(coverage.0.get())?}),
        ));
    }
    let expected = saved.continuation;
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
            input: job.input,
            expected,
            terminal: false,
        },
        operations::wait_for_revocation(attempt),
    )
    .await;
    if result.as_ref().is_err_and(|error| {
        error
            .downcast_ref::<crate::plugins::TeardownFailed>()
            .is_some()
    }) {
        return result.map(Outcome::Succeeded);
    }
    // A terminal commit is authoritative even if the peer or its acknowledgement
    // failed. Re-read PostgreSQL because cancellation can land at COMMIT.
    let terminal = DiscoveryRun::query()
        .find(run)
        .await?
        .and_then(|run| run.coverage);
    if let Some(terminal) = terminal {
        if !result
            .as_ref()
            .is_ok_and(|reply| reply["result"].get("ok").is_some())
        {
            tracing::warn!(
                %run,
                "External invocation ended after durable terminal discovery"
            );
        }
        return Ok(Outcome::Succeeded(
            json!({"run_id":run,"coverage":serde_json::from_str::<Value>(terminal.0.get())?}),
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
    run: RunId,
    input: InputId,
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
                Some(serde_json::value::to_raw_value(
                    &json!({"kind":"exhaustive","refresh_state":refresh}),
                )?),
                Some(refresh.as_deref().map(EncodedToken::encode).transpose()?),
            ),
            DiscoveryProgress::Partial(value) | DiscoveryProgress::Indeterminate(value) => {
                (None, Some(serde_json::value::to_raw_value(&value)?), None)
            }
        };
        let observations = batch
            .items
            .iter()
            .map(|item| {
                let id = item["id"].as_str().expect("validated discovery identity");
                Observation::new(
                    SourceId(format!("{:x}", Sha256::digest(id.as_bytes()))),
                    item,
                )
            })
            .collect::<Result<Vec<_>>>()?;
        operations::renew(self.attempt, operations::ATTEMPT_LEASE).await?;
        save_batch(
            self.attempt,
            Batch {
                run: self.run,
                input: self.input,
                expected: &self.expected,
                observations: &observations,
                continuation: &continuation,
                coverage: terminal.as_deref(),
                refresh: refresh.as_ref(),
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
