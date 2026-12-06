use std::fs::File;
use std::io::Read;
use std::net::{IpAddr, SocketAddr};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use laravel::config::Section;
use laravel::db::{excluded, expr};
use laravel::model::model;
use laravel::time::Timestamp;
use laravel::{Error, Result, task};
use laravel_postgres::{self as pg, Function, Insert, Update};
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderName, HeaderValue, RETRY_AFTER};
use reqwest::{Method, Url};
use rustix::fs::{CWD, Mode, OFlags, ResolveFlags, openat2};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::os::unix::fs::FileExt;
use std::sync::Arc;

use super::packages::Input;
use super::rpc::{RUNTIME_MOUNTS, record};
use crate::records_and_archives::custody::{MAXIMUM_CAPTURE_BYTES, StagingAllocation};

const MAX_POLICY_BYTES: u64 = 64 * 1024;
const TRANSFER_BUDGET: u64 = 16 * 1024 * 1024;

#[derive(Clone, Section)]
pub(super) struct HttpConfig {
    #[env("STASHD_PLUGIN_HTTP_GRANTS")]
    root: Option<PathBuf>,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Policy {
    origin: Origin,
    address: IpAddr,
    ca_pem: Option<String>,
    credential: Option<Binding>,
    #[serde(default)]
    maximum_transfer_bytes: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Serialize, Hash, PartialEq, Eq, laravel::Newtype)]
#[serde(transparent)]
struct Origin(String);

impl std::fmt::Display for Origin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

#[model(table = "provider_cooldowns")]
struct ProviderCooldown {
    #[key]
    origin: Origin,
    blocked_until: Timestamp,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Binding {
    slot: String,
    id: String,
}

pub(super) struct Http {
    directory: PathBuf,
    policy: Policy,
    origin: Url,
    remaining: u64,
    progressive: bool,
    pub managed: bool,
    pub blocked_until: Option<i64>,
}

pub(super) struct Request {
    method: Method,
    url: String,
    headers: HeaderMap,
    credential: Option<String>,
    forbidden: bool,
}

impl Request {
    pub fn parse(request: &serde_json::Map<String, Value>) -> Result<Self> {
        let method = Method::from_bytes(text(&request["method"])?.as_bytes())
            .map_err(|_| Error::msg("Invalid HTTP method token"))?;
        let url = text(&request["url"])?.to_owned();
        let credential = if request["credential"].is_null() {
            None
        } else {
            Some(text(&record(&request["credential"], &["id"])?["id"])?.to_owned())
        };
        let mut headers = HeaderMap::new();
        let mut forbidden = method.as_str().eq_ignore_ascii_case("CONNECT");
        for value in request["headers"]
            .as_array()
            .ok_or_else(|| Error::msg("Expected HTTP header list"))?
        {
            let entry = record(value, &["name", "value"])?;
            let name = HeaderName::from_bytes(text(&entry["name"])?.as_bytes())?;
            let value = HeaderValue::from_str(text(&entry["value"])?)?;
            forbidden |= matches!(
                name.as_str(),
                "host"
                    | "authorization"
                    | "cookie"
                    | "content-length"
                    | "transfer-encoding"
                    | "connection"
                    | "keep-alive"
                    | "upgrade"
                    | "trailer"
                    | "te"
                    | "expect"
            ) || name.as_str().starts_with("proxy-");
            headers.try_append(name, value)?;
        }
        Ok(Self {
            method,
            url,
            headers,
            credential,
            forbidden,
        })
    }
}

pub(super) struct Received {
    pub status: u16,
    pub headers: Vec<Value>,
    pub file: File,
    pub size: u64,
    pub allocation: Option<Arc<StagingAllocation>>,
}

impl HttpConfig {
    pub fn grant(&self, input: &Input, revision: &str, component: &str) -> Result<Option<Http>> {
        let directory = self
            .root
            .as_deref()
            .map(|root| {
                if !root.is_absolute() {
                    return Err(Error::msg("Plugin HTTP grants directory must be absolute"));
                }
                let checked = root.canonicalize()?;
                if RUNTIME_MOUNTS
                    .iter()
                    .any(|mount| checked.starts_with(mount))
                    || checked.starts_with(&input.root)
                    || input.root.starts_with(&checked)
                {
                    return Err(Error::msg(
                        "Plugin HTTP grants directory overlaps sandbox files",
                    ));
                }
                let metadata = checked.metadata()?;
                // SAFETY: geteuid has no arguments and does not access Rust memory.
                if !metadata.is_dir()
                    || metadata.mode() & 0o077 != 0
                    || metadata.uid() != unsafe { libc::geteuid() }
                {
                    return Err(Error::msg(
                        "Plugin HTTP grants directory must be private to the Core service account",
                    ));
                }
                Ok(root.join(revision).join(component))
            })
            .transpose()?;
        let policy = directory.as_deref().map(read_policy).transpose()?.flatten();
        let binding = policy
            .as_ref()
            .and_then(|policy| policy.credential.as_ref());
        if binding.is_some_and(|binding| {
            binding.id.is_empty() || !input.credential_slots.contains_key(&binding.slot)
        }) {
            return Err(Error::msg(
                "HTTP credential must bind an exact declared component slot",
            ));
        }
        if input.credential_slots.iter().any(|(slot, declaration)| {
            declaration.required && binding.is_none_or(|binding| binding.slot != *slot)
        }) {
            return Err(Error::msg("Required Input credential binding is missing"));
        }
        let Some((directory, policy)) = directory.zip(policy) else {
            return Ok(None);
        };
        let origin =
            Url::parse(&policy.origin.0).map_err(|_| Error::msg("Invalid HTTP grant origin"))?;
        let permitted = match origin.scheme() {
            "https" => true,
            "http" => {
                policy.address.is_loopback()
                    && policy.credential.is_none()
                    && policy.ca_pem.is_none()
            }
            _ => false,
        };
        // Require a DNS authority so reqwest must use the configured resolution.
        if !permitted
            || origin.domain().is_none()
            || origin.origin().ascii_serialization() != policy.origin.0
        {
            return Err(Error::msg(
                "Use a canonical HTTPS origin with a DNS name, or anonymous loopback HTTP",
            ));
        }
        let remaining = match policy.maximum_transfer_bytes {
            None => TRANSFER_BUDGET,
            Some(limit) if input.progressive && (1..=MAXIMUM_CAPTURE_BYTES).contains(&limit) => {
                limit
            }
            Some(_) => {
                return Err(Error::msg(
                    "HTTP transfer allowance requires a bounded v0.20 grant",
                ));
            }
        };
        Ok(Some(Http {
            directory,
            policy,
            origin,
            remaining,
            progressive: input.progressive,
            managed: false,
            blocked_until: None,
        }))
    }
}

impl Http {
    pub fn credentials(&self) -> Value {
        self.policy.credential.as_ref().map_or_else(
            || json!([]),
            |binding| json!([{"name":binding.slot,"reference":{"id":binding.id}}]),
        )
    }

    pub fn charge(&mut self, size: u64) -> bool {
        self.remaining.checked_sub(size).is_some_and(|remaining| {
            self.remaining = remaining;
            true
        })
    }

    pub async fn check_cooldown(&self) -> Result<Option<i64>> {
        let query = ProviderCooldown::query()
            .filter(ProviderCooldown::origin.eq(&self.policy.origin))
            .filter(ProviderCooldown::blocked_until.expr().gt(pg::clock()))
            .select_column(pg::epoch_milliseconds_ceil(
                ProviderCooldown::blocked_until,
            )?);
        pg::compile(&query)?.query()?.scalar().await
    }

    async fn record_cooldown(&self, seconds: i64) -> Result<Option<i64>> {
        Insert::new()
            .value(ProviderCooldown::origin, &self.policy.origin)
            .expression(
                ProviderCooldown::blocked_until,
                pg::clock() + expr(seconds) * pg::second(),
            )
            .conflict_update(
                &[ProviderCooldown::origin.name()],
                None,
                Update::new().expression(
                    ProviderCooldown::blocked_until,
                    pg::call(
                        Function::Greatest,
                        (
                            ProviderCooldown::blocked_until,
                            excluded(ProviderCooldown::blocked_until.name()),
                        ),
                    )?,
                ),
                [pg::epoch_milliseconds_ceil(
                    ProviderCooldown::blocked_until,
                )?],
            )?
            .query()?
            .scalar()
            .await
    }

    pub async fn request(
        &mut self,
        request: Request,
        body: Option<Vec<u8>>,
        allocate: Option<super::staging::Disk>,
    ) -> Result<Received, Value> {
        if allocate.is_none() {
            self.remaining = self.remaining.min(TRANSFER_BUDGET);
        }
        let denied = || json!({"error":"denied"});
        let unavailable = || failure("unavailable", "HTTP transport unavailable");
        let credential = match request.credential.as_deref() {
            None => None,
            Some(id) => Some(
                self.policy
                    .credential
                    .as_ref()
                    .filter(|binding| id == binding.id)
                    .ok_or_else(denied)?,
            ),
        };
        let url = Url::parse(&request.url).map_err(|_| denied())?;
        if request.forbidden
            || url.scheme() != self.origin.scheme()
            || url.origin() != self.origin.origin()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
        {
            return Err(denied());
        }
        let directory = self.directory.clone();
        let slot = credential.map(|binding| binding.slot.clone());
        let check = task::spawn_blocking(move || {
            let policy = read_policy(&directory)?;
            let token = slot
                .map(|slot| read_private(&directory.join(format!("{slot}.token")), 4096))
                .transpose()?;
            Ok::<_, Error>((policy, token))
        })
        .await;
        let (current, token) = match check {
            Ok(Ok(result)) => result,
            _ if credential.is_some() => return Err(json!({"error":"credential-unavailable"})),
            _ => return Err(denied()),
        };
        if current.as_ref() != Some(&self.policy) {
            return Err(denied());
        }
        let mut headers = request.headers;
        if let Some(token) = token {
            let token = token
                .as_deref()
                .and_then(|bytes| std::str::from_utf8(bytes).ok())
                .map(str::trim_end)
                .filter(|token| {
                    !token.is_empty() && token.bytes().all(|byte| byte.is_ascii_graphic())
                })
                .ok_or_else(|| json!({"error":"credential-unavailable"}))?;
            let mut header = HeaderValue::from_str(&format!("Bearer {token}"))
                .map_err(|_| json!({"error":"credential-unavailable"}))?;
            header.set_sensitive(true);
            headers.insert(AUTHORIZATION, header);
        }
        if self.managed {
            self.blocked_until = self.check_cooldown().await.map_err(|_| unavailable())?;
            if self.blocked_until.is_some() {
                return Err(json!({"error":"rate-limited"}));
            }
        }
        let host = self.origin.domain().expect("grant has DNS authority");
        let port = self
            .origin
            .port_or_known_default()
            .expect("grant has HTTP scheme");
        let mut client = reqwest::Client::builder()
            .tls_backend_rustls()
            .no_proxy()
            .http1_only()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .resolve(host, SocketAddr::new(self.policy.address, port))
            .timeout(Duration::from_secs(
                if self.progressive && allocate.is_some() {
                    1800
                } else {
                    10
                },
            ))
            .read_timeout(Duration::from_secs(10));
        if let Some(pem) = &self.policy.ca_pem {
            let ca = reqwest::Certificate::from_pem(pem.as_bytes()).map_err(|_| unavailable())?;
            client = client.tls_certs_only([ca]);
        }
        let mut outgoing = client
            .build()
            .map_err(|_| unavailable())?
            .request(request.method, url)
            .headers(headers);
        // shortcut: buffer bounded uploads and spool responses, use live streams for larger grants.
        if let Some(body) = body {
            outgoing = outgoing.body(body);
        }
        let mut response = outgoing.send().await.map_err(|_| unavailable())?;
        let status = response.status().as_u16();
        match status {
            401 | 403 if credential.is_some() => {
                return Err(json!({"error":"authentication-rejected"}));
            }
            429 => {
                if self.managed {
                    self.blocked_until = self
                        .record_cooldown(retry_delay(response.headers()))
                        .await
                        .map_err(|_| unavailable())?;
                }
                return Err(json!({"error":"rate-limited"}));
            }
            _ => {}
        }
        let headers = response
            .headers()
            .iter()
            .map(|(name, value)| {
                let value = std::str::from_utf8(value.as_bytes())
                    .map_err(|_| failure("failed", "Response header is not UTF-8"))?;
                Ok(json!({"name":name.as_str(),"value":value}))
            })
            .collect::<Result<Vec<_>, Value>>()?;
        let quota = || failure("body-failed", "HTTP transfer budget exhausted");
        if response
            .content_length()
            .is_some_and(|size| size > self.remaining)
        {
            return Err(quota());
        }
        let declared = response.content_length();
        let mut capacity = declared.unwrap_or(self.remaining.min(1024 * 1024));
        let (file, allocation) = task::spawn_blocking(move || {
            let allocation = allocate
                .map(|disk| disk.allocate(capacity))
                .transpose()?
                .map(Arc::new);
            let file = match &allocation {
                Some(allocation) => allocation.tempfile()?,
                None => tempfile::tempfile()?,
            };
            Ok::<_, Error>((Arc::new(file), allocation))
        })
        .await
        .map_err(|_| unavailable())?
        .map_err(|_| failure("body-failed", "HTTP response storage unavailable"))?;
        let mut size = 0;
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| failure("body-failed", "Response body interrupted"))?
        {
            let count = chunk.len() as u64;
            let remaining = self.remaining;
            if !self.charge(count) {
                self.remaining = 0;
                return Err(quota());
            }
            let output = file.clone();
            let disk = allocation.clone();
            let next = size + count;
            let grow = disk.is_some() && next > capacity;
            if grow {
                capacity = next.max(capacity.saturating_mul(2)).min(size + remaining);
            }
            task::spawn_blocking(move || {
                if let Some(disk) = &disk
                    && grow
                {
                    disk.resize(capacity)?;
                }
                output.write_all_at(&chunk, size)?;
                Ok::<_, Error>(())
            })
            .await
            .map_err(|_| unavailable())?
            .map_err(|_| failure("body-failed", "HTTP response storage unavailable"))?;
            size += count;
        }
        if let Some(disk) = allocation.clone() {
            task::spawn_blocking(move || disk.resize(size))
                .await
                .map_err(|_| unavailable())?
                .map_err(|_| unavailable())?;
        }
        Ok(Received {
            status,
            headers,
            file: Arc::into_inner(file).expect("response writer joined"),
            size,
            allocation,
        })
    }
}

fn retry_delay(headers: &HeaderMap) -> i64 {
    let delay = headers
        .get(RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| {
            if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) {
                return Some(value.parse::<u64>().unwrap_or(u64::MAX));
            }
            let date = httpdate::parse_http_date(value).ok()?;
            Some(
                date.duration_since(SystemTime::now())
                    .map_or(0, |duration| {
                        duration.as_secs() + u64::from(duration.subsec_nanos() > 0)
                    }),
            )
        });
    delay.unwrap_or(30).clamp(1, 86_400) as i64
}

fn read_policy(directory: &Path) -> Result<Option<Policy>> {
    read_private(&directory.join("http.json"), MAX_POLICY_BYTES)?
        .map(|bytes| {
            let value = crate::json::decode(&bytes)
                .map_err(|_| Error::msg("Invalid plugin HTTP policy JSON"))?;
            serde_json::from_value(value)
                .map_err(|_| Error::msg("Invalid plugin HTTP policy fields"))
        })
        .transpose()
}

fn read_private(path: &Path, limit: u64) -> Result<Option<Vec<u8>>> {
    let file = match openat2(
        CWD,
        path,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    ) {
        Ok(fd) => File::from(fd),
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let metadata = file.metadata()?;
    // SAFETY: geteuid has no arguments and does not access Rust memory.
    if !metadata.is_file()
        || metadata.mode() & 0o077 != 0
        || metadata.uid() != unsafe { libc::geteuid() }
    {
        return Err(Error::msg(
            "Plugin HTTP policy files must be private to the Core service account",
        ));
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(Error::msg("Plugin HTTP policy file exceeds its size limit"));
    }
    Ok(Some(bytes))
}

pub(super) fn text(value: &Value) -> Result<&str> {
    value
        .as_str()
        .ok_or_else(|| Error::msg("Expected WIT string"))
}

pub(super) fn failure(tag: &str, message: &str) -> Value {
    json!({"error":{"tag":tag,"value":message}})
}
