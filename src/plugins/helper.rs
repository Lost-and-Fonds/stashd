use std::collections::HashMap;
use std::fs::File;
use std::os::fd::AsFd;
use std::os::unix::fs::FileExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use laravel::{Error, Result, config::Section, task};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, ChildStdin};
use tokio::sync::{Notify, watch};
use uuid::Uuid;

use super::progressive::Session;
use super::rpc::{TeardownFailed, namespace_pidfd, record, sandbox, stop_launcher, stop_namespace};
use super::staging::{Staging, Stream, Writer, handle};
use crate::helper_supervisor::{EXITED, FAILED, STARTED};
use crate::records_and_archives::custody::StagingAllocation;

const RESOURCE: &str = "stashd:plugin/io-host.helper-process";
const START: &str = "stashd:plugin/io-host.start-helper";
const POLL: &str = "stashd:plugin/io-host.helper-process.next-event";
const CANCEL: &str = "stashd:plugin/io-host.helper-process.cancel";
const DROP: &str = "stashd:plugin/rpc.resource-drop";
const MAX_HELPERS: usize = 8;
const SPOOL_BYTES: u64 = 16 * 1024 * 1024;
const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
const HELPER_TIMEOUT: Duration = Duration::from_secs(900);

#[derive(Section)]
struct HelperConfig {
    #[env("STASHD_PLUGIN_HELPERS")]
    programs: Option<String>,
}

pub(super) struct Helpers {
    root: PathBuf,
    placement: Option<File>,
    live: HashMap<String, Helper>,
}

struct Helper {
    output: Arc<Output>,
    cancel: watch::Sender<bool>,
    process: tokio::task::JoinHandle<Result<()>>,
    delivered: [u64; 2],
    activity: u64,
    ended: bool,
}

struct Output {
    channels: [File; 2],
    state: Mutex<OutputState>,
    changed: Notify,
    _allocation: StagingAllocation,
}

#[derive(Default)]
struct OutputState {
    sizes: [u64; 2],
    activity: u64,
    terminal: Option<Terminal>,
    determined: bool,
    cancelled: bool,
}

enum Terminal {
    Exited(i32, Option<Box<Writer>>),
    Cancelled,
    TimedOut,
    Failed(&'static str),
}

impl Helpers {
    pub(super) fn new(root: PathBuf, placement: Option<File>) -> Self {
        Self {
            root,
            placement,
            live: HashMap::new(),
        }
    }

    pub(super) fn handles(method: &str, params: &Value) -> bool {
        matches!(method, START | POLL | CANCEL)
            || method == DROP && params["resource"]["$resource"]["type"] == RESOURCE
    }

    pub(super) async fn call(
        &mut self,
        session: &mut Session,
        method: &str,
        params: Value,
        response_bytes: usize,
    ) -> Result<Value> {
        if method == START {
            session.require_live().await?;
            return self.start(session, &params).await;
        }
        let fields = record(
            &params,
            match method {
                DROP => &["resource"],
                CANCEL => &["self"],
                POLL => &["self", "wait-ms"],
                _ => unreachable!(),
            },
        )?;
        let (kind, id) = handle(&fields[if method == DROP { "resource" } else { "self" }])?;
        if kind != RESOURCE {
            return Err(Error::msg("Wrong helper resource type"));
        }
        if method == DROP {
            let helper = self.live.get_mut(id).ok_or_else(unknown)?;
            let stopped = helper.stop().await;
            self.live.remove(id);
            stopped?;
            return Ok(Value::Null);
        }
        let helper = self.live.get_mut(id).ok_or_else(unknown)?;
        if method == CANCEL {
            helper.cancel();
            return Ok(Value::Null);
        }
        let wait: u32 = serde_json::from_value(fields["wait-ms"].clone())?;
        let deadline =
            tokio::time::Instant::now() + Duration::from_millis(u64::from(wait.min(1000)));
        loop {
            let cancelled = session.cancel_requested().await?;
            let state = helper.next(&mut session.staging, response_bytes).await?;
            let now = tokio::time::Instant::now();
            if cancelled || state != "pending" || now >= deadline {
                return Ok(json!({"invocation-cancel-requested": cancelled, "state": state}));
            }
            let wake = deadline.min(now + Duration::from_millis(25));
            let _ = tokio::time::timeout_at(wake, helper.output.changed.notified()).await;
        }
    }

    async fn start(&mut self, session: &mut Session, params: &Value) -> Result<Value> {
        let fields = record(params, &["name", "args", "input", "output", "credentials"])?;
        let name = fields["name"]
            .as_str()
            .ok_or_else(|| Error::msg("Invalid helper name"))?;
        let args: Vec<String> = serde_json::from_value(fields["args"].clone())?;
        let credentials = fields["credentials"]
            .as_array()
            .ok_or_else(|| Error::msg("Expected helper credential bindings"))?;
        for binding in credentials {
            let binding = record(binding, &["name", "reference"])?;
            if !binding["name"].is_string()
                || !record(&binding["reference"], &["id"])?["id"].is_string()
            {
                return Err(Error::msg("Invalid helper credential binding"));
            }
        }
        let has_output = !fields["output"].is_null();
        let writer = has_output
            .then(|| session.staging.take_writer(&fields["output"]))
            .transpose()?
            .flatten();
        let input = (!fields["input"].is_null())
            .then(|| session.staging.take_stream(&fields["input"]))
            .transpose()?;
        let config = laravel::config();
        let approved = config.section::<HelperConfig>();
        if !credentials.is_empty() {
            return Ok(json!({"error":"credential-denied"}));
        }
        if !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_+-".contains(&byte))
            || name.is_empty()
            || !approved
                .programs
                .as_ref()
                .is_some_and(|list| list.split(',').any(|program| program == name))
            || self.placement.is_none()
        {
            return Ok(json!({"error":"denied"}));
        }
        if input.as_ref().is_some_and(Stream::has_failed) {
            return Ok(
                json!({"error": variant("input-failed", json!("Helper input unavailable"))}),
            );
        }
        if has_output && writer.is_none() {
            return Ok(json!({"error": variant("failed", json!("Staged writer is closed"))}));
        }
        if let Some(writer) = &writer
            && !writer.is_live().await
        {
            return Ok(
                json!({"error": variant("failed", json!("Staged writer reservation is closed"))}),
            );
        }
        if self.live.len() >= MAX_HELPERS {
            return Ok(
                json!({"error": variant("unavailable", json!("Helper resource limit reached"))}),
            );
        }
        let allocation = match session
            .helper_storage(SPOOL_BYTES * if has_output { 1 } else { 2 })
            .await
        {
            Ok(allocation) => allocation,
            Err(_) => {
                return Ok(
                    json!({"error":variant("unavailable", json!("Helper output storage unavailable"))}),
                );
            }
        };
        let output = Arc::new(Output {
            channels: [allocation.tempfile()?, allocation.tempfile()?],
            state: Mutex::default(),
            changed: Notify::new(),
            _allocation: allocation,
        });
        let executable = Path::new("/usr/bin").join(name);
        if !executable.is_file() {
            return Ok(
                json!({"error":variant("unavailable", json!("Approved helper is not installed"))}),
            );
        }
        crate::records_and_archives::publication_boundary("acquisition-before-helper-launch");
        let (status, report) = UnixStream::pair()?;
        status.set_nonblocking(true)?;
        let mut status = tokio::net::UnixStream::from_std(status)?;
        let (mut child, info, ready) = match sandbox(
            &self.root,
            &executable,
            &args,
            self.placement.as_ref(),
            Some(report.as_fd()),
        ) {
            Ok(launched) => launched,
            Err(_) => return Ok(json!({"error":variant("failed", json!("Helper launch failed"))})),
        };
        drop(report);
        let launcher = child.id().ok_or(TeardownFailed)?;
        let namespace = match tokio::time::timeout(DRAIN_TIMEOUT, namespace_pidfd(info, launcher))
            .await
        {
            Ok(Ok(namespace)) => namespace,
            _ => {
                stop_launcher(&mut child).await?;
                return Ok(
                    json!({"error":variant("failed", json!("Helper namespace startup failed"))}),
                );
            }
        };
        drop(ready);
        if !matches!(
            tokio::time::timeout(DRAIN_TIMEOUT, status.read_u8()).await,
            Ok(Ok(STARTED))
        ) {
            stop_namespace(&namespace, &mut child).await?;
            return Ok(json!({"error":variant("failed", json!("Helper launch failed"))}));
        }
        let (cancel, signal) = watch::channel(false);
        let digest = Uuid::new_v4().simple().to_string();
        let capture = output.clone();
        let process = task::spawn(run(
            child, namespace, status, capture, signal, input, writer,
        ));
        self.live.insert(
            digest.clone(),
            Helper {
                output,
                cancel,
                process,
                delivered: [0; 2],
                activity: 0,
                ended: false,
            },
        );
        crate::records_and_archives::publication_boundary("acquisition-helper-started");
        Ok(json!({"ok":{"$resource":{"type":RESOURCE,"id":digest}}}))
    }

    pub(super) async fn close(&mut self) -> Result<()> {
        for helper in self.live.values() {
            helper.cancel();
        }
        let mut result = Ok(());
        for (_, mut helper) in self.live.drain() {
            if let Err(error) = helper.stop().await {
                result = Err(error);
            }
        }
        result
    }
}

impl Helper {
    fn cancel(&self) {
        let mut state = self.output.state.lock().expect("helper output state");
        if !state.determined {
            state.cancelled = true;
            self.cancel.send_replace(true);
        }
    }

    async fn stop(&mut self) -> Result<()> {
        self.cancel();
        (&mut self.process).await.map_err(|_| TeardownFailed)?
    }

    async fn next(&mut self, staging: &mut Staging, frame: usize) -> Result<Value> {
        {
            if self.ended {
                return Ok(json!("end"));
            }
            let output = &self.output;
            let (activity, sizes, terminal) = {
                let mut state = output.state.lock().expect("helper output state");
                let terminal = if self.activity == state.activity && self.delivered == state.sizes {
                    state.terminal.take()
                } else {
                    None
                };
                (state.activity, state.sizes, terminal)
            };
            let event = if activity != self.activity {
                self.activity = activity;
                variant("stdout-activity", json!(activity.to_string()))
            } else if let Some(channel) = (0..2).find(|&index| self.delivered[index] < sizes[index])
            {
                let position = self.delivered[channel];
                let count = (sizes[channel] - position).min((frame.saturating_sub(240) / 4) as u64)
                    as usize;
                if count == 0 {
                    return Err(Error::msg("Peer frame cannot accept helper output"));
                }
                let source = output.clone();
                let bytes = task::spawn_blocking(move || {
                    let mut bytes = vec![0; count];
                    source.channels[channel].read_exact_at(&mut bytes, position)?;
                    Ok::<_, std::io::Error>(bytes)
                })
                .await??;
                self.delivered[channel] += count as u64;
                variant(
                    "output",
                    json!({"channel": (["stdout","stderr"][channel]), "bytes":bytes}),
                )
            } else if let Some(terminal) = terminal {
                self.ended = true;
                let result = match terminal {
                    Terminal::Exited(code, writer) => {
                        let writer = match writer {
                            Some(writer) if writer.is_live().await => {
                                Some(staging.return_writer(writer))
                            }
                            _ => None,
                        };
                        variant("exited", json!({"code":code,"output":writer}))
                    }
                    Terminal::Cancelled => json!("cancelled"),
                    Terminal::TimedOut => json!("timed-out"),
                    Terminal::Failed(detail) => variant("failed", json!(detail)),
                };
                variant("terminal", result)
            } else {
                return Ok(json!("pending"));
            };
            Ok(variant("event", event))
        }
    }
}

async fn run(
    mut child: Child,
    namespace: tokio::io::unix::AsyncFd<std::os::fd::OwnedFd>,
    mut status: tokio::net::UnixStream,
    output: Arc<Output>,
    mut cancel: watch::Receiver<bool>,
    input: Option<Stream>,
    writer: Option<Box<Writer>>,
) -> Result<()> {
    let stdin = child.stdin.take().expect("helper stdin");
    let stdout = child.stdout.take().expect("helper stdout");
    let stderr = child.stderr.take().expect("helper stderr");
    let (failures, failure_signal) = watch::channel(false);
    let state = output.clone();
    let failure = failures.clone();
    #[cfg(feature = "custody-fault-injection")]
    let deadline = std::env::var("STASHD_TEST_HELPER_TIMEOUT_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map(Duration::from_millis)
        .unwrap_or(HELPER_TIMEOUT);
    #[cfg(not(feature = "custody-fault-injection"))]
    let deadline = HELPER_TIMEOUT;
    let mut stdout = task::spawn(async move {
        let result = drain(stdout, state, 0, writer).await;
        if result.is_err() {
            failure.send_replace(true);
        }
        result
    });
    let state = output.clone();
    let failure = failures.clone();
    let mut stderr = task::spawn(async move {
        let result = drain(stderr, state, 1, None).await;
        if result.is_err() {
            failure.send_replace(true);
        }
        result
    });
    let failure = failures.clone();
    let input = task::spawn(async move {
        if pipe_input(input, stdin).await.is_err() {
            failure.send_replace(true);
        }
    });
    let mut failure_signal = failure_signal;
    let mut exit_status = [0; 2];
    let mut terminal = tokio::select! {
        biased;
        exit = status.read_exact(&mut exit_status) => match (exit, exit_status) {
            (Ok(_), [EXITED, code]) => Terminal::Exited(i32::from(code), None),
            (Ok(_), [FAILED, 0]) => Terminal::Failed("Helper did not exit normally"),
            _ => Terminal::Failed("Helper supervisor did not report its exit"),
        },
        _ = cancel.wait_for(|cancelled| *cancelled) => Terminal::Cancelled,
        _ = failure_signal.wait_for(|failed| *failed) => Terminal::Failed("Helper stream failed"),
        _ = tokio::time::sleep(deadline) => Terminal::TimedOut,
    };
    {
        let mut state = output.state.lock().expect("helper output state");
        if state.cancelled {
            terminal = Terminal::Cancelled;
        }
        state.determined = true;
    }
    let stopped = stop_namespace(&namespace, &mut child).await;
    input.abort();
    let _ = input.await;
    let streams = tokio::time::timeout(DRAIN_TIMEOUT, async {
        tokio::join!(&mut stdout, &mut stderr)
    })
    .await;
    if streams.is_err() {
        stdout.abort();
        stderr.abort();
    }
    if let Terminal::Exited(code, _) = terminal {
        terminal = match streams {
            Ok((Ok(Ok(writer)), Ok(Ok(None)))) if stopped.is_ok() && !*failure_signal.borrow() => {
                Terminal::Exited(code, writer)
            }
            _ => Terminal::Failed("Helper output could not be completed"),
        };
    }
    output.state.lock().expect("helper output state").terminal = Some(terminal);
    output.changed.notify_one();
    stopped
}

async fn pipe_input(input: Option<Stream>, stdin: ChildStdin) -> std::io::Result<()> {
    if let Some(input) = input {
        input.pipe(stdin).await?;
    }
    Ok(())
}

async fn drain(
    mut reader: impl AsyncRead + Unpin,
    output: Arc<Output>,
    channel: usize,
    mut writer: Option<Box<Writer>>,
) -> Result<Option<Box<Writer>>> {
    let mut observed = 0;
    let mut buffer = vec![0; 65536];
    loop {
        let count = reader.read(&mut buffer).await?;
        if count == 0 {
            return Ok(writer);
        }
        if let Some(writer) = &mut writer {
            writer
                .append(&buffer[..count], true)
                .await
                .map_err(|_| Error::msg("Helper writer refused output"))?;
        } else {
            if observed + count as u64 > SPOOL_BYTES {
                return Err(Error::msg("Helper output spool exhausted"));
            }
            let spool = output.clone();
            let bytes = buffer[..count].to_vec();
            task::spawn_blocking(move || spool.channels[channel].write_all_at(&bytes, observed))
                .await??;
        }
        observed += count as u64;
        let mut state = output.state.lock().expect("helper output state");
        if writer.is_some() {
            state.activity = observed;
        } else {
            state.sizes[channel] = observed;
        }
        output.changed.notify_one();
    }
}

fn unknown() -> Error {
    Error::msg("Unknown or dropped helper process")
}

fn variant(tag: &str, value: Value) -> Value {
    json!({"tag":tag,"value":value})
}
