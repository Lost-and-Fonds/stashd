mod journal;
mod storage;

use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use laravel::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::task::{self, JoinSet};
use uuid::Uuid;

use super::{Evidence, Vault, publication_boundary};
use journal::{Event, Journal};
use storage::{RECORD_LIMIT, Storage};

const MAXIMUM_BYTES: u64 = 16 * 1024 * 1024 * 1024;
const MAXIMUM_LEASE_MS: u64 = 300_000;
const CONNECTIONS: usize = 8;
const TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Binding {
    item: String,
    producer: String,
    source: String,
}

impl Binding {
    fn validate(&self) -> Result<()> {
        text(&self.item, 512)?;
        super::item_id(&self.item)?;
        text(&self.producer, 512)?;
        text(&self.source, 512)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Grant {
    attempt: Uuid,
    incarnation: Uuid,
    token: Uuid,
    epoch: u64,
    maximum_bytes: u64,
}

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
struct Component {
    asset: String,
    component: String,
}

impl Component {
    fn validate(&self) -> Result<()> {
        for key in [&self.asset, &self.component] {
            if key.len() > 255
                || key.split('/').any(|part| {
                    matches!(part, "" | "." | "..")
                        || !part
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
                })
            {
                return Err(Error::msg("Invalid custody component key"));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Preparation {
    scope: Uuid,
    grant: Grant,
    key: Component,
}

impl Preparation {
    fn validate(&self) -> Result<()> {
        self.key.validate()?;
        if self.grant.epoch == 0
            || self.grant.maximum_bytes > MAXIMUM_BYTES
            || self.grant.attempt.is_nil()
            || self.grant.incarnation.is_nil()
            || self.grant.token.is_nil()
        {
            return Err(Error::msg("Invalid custody preparation grant"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Prepared {
    id: Uuid,
    request: Preparation,
    evidence: Evidence,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum Continuation {
    Keep,
    Set(String),
    Clear,
}

impl Continuation {
    fn validate(&self) -> Result<()> {
        if let Self::Set(value) = self {
            text(value, 2048)?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum Outcome {
    Complete,
    Partial(String),
    Indeterminate(String),
}

impl Outcome {
    fn validate(&self) -> Result<()> {
        match self {
            Self::Complete => Ok(()),
            Self::Partial(evidence) | Self::Indeterminate(evidence) => text(evidence, 4096),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    id: Uuid,
    key: Component,
    evidence: Evidence,
    sequence: u64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Accepted {
    receipt: Receipt,
    prepared: Prepared,
    continuation: Continuation,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Settlement {
    watermark: u64,
    outcome: Outcome,
}

fn text(value: &str, maximum: usize) -> Result<()> {
    if value.is_empty() || value.len() > maximum {
        return Err(Error::msg("Empty or over-limit custody value"));
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "kebab-case", deny_unknown_fields)]
enum Request {
    Status,
    Inspect {
        scope: Uuid,
    },
    Receipt {
        scope: Uuid,
        key: Component,
    },
    Activate {
        scope: Uuid,
        binding: Binding,
        attempt: Uuid,
        expected_epoch: u64,
        lease_ms: u64,
        maximum_bytes: u64,
    },
    Renew {
        scope: Uuid,
        grant: Grant,
        lease_ms: u64,
    },
    Revoke {
        scope: Uuid,
        grant: Grant,
    },
    Cancel {
        scope: Uuid,
        expected_epoch: u64,
    },
    Accept {
        scope: Uuid,
        grant: Grant,
        prepared: Uuid,
        continuation: Continuation,
    },
    Prepare {
        preparation: Preparation,
    },
    Settle {
        scope: Uuid,
        grant: Grant,
        watermark: u64,
        outcome: Outcome,
    },
    Collect,
}

struct Service {
    _leader: File,
    storage: Storage,
    journal: Mutex<Journal>,
    capability: &'static str,
}

impl Service {
    fn journal(&self) -> Result<MutexGuard<'_, Journal>> {
        self.journal
            .lock()
            .map_err(|_| Error::msg("Custody authority stopped after an internal failure"))
    }

    fn request(&self, request: Request) -> Result<Value> {
        if matches!(request, Request::Collect) {
            let _no_preparers = self.storage.preparation_lock(true)?;
            let cleanup = self.journal()?.cleanup()?;
            return Ok(json!({"removed":cleanup.collect(&self.storage)?}));
        }
        if let Request::Accept {
            scope,
            grant,
            prepared,
            continuation,
        } = request
        {
            return self.accept(scope, grant, prepared, continuation);
        }
        let mut journal = self.journal()?;
        if matches!(request, Request::Status) {
            return Ok(json!({
                "profile":self.storage.profile, "incarnation":journal.incarnation,
                "quarantined_scopes":journal.quarantined.len(), "uncertain":journal.uncertain,
                "maximum_payload_bytes":MAXIMUM_BYTES
            }));
        }
        journal.require_healthy()?;
        let incarnation = journal.incarnation;
        let result = match request {
            Request::Inspect { scope } => journal.scope(scope)?.inspect(incarnation),
            Request::Receipt { scope, key } => {
                key.validate()?;
                json!(
                    journal
                        .scope(scope)?
                        .accepted
                        .get(&key)
                        .map(|entry| &entry.receipt)
                )
            }
            Request::Prepare { preparation } => {
                preparation.validate()?;
                journal
                    .scope(preparation.scope)?
                    .require_live(incarnation, preparation.grant)?;
                Value::Null
            }
            Request::Activate {
                scope,
                binding,
                attempt,
                expected_epoch,
                lease_ms,
                maximum_bytes,
            } => {
                binding.validate()?;
                let deadline = deadline(lease_ms)?;
                if attempt.is_nil() || maximum_bytes > MAXIMUM_BYTES {
                    return Err(Error::msg(
                        "Missing Attempt identity or custody grant exceeds byte limit",
                    ));
                }
                let current = journal.open_scope(&self.storage, scope)?;
                current.require_open()?;
                if let Some(grant) = current.live(incarnation) {
                    if grant.attempt == attempt
                        && grant.epoch.checked_sub(1) == Some(expected_epoch)
                        && grant.maximum_bytes == maximum_bytes
                        && current.initial_lease_ms == lease_ms
                        && current.binding.as_ref() == Some(&binding)
                    {
                        return Ok(json!(grant));
                    }
                    return Err(Error::msg("Custody scope already has a live grant"));
                }
                if current.epoch != expected_epoch || current.attempts.contains(&attempt) {
                    return Err(Error::msg("Stale custody activation"));
                }
                let epoch = expected_epoch
                    .checked_add(1)
                    .ok_or_else(|| Error::msg("Custody epoch exhausted"))?;
                let grant = Grant {
                    attempt,
                    incarnation,
                    token: Uuid::new_v4(),
                    epoch,
                    maximum_bytes,
                };
                journal.commit(
                    &self.storage,
                    scope,
                    Event::Activate {
                        binding,
                        grant,
                        lease_ms,
                    },
                    Some(deadline),
                )?;
                json!(grant)
            }
            Request::Renew {
                scope,
                grant,
                lease_ms,
            } => {
                journal.scope(scope)?.require_live(incarnation, grant)?;
                journal.commit(
                    &self.storage,
                    scope,
                    Event::Renew { grant, lease_ms },
                    Some(deadline(lease_ms)?),
                )?;
                Value::Null
            }
            Request::Revoke { scope, grant } => {
                let current = journal.scope(scope)?;
                if current.revoked == Some(grant) && grant.incarnation == incarnation {
                    return Ok(Value::Null);
                }
                current.require_open()?;
                if current.active != Some(grant) || grant.incarnation != incarnation {
                    return Err(Error::msg("Stale custody authority"));
                }
                journal.commit(&self.storage, scope, Event::Revoke { grant }, None)?;
                Value::Null
            }
            Request::Cancel {
                scope,
                expected_epoch,
            } => {
                let current = journal.scope(scope)?;
                if current.epoch != expected_epoch {
                    return Err(Error::msg("Stale custody cancellation"));
                }
                if !current.cancelled {
                    journal.commit(&self.storage, scope, Event::Cancel { expected_epoch }, None)?;
                }
                Value::Null
            }
            Request::Settle {
                scope,
                grant,
                watermark,
                outcome,
            } => {
                outcome.validate()?;
                let current = journal.scope(scope)?;
                let settlement = Settlement { watermark, outcome };
                if let Some((recorded_grant, recorded)) = &current.settlement {
                    if *recorded_grant == grant && *recorded == settlement {
                        return Ok(json!(recorded));
                    }
                    return Err(Error::msg("Custody settlement conflicts"));
                }
                current.require_live(incarnation, grant)?;
                journal.commit(
                    &self.storage,
                    scope,
                    Event::Settle {
                        grant,
                        settlement: settlement.clone(),
                    },
                    None,
                )?;
                json!(settlement)
            }
            Request::Status | Request::Accept { .. } | Request::Collect => unreachable!(),
        };
        Ok(result)
    }

    fn accept(
        &self,
        scope: Uuid,
        grant: Grant,
        id: Uuid,
        continuation: Continuation,
    ) -> Result<Value> {
        continuation.validate()?;
        {
            let journal = self.journal()?;
            journal.require_healthy()?;
            journal
                .scope(scope)?
                .require_live(journal.incarnation, grant)?;
        }
        let _keep_prepared = self.storage.preparation_lock(false)?;
        let (_, header) = self.storage.prepared_record(id)?;
        if header.request.scope != scope || header.request.grant != grant {
            return Err(Error::msg(
                "Prepared payload belongs to a different custody grant",
            ));
        }
        let prepared = self.storage.verify_prepared(id)?;
        if prepared != header {
            return Err(Error::msg("Prepared payload changed during verification"));
        }
        #[cfg(feature = "custody-fault-injection")]
        verification_gate()?;
        let mut journal = self.journal()?;
        journal.require_healthy()?;
        let current = journal.scope(scope)?;
        current.require_live(journal.incarnation, grant)?;
        let key = &prepared.request.key;
        if let Some(saved) = current.accepted.get(key) {
            if saved.prepared == prepared && saved.continuation == continuation {
                return Ok(json!(saved.receipt));
            }
            return Err(Error::msg(
                "Custody component already accepted a different checkpoint",
            ));
        }
        let receipt = Receipt {
            id: Uuid::new_v5(&scope, &serde_json::to_vec(key)?),
            key: key.clone(),
            evidence: prepared.evidence.clone(),
            sequence: current.sequence + 1,
        };
        journal.commit(
            &self.storage,
            scope,
            Event::Accept {
                accepted: Box::new(Accepted {
                    receipt: receipt.clone(),
                    prepared,
                    continuation,
                }),
            },
            None,
        )?;
        drop(journal);
        publication_boundary("custody-before-reply");
        Ok(json!(receipt))
    }
}

#[cfg(feature = "custody-fault-injection")]
fn verification_gate() -> Result<()> {
    use std::io::Read;

    if let Some(path) = std::env::var_os("STASHD_CUSTODY_VERIFICATION_GATE") {
        let mut gate = UnixStream::connect(path)?;
        gate.set_read_timeout(Some(TIMEOUT))?;
        gate.read_exact(&mut [0])?;
    }
    Ok(())
}

fn deadline(lease_ms: u64) -> Result<Duration> {
    if !(1..=MAXIMUM_LEASE_MS).contains(&lease_ms) {
        return Err(Error::msg("Custody lease is outside supported limits"));
    }
    Ok(storage::boottime() + Duration::from_millis(lease_ms))
}

pub(crate) fn capabilities(root: &Path) -> Result<Value> {
    let vault = Vault::open(root)?;
    Ok(
        json!({"profile":storage::profile(&vault)?, "durability":"unqualified",
              "proof_mode_available":cfg!(feature = "custody-fault-injection")}),
    )
}

pub(crate) fn prepare(root: &Path, request: &str, source: &Path) -> Result<Value> {
    let preparation: Preparation = storage::decode(request.as_bytes())?;
    let storage = Storage::open(&Vault::open(root)?)?;
    let setup = json!({"op":"prepare","preparation":preparation}).to_string();
    let reply = send(&storage, &setup)?;
    if !reply.get("ok").is_some_and(Value::is_null) {
        return Err(Error::msg(format!("Preparation not authorised: {reply}")));
    }
    Ok(json!(storage.prepare(preparation, source)?))
}

pub(crate) fn request(root: &Path, command: &str) -> Result<Value> {
    let storage = Storage::open(&Vault::open(root)?)?;
    send(&storage, command)
}

fn send(storage: &Storage, command: &str) -> Result<Value> {
    if command.len() > RECORD_LIMIT || command.bytes().any(|byte| byte == b'\n') {
        return Err(Error::msg("Custody command exceeds frame limits"));
    }
    let mut stream = UnixStream::connect(storage.socket())?;
    stream.set_read_timeout(Some(Duration::from_secs(60)))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    writeln!(stream, "{command}")?;
    storage::decode(&read_line(&stream)?)
}

pub(crate) async fn serve(
    root: PathBuf,
    qualification: Option<PathBuf>,
    proof: bool,
) -> Result<()> {
    let (service, listener) = task::spawn_blocking(move || {
        let vault = Vault::open(&root)?;
        let profile = storage::profile(&vault)?;
        let capability = profile.qualify(qualification.as_deref(), proof)?;
        let (storage, leader) = Storage::start(&vault)?;
        if storage.profile != profile {
            return Err(Error::msg("Custody mount changed during startup"));
        }
        storage::sync_vault(&vault, &root)?;
        let journal = Journal::recover(&storage, capability)?;
        let socket = storage.socket();
        match std::fs::symlink_metadata(&socket) {
            Ok(metadata) if metadata.file_type().is_socket() => std::fs::remove_file(&socket)?,
            Ok(_) => return Err(Error::msg("Invalid custody socket evidence")),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let listener = UnixListener::bind(socket)?;
        listener.set_nonblocking(true)?;
        let service = Service {
            _leader: leader,
            storage,
            journal: Mutex::new(journal),
            capability,
        };
        Ok::<_, Error>((Arc::new(service), listener))
    })
    .await??;
    let listener = tokio::net::UnixListener::from_std(listener)?;
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    let mut requests = JoinSet::new();
    println!("{}", json!({"ready":true, "durability":service.capability}));
    loop {
        tokio::select! {
            _ = terminate.recv() => break,
            _ = interrupt.recv() => break,
            Some(result) = requests.join_next(), if !requests.is_empty() => result?,
            incoming = listener.accept(), if requests.len() < CONNECTIONS => {
                let (stream, _) = incoming?;
                let stream = stream.into_std()?;
                let service = service.clone();
                requests.spawn_blocking(move || {
                    if let Err(error) = serve_one(&service, stream) {
                        tracing::debug!(%error, "Custody connection closed");
                    }
                });
            }
        }
    }
    drop(listener);
    while let Some(result) = requests.join_next().await {
        result?;
    }
    std::fs::remove_file(service.storage.socket())?;
    Ok(())
}

fn read_line(stream: &UnixStream) -> Result<Vec<u8>> {
    use std::io::Read;
    let mut bytes = Vec::new();
    BufReader::new(stream)
        .take((RECORD_LIMIT + 1) as u64)
        .read_until(b'\n', &mut bytes)?;
    if bytes.len() > RECORD_LIMIT || bytes.pop() != Some(b'\n') {
        return Err(Error::msg("Invalid custody command frame"));
    }
    Ok(bytes)
}

fn serve_one(service: &Service, mut stream: UnixStream) -> Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    let result = storage::decode(&read_line(&stream)?).and_then(|command| service.request(command));
    let reply = match result {
        Ok(value) => json!({"durability":service.capability,"ok":value}),
        Err(error) => json!({"durability":service.capability,"error":error.to_string()}),
    };
    let encoded = serde_json::to_string(&reply)?;
    if encoded.len() >= RECORD_LIMIT {
        return Err(Error::msg("Custody reply exceeds frame limit"));
    }
    writeln!(stream, "{encoded}")?;
    Ok(())
}
