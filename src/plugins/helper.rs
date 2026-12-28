use std::collections::HashMap;
use std::fs::File;
use std::os::fd::AsFd;
use std::os::unix::fs::FileExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use laravel::{Error, Result, config::Section, task};
use serde_json::value::{RawValue, to_raw_value};
use stashd_protocol::Method;
use stashd_protocol::input_world::io_host::{
    HelperError, HelperEvent, HelperExit, HelperOutput, HelperOutputStream, HelperPollResult,
    HelperPollState, HelperProcess, HelperProcessCancelParams, HelperProcessNextEventParams,
    HelperTerminal, StartHelperParams, StartHelperReply,
};
use stashd_protocol::rpc::{DecimalU64, Outcome, Payload};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin};
use tokio::sync::{Notify, watch};
use uuid::Uuid;

mod broker;
use super::http::{SessionStamp, SharedHttp};
use super::progressive::Session;
use super::rpc::{
    AddressSpace, TeardownFailed, namespace_pidfd, sandbox, stop_launcher, stop_namespace,
};
use super::staging::{Staging, Stream, TransferredWriter};
use crate::helper_supervisor::{EXITED, FAILED, STARTED};
use crate::records_and_archives::custody::StagingAllocation;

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
    http: Option<SharedHttp>,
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
    Exited(i32, Option<TransferredWriter>),
    Cancelled,
    TimedOut,
    Failed(&'static str),
}

impl Helpers {
    pub(super) fn new(root: PathBuf, http: Option<SharedHttp>, placement: Option<File>) -> Self {
        Self {
            root,
            http,
            placement,
            live: HashMap::new(),
        }
    }

    pub(super) fn handles(method: Method) -> bool {
        use Method::*;
        matches!(
            method,
            IoHostStartHelper | IoHostHelperProcessNextEvent | IoHostHelperProcessCancel
        )
    }

    pub(super) async fn drop_process(&mut self, id: &str) -> Result<()> {
        let helper = self.live.get_mut(id).ok_or_else(unknown)?;
        let stopped = helper.stop().await;
        self.live.remove(id);
        stopped
    }

    pub(super) async fn call(
        &mut self,
        session: &mut Session,
        method: Method,
        params: Payload<'_>,
        response_bytes: usize,
    ) -> Result<Box<RawValue>> {
        match method {
            Method::IoHostStartHelper => {
                session.require_live().await?;
                Ok(to_raw_value(&self.start(session, params.decode()?).await?)?)
            }
            Method::IoHostHelperProcessCancel => {
                let args: HelperProcessCancelParams = params.decode()?;
                self.live
                    .get(args.receiver.0.id())
                    .ok_or_else(unknown)?
                    .cancel();
                Ok(to_raw_value(&())?)
            }
            Method::IoHostHelperProcessNextEvent => Ok(to_raw_value(
                &self.poll(session, params.decode()?, response_bytes).await?,
            )?),
            _ => Err(Error::msg("Unknown helper callback")),
        }
    }

    async fn poll(
        &mut self,
        session: &mut Session,
        params: HelperProcessNextEventParams,
        response_bytes: usize,
    ) -> Result<HelperPollResult> {
        let helper = self
            .live
            .get_mut(params.receiver.0.id())
            .ok_or_else(unknown)?;
        let deadline = tokio::time::Instant::now()
            + Duration::from_millis(u64::from(params.wait_ms.min(1000)));
        loop {
            let cancelled = session.cancel_requested().await?;
            let state = helper.next(&mut session.staging, response_bytes).await?;
            let now = tokio::time::Instant::now();
            if cancelled || state != HelperPollState::Pending || now >= deadline {
                return Ok(HelperPollResult {
                    invocation_cancel_requested: cancelled,
                    state,
                });
            }
            let wake = deadline.min(now + Duration::from_millis(25));
            let _ = tokio::time::timeout_at(wake, helper.output.changed.notified()).await;
        }
    }

    async fn start(
        &mut self,
        session: &mut Session,
        params: StartHelperParams,
    ) -> Result<StartHelperReply> {
        let name = &params.name;
        let writer = params
            .output
            .map(|handle| session.staging.take_writer(handle))
            .transpose()?;
        let input = params
            .input
            .map(|handle| session.staging.take_stream(handle))
            .transpose()?;
        let config = laravel::config();
        let approved = config.section::<HelperConfig>();
        let requested = match params.credentials.as_slice() {
            [] => None,
            [binding] if writer.is_none() && self.http.is_some() => Some(binding),
            _ => return Ok(Outcome::Error(HelperError::CredentialDenied)),
        };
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
            return Ok(Outcome::Error(HelperError::Denied));
        }
        if input.as_ref().is_some_and(Stream::has_failed) {
            return Ok(Outcome::Error(HelperError::InputFailed(
                "Helper input unavailable".into(),
            )));
        }
        let writer = match writer {
            Some(None) => {
                return Ok(Outcome::Error(HelperError::Failed(
                    "Staged writer is closed".into(),
                )));
            }
            writer => writer.flatten(),
        };
        if let Some(writer) = &writer
            && !writer.is_live().await
        {
            return Ok(Outcome::Error(HelperError::Failed(
                "Staged writer reservation is closed".into(),
            )));
        }
        if self.live.len() >= MAX_HELPERS {
            return Ok(Outcome::Error(HelperError::Unavailable(
                "Helper resource limit reached".into(),
            )));
        }
        let allocation = match session
            .helper_storage(SPOOL_BYTES * if writer.is_some() { 1 } else { 2 })
            .await
        {
            Ok(allocation) => allocation,
            Err(_) => {
                return Ok(Outcome::Error(HelperError::Unavailable(
                    "Helper output storage unavailable".into(),
                )));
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
            return Ok(Outcome::Error(HelperError::Unavailable(
                "Approved helper is not installed".into(),
            )));
        }
        crate::records_and_archives::publication_boundary("acquisition-before-helper-launch");
        let (status, report) = UnixStream::pair()?;
        status.set_nonblocking(true)?;
        let mut status = tokio::net::UnixStream::from_std(status)?;
        let mut launch_data = Vec::new();
        let mut memory = AddressSpace::Standard;
        let (broker, endpoint) = if let (Some(http), Some(disk)) =
            (&self.http, &session.staging.disk)
            && {
                let grant = http.lock().await;
                grant.permits_helper(name)
            } {
            let grant = http.lock().await;
            if writer.is_none() {
                memory = match grant.filter_memory(name, &params.args).await {
                    Ok(profile) => profile,
                    Err(error) => return Ok(Outcome::Error(error)),
                };
            }
            let stamp = if let Some(binding) = requested {
                let environment = match grant.helper_environment(name, &params.args, binding).await
                {
                    Ok(value) => value,
                    Err(error) => return Ok(Outcome::Error(error)),
                };
                launch_data = serde_json::to_vec(&environment)?;
                if launch_data.len() >= 128 * 1024 {
                    return Ok(Outcome::Error(HelperError::CredentialUnavailable));
                }
                Some(SessionStamp::new(&environment.value))
            } else {
                None
            };
            let (service, endpoint) = broker::Broker::pair(http.clone(), disk.clone(), stamp)?;
            (Some(service), Some(endpoint))
        } else if requested.is_some() {
            return Ok(Outcome::Error(HelperError::CredentialDenied));
        } else {
            (None, None)
        };
        let (mut child, info, ready) = match sandbox(
            &self.root,
            &executable,
            &params.args,
            self.placement.as_ref(),
            Some(report.as_fd()),
            endpoint.as_ref().map(AsFd::as_fd),
            memory,
        ) {
            Ok(launched) => launched,
            Err(_) => {
                return Ok(Outcome::Error(HelperError::Failed(
                    "Helper launch failed".into(),
                )));
            }
        };
        drop(report);
        drop(endpoint);
        let launcher = child.id().ok_or(TeardownFailed)?;
        let namespace =
            match tokio::time::timeout(DRAIN_TIMEOUT, namespace_pidfd(info, launcher)).await {
                Ok(Ok(namespace)) => namespace,
                _ => {
                    stop_launcher(&mut child).await?;
                    return Ok(Outcome::Error(HelperError::Failed(
                        "Helper namespace startup failed".into(),
                    )));
                }
            };
        drop(ready);
        let handshake = async {
            status.write_all(&launch_data).await?;
            status.shutdown().await?;
            status.read_u8().await
        };
        if !matches!(
            tokio::time::timeout(DRAIN_TIMEOUT, handshake).await,
            Ok(Ok(STARTED))
        ) {
            stop_namespace(&namespace, &mut child).await?;
            return Ok(Outcome::Error(HelperError::Failed(
                "Helper launch failed".into(),
            )));
        }
        let (cancel, signal) = watch::channel(false);
        let digest = Uuid::new_v4().simple().to_string();
        let capture = output.clone();
        let process = task::spawn(run(
            child,
            namespace,
            status,
            capture,
            signal,
            (input, writer),
            broker,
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
        Ok(Outcome::Ok(
            HelperProcess::new(digest).expect("generated helper ID"),
        ))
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

    async fn next(&mut self, staging: &mut Staging, frame: usize) -> Result<HelperPollState> {
        {
            if self.ended {
                return Ok(HelperPollState::End);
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
                HelperEvent::StdoutActivity(DecimalU64(activity))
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
                HelperEvent::Output(HelperOutput {
                    channel: if channel == 0 {
                        HelperOutputStream::Stdout
                    } else {
                        HelperOutputStream::Stderr
                    },
                    bytes,
                })
            } else if let Some(terminal) = terminal {
                self.ended = true;
                let result = match terminal {
                    Terminal::Exited(code, writer) => {
                        let writer = match writer {
                            Some(writer) => staging.return_writer(writer).await,
                            None => None,
                        };
                        HelperTerminal::Exited(HelperExit {
                            code,
                            output: writer,
                        })
                    }
                    Terminal::Cancelled => HelperTerminal::Cancelled,
                    Terminal::TimedOut => HelperTerminal::TimedOut,
                    Terminal::Failed(detail) => HelperTerminal::Failed(detail.into()),
                };
                HelperEvent::Terminal(result)
            } else {
                return Ok(HelperPollState::Pending);
            };
            Ok(HelperPollState::Event(event))
        }
    }
}

async fn run(
    mut child: Child,
    namespace: tokio::io::unix::AsyncFd<std::os::fd::OwnedFd>,
    mut status: tokio::net::UnixStream,
    output: Arc<Output>,
    mut cancel: watch::Receiver<bool>,
    (input, writer): (Option<Stream>, Option<TransferredWriter>),
    broker: Option<broker::Broker>,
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
        let result = drain(stderr, state, 1, None).await.map(drop);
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
    let mut exit = tokio::select! {
        biased;
        exit = status.read_exact(&mut exit_status) => match (exit, exit_status) {
            (Ok(_), [EXITED, code]) => Ok(i32::from(code)),
            (Ok(_), [FAILED, 0]) => Err(Terminal::Failed("Helper did not exit normally")),
            _ => Err(Terminal::Failed("Helper supervisor did not report its exit")),
        },
        _ = cancel.wait_for(|cancelled| *cancelled) => Err(Terminal::Cancelled),
        _ = failure_signal.wait_for(|failed| *failed) => Err(Terminal::Failed("Helper stream failed")),
        _ = tokio::time::sleep(deadline) => Err(Terminal::TimedOut),
        _ = broker::serve(broker) => Err(Terminal::Failed("Helper HTTP channel failed")),
    };
    {
        let mut state = output.state.lock().expect("helper output state");
        if state.cancelled {
            exit = Err(Terminal::Cancelled);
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
    let terminal = match (exit, streams) {
        (Ok(code), Ok((Ok(Ok(writer)), Ok(Ok(())))))
            if stopped.is_ok() && !*failure_signal.borrow() =>
        {
            Terminal::Exited(code, writer)
        }
        (Ok(_), _) => Terminal::Failed("Helper output could not be completed"),
        (Err(terminal), _) => terminal,
    };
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
    mut writer: Option<TransferredWriter>,
) -> Result<Option<TransferredWriter>> {
    let mut observed = 0;
    let mut buffer = vec![0; 65536];
    loop {
        let count = reader.read(&mut buffer).await?;
        if count == 0 {
            return Ok(writer);
        }
        if let Some(writer) = &mut writer {
            writer.append(&buffer[..count]).await?;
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
