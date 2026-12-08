use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::Stdio;
use std::str::FromStr;
use std::time::Duration;

use laravel::{Error, Result, task};
use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use stashd_protocol::Method;
use stashd_protocol::rpc::{Frame, Payload};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, Interest, unix::AsyncFd};
use tokio::process::{Child, Command};
use tokio::signal::unix::{SignalKind, signal};
use uuid::Uuid;

use super::capacity::{Admission, CapacityConfig};
use super::helper::Helpers;
use super::http::{Http, HttpConfig};
use super::packages::Packages;
use super::progressive::Session as Progressive;
use super::staging::{Adopted, Response, Staging};
use crate::json as strict_json;
use crate::operations::telemetry::{self, Activity, Disposition};

const HELLO_LIMIT: u32 = 4096;
const RECEIVE_LIMIT: u32 = 1_048_576;
const MAX_DIAGNOSTICS: usize = 100;
const NAMESPACE_TIMEOUT: Duration = Duration::from_secs(2);
pub(super) const RUNTIME_MOUNTS: [&str; 4] = ["/usr", "/bin", "/lib", "/lib64"];

#[derive(Debug)]
pub(crate) struct TeardownFailed;

impl std::fmt::Display for TeardownFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Plugin namespace exit could not be confirmed")
    }
}

impl std::error::Error for TeardownFailed {}

#[derive(Debug)]
pub(crate) struct ProviderWait(pub i64);

impl std::fmt::Display for ProviderWait {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Waiting for HTTP provider")
    }
}

impl std::error::Error for ProviderWait {}

pub(crate) trait CommitDiscovery {
    fn commit(
        &mut self,
        batch: Value,
        payload: Payload<'_>,
    ) -> impl Future<Output = Result<Value>> + Send;
}

impl CommitDiscovery for () {
    async fn commit(&mut self, _: Value, _: Payload<'_>) -> Result<Value> {
        Err(Error::msg("Discovery requires an active Run"))
    }
}

enum Services<'a, C> {
    None,
    Discovery(C),
    Staging(&'a mut Staging),
    Progressive(Box<Progressive>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum InputMethod {
    CanResolve,
    Resolve,
    Discover,
    Acquire,
}

impl FromStr for InputMethod {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "can-resolve" => Ok(Self::CanResolve),
            "resolve" => Ok(Self::Resolve),
            _ => Err(Error::msg("Expected can-resolve or resolve")),
        }
    }
}

pub(crate) async fn run_input(
    packages: Packages,
    plugin: String,
    revision: String,
    component: String,
    method: InputMethod,
    reference: String,
    deadline: Duration,
) -> Result<Value> {
    let _host = laravel::config()
        .section::<crate::operations::host::HostConfig>()
        .lock(false)
        .await?;
    let source = json!({ "reference": reference, "values": [] });
    let args = match method {
        InputMethod::CanResolve => json!({"source": source}),
        InputMethod::Resolve => json!({"source": source, "credentials": []}),
        InputMethod::Discover | InputMethod::Acquire => {
            return Err(Error::msg("This call requires an active Assignment"));
        }
    };
    invoke(
        packages,
        (plugin, revision, component),
        method,
        args,
        deadline,
        Services::<()>::None,
        std::future::pending(),
    )
    .await
}

pub(crate) async fn invoke_acquire(
    packages: Packages,
    pin: (String, String, String),
    item: Value,
    deadline: Duration,
    stop: impl Future<Output = Result<()>> + Send,
) -> Result<(Value, Vec<Adopted>)> {
    let mut staging = Staging::default();
    let reply = invoke(
        packages,
        pin,
        InputMethod::Acquire,
        json!({"item":item,"options":{"options":[],"credentials":[]}}),
        deadline,
        Services::<()>::Staging(&mut staging),
        stop,
    )
    .await?;
    let artifacts = match reply["result"].get("ok") {
        Some(value) => staging.adopt(value)?,
        None => Vec::new(),
    };
    Ok((reply, artifacts))
}

pub(crate) async fn invoke_discovery(
    packages: Packages,
    pin: (String, String, String),
    params: Value,
    deadline: Duration,
    commit: impl CommitDiscovery + Send,
    stop: impl Future<Output = Result<()>> + Send,
) -> Result<Value> {
    invoke(
        packages,
        pin,
        InputMethod::Discover,
        params,
        deadline,
        Services::Discovery(commit),
        stop,
    )
    .await
}

pub(crate) async fn invoke_progressive(
    packages: Packages,
    pin: (String, String, String),
    item: Value,
    request: Value,
    session: Progressive,
    stop: impl Future<Output = Result<()>> + Send,
) -> Result<Value> {
    invoke(
        packages,
        pin,
        InputMethod::Acquire,
        json!({"item":item,"options":{"options":[],"credentials":[]},"request":request}),
        progressive_invocation_limit(),
        Services::<()>::Progressive(Box::new(session)),
        stop,
    )
    .await
}

fn progressive_invocation_limit() -> Duration {
    #[cfg(feature = "custody-fault-injection")]
    if let Some(seconds) = std::env::var("STASHD_TEST_PROGRESSIVE_TIMEOUT_SECS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|seconds| (1..=4500).contains(seconds))
    {
        return Duration::from_secs(seconds);
    }
    Duration::from_secs(1800)
}

async fn invoke(
    packages: Packages,
    (plugin, revision, component): (String, String, String),
    method: InputMethod,
    mut params: Value,
    deadline: Duration,
    services: Services<'_, impl CommitDiscovery + Send>,
    stop: impl Future<Output = Result<()>> + Send,
) -> Result<Value> {
    let maximum = match &services {
        Services::Progressive(_) => progressive_invocation_limit(),
        _ => Duration::from_secs(60),
    };
    if deadline.is_zero() || deadline > maximum {
        return Err(Error::msg(
            "Plugin timeout is outside the supported interval",
        ));
    }
    let selected = revision.clone();
    let selected_plugin = plugin.clone();
    let capacity = laravel::config().section::<CapacityConfig>().clone();
    let http_config = laravel::config().section::<HttpConfig>().clone();
    let (input, mut http) = task::spawn_blocking(move || {
        let input = packages.input(&selected_plugin, &selected, &component)?;
        let http = if method == InputMethod::CanResolve {
            None
        } else {
            http_config.grant(&input, &selected, &component)?
        };
        Ok::<_, Error>((input, http))
    })
    .await??;
    let progressive = input.progressive;
    if method == InputMethod::Acquire
        && progressive != matches!(&services, Services::Progressive(_))
    {
        return Err(Error::msg(
            "Acquisition adapter does not match the pinned plugin contract",
        ));
    }
    if method == InputMethod::Discover && progressive {
        params["request"]["maximum-expectation-changes-per-batch"] =
            json!(crate::records_and_archives::custody::progressive::MAX_CHANGES);
    }
    if let Some(http) = &mut http {
        http.managed = matches!(method, InputMethod::Discover | InputMethod::Acquire);
        if http.managed
            && let Some(until) = http.check_cooldown().await?
        {
            return Err(ProviderWait(until).into());
        }
        let bindings = http.credentials();
        match method {
            InputMethod::Acquire => params["options"]["credentials"] = bindings,
            _ => params["credentials"] = bindings,
        }
    }
    let mut admission = telemetry::measure(
        Activity::PluginAdmission,
        async {
            task::spawn_blocking(move || {
                capacity.reserve(&plugin, progressive && method == InputMethod::Discover)
            })
            .await?
        },
        |result| match result {
            Ok(Some(_)) => Disposition::Accepted,
            Ok(None) => Disposition::NotConfigured,
            Err(error)
                if error
                    .downcast_ref::<super::capacity::CapacityBusy>()
                    .is_some() =>
            {
                Disposition::Busy
            }
            Err(_) => Disposition::Failed,
        },
    )
    .await?;
    let mut console_signals = if matches!(method, InputMethod::CanResolve | InputMethod::Resolve) {
        Some((
            signal(SignalKind::terminate())?,
            signal(SignalKind::interrupt())?,
        ))
    } else {
        // The Operations worker drains its claimed Attempt at shutdown.
        None
    };
    let root = input.root;
    let exe = Path::new("/plugin").join(input.executable);
    let mut helpers = Helpers::new(
        root.clone(),
        admission
            .as_ref()
            .map(|admission| admission.placement.try_clone())
            .transpose()?,
    );
    let (mut child, info, ready) = sandbox(
        &root,
        &exe,
        &[],
        admission.as_ref().map(|a| &a.placement),
        None,
    )?;
    crate::operations::capacity::external_started();
    // The launcher is already a member of the reserved group by the time
    // spawn returns. Other processes can now count its physical reservation.
    let plugin_lock = admission
        .take()
        .map(|Admission { plugin_lock, .. }| plugin_lock);
    let launcher = child.id().ok_or_else(|| Error::from(TeardownFailed))?;
    let bootstrap =
        async { tokio::time::timeout(NAMESPACE_TIMEOUT, namespace_pidfd(info, launcher)).await? };
    let namespace = match bootstrap.await {
        Ok(namespace) => namespace,
        Err(error) => {
            tracing::warn!(%error, "Could not bind the plugin namespace pidfd");
            stop_launcher(&mut child).await?;
            return Err(TeardownFailed.into());
        }
    };
    // Bubblewrap will not start the untrusted executable until this gate
    // closes, by which time the trusted namespace PID is bound to a pidfd.
    drop(ready);
    let invocation = Uuid::new_v4().simple().to_string();
    let result = tokio::select! {
        response = tokio::time::timeout(deadline, exchange(&mut child, method, params, &invocation, services, http.as_mut(), &mut helpers)) => {
            response.map_err(|_| Error::msg("Plugin invocation timed out")).and_then(|value| value)
        }
        _ = async {
            if let Some((terminated, interrupted)) = &mut console_signals {
                tokio::select! { _ = terminated.recv() => {}, _ = interrupted.recv() => {} }
            } else {
                std::future::pending::<()>().await;
            }
        } => Err(Error::msg("Plugin invocation cancelled")),
        stopped = stop => stopped.and(Err(Error::msg("Plugin invocation authority revoked"))),
    };
    telemetry::measure(
        Activity::PluginTeardown,
        async {
            let drained = helpers.close().await;
            stop_namespace(&namespace, &mut child).await?;
            if let Some(group) = plugin_lock {
                task::spawn_blocking(move || wait_for_empty_cgroup(&group))
                    .await
                    .map_err(|_| TeardownFailed)??;
            }
            drained
        },
        |result| {
            if result.is_ok() {
                Disposition::Accepted
            } else {
                Disposition::Unconfirmed
            }
        },
    )
    .await?;
    crate::operations::capacity::external_finished();
    let result = result?;
    if result["error"]["tag"] == "rate-limited"
        && result["error"]["value"]["retryable"] == true
        && let Some(until) = http.and_then(|http| http.blocked_until)
    {
        return Err(ProviderWait(until).into());
    }
    Ok(json!({ "revision": revision, "invocation": invocation, "result": result }))
}

fn wait_for_empty_cgroup(group: &std::fs::File) -> Result<()> {
    let deadline = std::time::Instant::now() + NAMESPACE_TIMEOUT;
    if !super::capacity::populated(group).map_err(|error| {
        tracing::warn!(%error, "Could not confirm plugin cgroup drain");
        TeardownFailed
    })? {
        return Ok(());
    }
    // Namespace/launcher exit and cgroup accounting need not become visible
    // in the same kernel observation. Keep the group lock until both agree.
    tracing::debug!("Waiting for plugin cgroup to drain after namespace exit");
    loop {
        match super::capacity::populated(group) {
            Ok(false) => return Ok(()),
            Ok(true) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(true) => {
                tracing::warn!("Plugin cgroup remained populated after namespace exit");
                return Err(TeardownFailed.into());
            }
            Err(error) => {
                tracing::warn!(%error, "Could not confirm plugin cgroup drain");
                return Err(TeardownFailed.into());
            }
        }
    }
}

pub(super) async fn namespace_pidfd(
    info: tokio::net::UnixStream,
    launcher: u32,
) -> Result<AsyncFd<OwnedFd>> {
    #[derive(Deserialize)]
    struct Namespace {
        #[serde(rename = "child-pid")]
        pid: i32,
    }

    let mut bytes = Vec::new();
    info.take(u64::from(HELLO_LIMIT))
        .read_to_end(&mut bytes)
        .await?;
    let raw = serde_json::from_slice::<Namespace>(&bytes)?.pid;
    let pid = Pid::from_raw(raw)
        .filter(|_| raw > 1)
        .ok_or_else(|| Error::msg("Invalid sandbox namespace PID"))?;
    let fd = pidfd_open(pid, PidfdFlags::empty())?;
    let status = tokio::fs::read_to_string(format!("/proc/{raw}/status")).await?;
    if !status.lines().any(|line| {
        line.strip_prefix("PPid:")
            .and_then(|ppid| ppid.trim().parse::<u32>().ok())
            == Some(launcher)
    }) {
        return Err(Error::msg(
            "Sandbox namespace PID does not belong to the launcher",
        ));
    }
    // SAFETY: AsyncFd owns the pidfd exclusively until it is deregistered.
    Ok(
        unsafe { AsyncFd::register_with_interest(fd, Interest::READABLE) }
            .map_err(io::Error::from)?,
    )
}

pub(super) async fn stop_launcher(child: &mut Child) -> Result<()> {
    if child.try_wait().map_err(|_| TeardownFailed)?.is_none() {
        child.start_kill().map_err(|_| TeardownFailed)?;
        tokio::time::timeout(NAMESPACE_TIMEOUT, child.wait())
            .await
            .map_err(|_| TeardownFailed)?
            .map_err(|_| TeardownFailed)?;
    }
    Ok(())
}

pub(super) async fn stop_namespace(namespace: &AsyncFd<OwnedFd>, child: &mut Child) -> Result<()> {
    match pidfd_send_signal(namespace.get_ref(), Signal::KILL) {
        Ok(()) | Err(rustix::io::Errno::SRCH) => {}
        Err(error) => {
            tracing::warn!(%error, "Could not signal plugin namespace through pidfd");
            return Err(TeardownFailed.into());
        }
    }
    // The namespace init cannot exit until Linux has killed and reaped the
    // namespace descendants. A launcher exit alone is not this proof.
    drop(
        tokio::time::timeout(NAMESPACE_TIMEOUT, namespace.readable())
            .await
            .map_err(|_| {
                tracing::warn!("Plugin namespace pidfd did not report exit before its deadline");
                TeardownFailed
            })?
            .map_err(|error| {
                tracing::warn!(%error, "Could not observe plugin namespace pidfd");
                TeardownFailed
            })?,
    );
    tokio::time::timeout(NAMESPACE_TIMEOUT, child.wait())
        .await
        .map_err(|_| {
            tracing::warn!("Plugin launcher did not exit before its deadline");
            TeardownFailed
        })?
        .map_err(|error| {
            tracing::warn!(%error, "Could not reap plugin launcher");
            TeardownFailed
        })?;
    Ok(())
}

pub(super) fn sandbox(
    root: &Path,
    executable: &Path,
    arguments: &[String],
    placement: Option<&File>,
    helper_status: Option<BorrowedFd<'_>>,
) -> Result<(Child, tokio::net::UnixStream, UnixStream)> {
    let (reader, writer) = UnixStream::pair()?;
    reader.set_nonblocking(true)?;
    let info = tokio::net::UnixStream::from_std(reader)?;
    let info_fd = writer.as_raw_fd();
    let (gated, ready) = UnixStream::pair()?;
    let gate_fd = gated.as_raw_fd();
    let parent = std::process::id() as i32;
    let placement = placement.map(AsRawFd::as_raw_fd);
    let supervisor = helper_status
        .map(|_| File::open("/proc/self/exe"))
        .transpose()?;
    let supervisor_fd = supervisor.as_ref().map(AsRawFd::as_raw_fd);
    let helper_fd = helper_status.map(|fd| fd.as_raw_fd());
    let mut command = Command::new("/usr/bin/prlimit");
    command
        .args([
            "--as=536870912",
            "--cpu=60",
            "--fsize=16777216",
            "--nofile=64",
            "--core=0",
            "--",
            "/usr/bin/bwrap",
            "--unshare-all",
            "--unshare-user",
            "--disable-userns",
            "--cap-drop",
            "ALL",
            "--new-session",
            "--die-with-parent",
            "--clearenv",
        ])
        .arg("--info-fd")
        .arg(info_fd.to_string())
        .arg("--block-fd")
        .arg(gate_fd.to_string())
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(if helper_status.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .kill_on_drop(true);
    for path in RUNTIME_MOUNTS {
        if Path::new(path).is_dir() {
            command.args(["--ro-bind", path, path]);
        }
    }
    command
        .args([
            "--dev",
            "/dev",
            "--size",
            "16777216",
            "--tmpfs",
            "/tmp",
            "--ro-bind",
        ])
        .arg(root)
        .args([
            "/plugin",
            "--chdir",
            "/plugin",
            "--setenv",
            "PATH",
            "/usr/bin:/bin",
            "--setenv",
            "HOME",
            "/tmp",
            "--setenv",
            "PHP_INI_SCAN_DIR",
            "",
        ]);
    if let (Some(supervisor_fd), Some(helper_fd)) = (supervisor_fd, helper_fd) {
        use crate::helper_supervisor::{ENTRY, PATH};
        command
            .arg("--ro-bind-fd")
            .arg(supervisor_fd.to_string())
            .args([PATH, "--", PATH, ENTRY])
            .arg(helper_fd.to_string());
    } else {
        command.arg("--");
    }
    command.arg(executable).args(arguments);
    // SAFETY: only Linux syscalls and errno handling run after fork. Keep
    // the stdlib error pipe until exec; explicitly pass only sandbox FDs.
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            if libc::getppid() != parent {
                return Err(io::Error::from_raw_os_error(libc::ECHILD));
            }
            if let Some(fd) = placement
                && libc::write(fd, c"0\n".as_ptr().cast(), 2) != 2
            {
                return Err(io::Error::last_os_error());
            }
            if libc::syscall(
                libc::SYS_close_range,
                3_u32,
                u32::MAX,
                libc::CLOSE_RANGE_CLOEXEC,
            ) != 0
            {
                return Err(io::Error::last_os_error());
            }
            // Bubblewrap consumes the launch FDs and passes the status FD to the
            // trusted helper supervisor; it is closed before the tool execs.
            for fd in [Some(info_fd), Some(gate_fd), supervisor_fd, helper_fd]
                .into_iter()
                .flatten()
            {
                if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    let child = command.spawn()?;
    drop(writer);
    Ok((child, info, ready))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Hello {
    protocol: u32,
    kind: String,
    id: String,
    method: String,
    params: HelloParams,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
struct HelloParams {
    min: u32,
    max: u32,
    max_frame_bytes: u32,
}

async fn exchange(
    child: &mut Child,
    method: InputMethod,
    params: Value,
    invocation: &str,
    mut services: Services<'_, impl CommitDiscovery + Send>,
    mut http: Option<&mut Http>,
    helpers: &mut Helpers,
) -> Result<Value> {
    let mut send = child
        .stdin
        .take()
        .ok_or_else(|| Error::msg("Plugin stdin is unavailable"))?;
    let mut recv = child
        .stdout
        .take()
        .ok_or_else(|| Error::msg("Plugin stdout is unavailable"))?;
    let hello = strict_json::decode(&read_frame(&mut recv, HELLO_LIMIT).await?)?;
    if !hello.is_object() {
        return Err(Error::msg("RPC frame must be a JSON object"));
    }
    let hello: Hello = serde_json::from_value(hello)?;
    if hello.protocol != 1
        || hello.kind != "request"
        || hello.method != "hello"
        || hello.id.is_empty()
        || hello.params.min != 1
        || hello.params.max != 1
        || hello.params.max_frame_bytes < HELLO_LIMIT
    {
        return Err(Error::msg("Invalid RPC hello"));
    }
    write_frame(
        &mut send,
        HELLO_LIMIT,
        json!({
            "protocol": 1, "kind": "response", "id": hello.id,
            "result": {"protocol": 1, "min": 1, "max": 1, "max-frame-bytes": RECEIVE_LIMIT}
        }),
    )
    .await?;
    let limit = hello.params.max_frame_bytes;
    let name = match method {
        InputMethod::CanResolve => "stashd:plugin/input-plugin.can-resolve",
        InputMethod::Resolve => "stashd:plugin/input-plugin.resolve",
        InputMethod::Discover => "stashd:plugin/input-plugin.discover",
        InputMethod::Acquire => "stashd:plugin/input-plugin.acquire",
    };
    let request_id = "input";
    write_frame(
        &mut send,
        limit,
        json!({
            "protocol": 1, "kind": "request", "id": request_id, "invocation": invocation,
            "method": name, "params": params
        }),
    )
    .await?;
    let mut callbacks = HashSet::new();
    let mut diagnostics = 0;
    let mut io = Staging::default();
    loop {
        let frame = read_frame(&mut recv, RECEIVE_LIMIT).await?;
        match stashd_protocol::rpc::decode_frame(&frame)? {
            Frame::Response {
                id,
                invocation: peer,
                result,
            } => {
                validate_invocation(&peer, invocation)?;
                if id != request_id {
                    return Err(Error::msg("Unmatched RPC response"));
                }
                let result = strict_json::decode(result.as_bytes())?;
                validate_result(method, &result)?;
                return Ok(result);
            }
            Frame::Request {
                id,
                invocation: peer,
                method: capability,
                params,
            } => {
                validate_invocation(&peer, invocation)?;
                // These sequential calls can stream gigabytes. Their IDs only
                // correlate the current reply; resource handles carry authority.
                let streaming = matches!(&services, Services::Progressive(_))
                    && matches!(
                        capability.as_str(),
                        "stashd:plugin/io-host.staged-writer.write"
                            | "stashd:plugin/io-host.byte-stream.read"
                            | "stashd:plugin/io-host.helper-process.next-event"
                    );
                if id.is_empty()
                    || id == request_id
                    || !streaming
                        && (callbacks.len() >= 16_384
                            || !callbacks.insert(<[u8; 32]>::from(Sha256::digest(id.as_bytes()))))
                {
                    return Err(Error::msg("Unexpected or excessive RPC capability call"));
                }
                if method == InputMethod::Discover
                    && capability == Method::InputHostCommitDiscoveryBatch.as_str()
                {
                    let Services::Discovery(commit) = &mut services else {
                        return Err(Error::msg("Discovery requires an active Run"));
                    };
                    // Retain the observation writer's member ordering.
                    let mut args = strict_json::decode(params.as_bytes())?;
                    record(&args, &["batch"])?;
                    let result = commit.commit(args["batch"].take(), params).await?;
                    write_frame(&mut send, limit, callback(&id, invocation, result)).await?;
                    continue;
                }
                if capability == Method::InputHostUpdateExpectations.as_str()
                    && let Services::Progressive(session) = &mut services
                {
                    let result = session.update_expectations(params.decode()?).await?;
                    let reply = serde_json::to_vec(&callback(&id, invocation, result))?;
                    if reply.len() > limit as usize {
                        return Err(Error::msg(
                            "Acquisition response exceeds the negotiated frame",
                        ));
                    }
                    write_frame_bytes(&mut send, limit, &reply).await?;
                    continue;
                }
                let params = strict_json::decode(params.as_bytes())?;
                let result = match (method, capability.as_str()) {
                    (
                        InputMethod::Resolve | InputMethod::Discover | InputMethod::Acquire,
                        "stashd:plugin/logging-host.log",
                    ) if diagnostics < MAX_DIAGNOSTICS => {
                        if !record(&params, &["message"])?["message"].is_string() {
                            return Err(Error::msg("Invalid RPC diagnostic"));
                        }
                        diagnostics += 1;
                        tracing::info!(invocation, "External Input reported a diagnostic");
                        Value::Null
                    }
                    (
                        InputMethod::Discover | InputMethod::Acquire,
                        "stashd:plugin/progress-host.report-progress",
                    ) if diagnostics < MAX_DIAGNOSTICS => {
                        let progress = record(
                            &record(&params, &["progress"])?["progress"],
                            &["stage", "fraction"],
                        )?;
                        if !progress["stage"].is_string()
                            || !(progress["fraction"].is_null()
                                || progress["fraction"]
                                    .as_f64()
                                    .is_some_and(|value| (0.0..=1.0).contains(&value)))
                        {
                            return Err(Error::msg("Invalid Input discovery progress"));
                        }
                        diagnostics += 1;
                        Value::Null
                    }
                    (
                        InputMethod::Resolve | InputMethod::Discover | InputMethod::Acquire,
                        capability,
                    ) => {
                        let empty = callback(&id, invocation, json!({"ok":[]}));
                        let boundary = serde_json::to_vec(&empty)?.len();
                        // Each encoded u8 costs at most three digits and a comma.
                        let bytes_limit = (limit as usize).saturating_sub(boundary) / 4;
                        let staging = match &mut services {
                            Services::Staging(staging) => staging,
                            Services::Progressive(session) => {
                                if Helpers::handles(capability, &params) {
                                    let overhead = serde_json::to_vec(&callback(
                                        &id,
                                        invocation,
                                        Value::Null,
                                    ))?
                                    .len()
                                        - 4;
                                    let value = helpers
                                        .call(
                                            session,
                                            capability,
                                            params,
                                            (limit as usize).saturating_sub(overhead),
                                        )
                                        .await?;
                                    write_frame(&mut send, limit, callback(&id, invocation, value))
                                        .await?;
                                    continue;
                                }
                                if Progressive::handles(capability, &params) {
                                    let overhead = serde_json::to_vec(&callback(
                                        &id,
                                        invocation,
                                        Value::Null,
                                    ))?
                                    .len()
                                        - 4;
                                    let value = session
                                        .call(
                                            capability,
                                            params,
                                            (limit as usize).saturating_sub(overhead),
                                        )
                                        .await?;
                                    write_frame(&mut send, limit, callback(&id, invocation, value))
                                        .await?;
                                    continue;
                                }
                                if matches!(
                                    capability,
                                    "stashd:plugin/io-host.staged-writer.write"
                                        | "stashd:plugin/io-host.staged-writer.finish"
                                ) {
                                    session.require_live().await?;
                                }
                                &mut session.staging
                            }
                            _ => &mut io,
                        };
                        let result = staging
                            .call(capability, params, bytes_limit, http.as_deref_mut())
                            .await?;
                        match result {
                            Response::Json(value) => {
                                write_frame(&mut send, limit, callback(&id, invocation, value))
                                    .await?
                            }
                            Response::Bytes(bytes) => {
                                write_frame(
                                    &mut send,
                                    limit,
                                    callback(&id, invocation, BTreeMap::from([("ok", bytes)])),
                                )
                                .await?
                            }
                        }
                        continue;
                    }
                    _ => return Err(Error::msg("Unexpected or excessive RPC capability call")),
                };
                write_frame(&mut send, limit, callback(&id, invocation, result)).await?;
            }
        }
    }
}

#[derive(Serialize)]
struct Callback<'a, T> {
    protocol: u32,
    kind: &'static str,
    id: &'a str,
    invocation: &'a str,
    result: T,
}

fn callback<'a, T>(id: &'a str, invocation: &'a str, result: T) -> Callback<'a, T> {
    Callback {
        protocol: 1,
        kind: "response",
        id,
        invocation,
        result,
    }
}

fn validate_invocation(peer: &str, invocation: &str) -> Result<()> {
    if peer != invocation {
        return Err(Error::msg("Unexpected RPC invocation"));
    }
    Ok(())
}

fn validate_result(method: InputMethod, result: &Value) -> Result<()> {
    if method == InputMethod::CanResolve {
        return if result.is_boolean() {
            Ok(())
        } else {
            Err(Error::msg("Invalid Input probe result"))
        };
    }
    if result.get("error").is_some() {
        let error = &record(result, &["error"])?["error"];
        let variant = record(error, &["tag", "value"])?;
        let detail = record(&variant["value"], &["message", "retryable"])?;
        if !matches!(
            variant["tag"].as_str(),
            Some(
                "unsupported"
                    | "not-found"
                    | "credential-denied"
                    | "credential-unavailable"
                    | "authentication"
                    | "rate-limited"
                    | "unavailable"
                    | "invalid-data"
                    | "failed"
            )
        ) || !detail["message"].is_string()
            || !detail["retryable"].is_boolean()
        {
            return Err(Error::msg("Invalid Input lifecycle error"));
        }
        return Ok(());
    }
    if method == InputMethod::Acquire {
        record(result, &["ok"])?;
        return Ok(());
    }
    if method == InputMethod::Discover {
        return if record(result, &["ok"])?["ok"].is_null() {
            Ok(())
        } else {
            Err(Error::msg("Invalid discovery lifecycle success"))
        };
    }
    let input = record(
        &record(result, &["ok"])?["ok"],
        &[
            "id",
            "canonical-reference",
            "estimated-item-count",
            "size-bytes",
            "size-estimated",
            "metadata",
        ],
    )?;
    let count = &input["estimated-item-count"];
    let size = &input["size-bytes"];
    let estimated = &input["size-estimated"];
    if !input["id"].is_string()
        || !(input["canonical-reference"].is_null() || input["canonical-reference"].is_string())
        || !(count.is_null()
            || count
                .as_u64()
                .is_some_and(|value| u32::try_from(value).is_ok()))
        || !estimated.is_boolean()
        || !(size.as_str().is_some_and(canonical_u64)
            || (size.is_null() && estimated.as_bool() == Some(false)))
    {
        return Err(Error::msg("Invalid resolved Input"));
    }
    let metadata = input["metadata"]
        .as_array()
        .ok_or_else(|| Error::msg("Invalid resolved Input metadata"))?;
    for facet in metadata {
        let facet = record(facet, &["schema", "json"])?;
        if !facet["schema"]
            .as_str()
            .is_some_and(|schema| !schema.is_empty())
        {
            return Err(Error::msg("Invalid resolved Input metadata schema"));
        }
        let document = facet["json"]
            .as_str()
            .ok_or_else(|| Error::msg("Invalid resolved Input metadata document"))?;
        if !strict_json::decode(document.as_bytes())?.is_object() {
            return Err(Error::msg("Input metadata JSON must be an object"));
        }
    }
    Ok(())
}

pub(super) fn canonical_u64(value: &str) -> bool {
    (value == "0"
        || value
            .as_bytes()
            .first()
            .is_some_and(|byte| matches!(byte, b'1'..=b'9')))
        && value.parse::<u64>().is_ok()
}

pub(super) fn record<'a>(value: &'a Value, fields: &[&str]) -> Result<&'a Map<String, Value>> {
    value
        .as_object()
        .filter(|map| {
            map.len() == fields.len() && fields.iter().all(|field| map.contains_key(*field))
        })
        .ok_or_else(|| Error::msg("Unexpected RPC record fields"))
}

async fn read_frame(stream: &mut (impl AsyncRead + Unpin), limit: u32) -> Result<Vec<u8>> {
    let size = stream.read_u32().await?;
    if size == 0 || size > limit {
        return Err(Error::msg("RPC frame exceeds its limit or is empty"));
    }
    let mut bytes = vec![0; size as usize];
    stream.read_exact(&mut bytes).await?;
    Ok(bytes)
}

async fn write_frame(
    stream: &mut (impl AsyncWrite + Unpin),
    limit: u32,
    frame: impl Serialize,
) -> Result<()> {
    let bytes = serde_json::to_vec(&frame)?;
    write_frame_bytes(stream, limit, &bytes).await
}

async fn write_frame_bytes(
    stream: &mut (impl AsyncWrite + Unpin),
    limit: u32,
    bytes: &[u8],
) -> Result<()> {
    let length = u32::try_from(bytes.len())?;
    if length == 0 || length > limit {
        return Err(Error::msg("RPC frame exceeds peer limit"));
    }
    stream.write_u32(length).await?;
    stream.write_all(bytes).await?;
    Ok(())
}
