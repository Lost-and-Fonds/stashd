use std::fs::File;
use std::io::Read;
use std::net::{IpAddr, SocketAddr};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::helper_supervisor::{Environment, credential_name};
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
use sha2::{Digest, Sha256};
use stashd_protocol::input_world::{
    http_host::{HttpError, HttpHeader, HttpRequest},
    io_host::{CredentialBinding, CredentialReference, HelperError},
};
use std::os::unix::fs::FileExt;
use std::sync::Arc;

use super::packages::Input;
use super::rpc::RUNTIME_MOUNTS;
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
    complete_key: Option<DiscoveryKey>,
    helper_credential: Option<HelperBinding>,
    sparse_memory_filter: Option<FilterCommand>,
    #[serde(default)]
    maximum_transfer_bytes: Option<u64>,
    #[serde(default)]
    downloads: std::collections::BTreeMap<String, IpAddr>,
    #[serde(default)]
    helper_http: std::collections::BTreeSet<String>,
}

impl Policy {
    fn validate_downloads(&self, progressive: bool) -> Result<()> {
        if !self.helper_http.is_empty()
            && (!progressive || self.credential.is_some() || !self.origin.0.starts_with("https://"))
        {
            return Err(Error::msg(
                "Helper HTTP requires progressive HTTPS without a bearer binding",
            ));
        }
        if let Some(filter) = &self.sparse_memory_filter
            && (!self.helper_http.contains(&filter.program) || filter.args.is_empty())
        {
            return Err(Error::msg(
                "Sparse memory requires an exact HTTP helper command",
            ));
        }
        if let Some(binding) = &self.helper_credential
            && (!self.helper_http.contains(&binding.program)
                || !credential_name(&binding.environment)
                || binding.id.is_empty()
                || binding.args.is_empty())
        {
            return Err(Error::msg("Invalid helper credential grant"));
        }
        if self.downloads.is_empty() {
            return Ok(());
        }
        if !progressive
            || !self.origin.0.starts_with("https://")
            || self.credential.is_some()
            || self.downloads.len() > 16
            || self.downloads.keys().any(|key| {
                key == &self.origin.0
                    || key.contains('*')
                    || !Url::parse(key).is_ok_and(|url| {
                        url.scheme() == "https"
                            && url.domain().is_some()
                            && url.origin().ascii_serialization() == *key
                    })
            })
        {
            return Err(Error::msg(
                "Downloads require anonymous v0.20 and up to 16 distinct canonical HTTPS origins",
            ));
        }
        Ok(())
    }

    fn download_address(
        &self,
        url: &Url,
        request: &Request,
        acquisition: bool,
        body: bool,
    ) -> Result<IpAddr, HttpError> {
        // Additional origins are not general API endpoints. The sole helper
        // exception is a validated numeric byte range; no credential forwarding.
        if !acquisition
            || url.scheme() != "https"
            || request.method != Method::GET
            || request.credential.is_some()
            || request.session.is_some()
            || body
            || !(request.headers.is_empty() || request.single_helper_range())
        {
            return Err(HttpError::Denied);
        }
        self.downloads
            .get(&url.origin().ascii_serialization())
            .copied()
            .ok_or(HttpError::Denied)
    }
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

#[derive(Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct DiscoveryKey {
    binding: Binding,
    origin: Origin,
    address: IpAddr,
    header: String,
}

impl DiscoveryKey {
    fn validate(&self) -> Result<Url> {
        let url = Url::parse(&self.origin.0).map_err(|_| Error::msg("Invalid discovery origin"))?;
        if url.scheme() != "https"
            || url.domain().is_none()
            || self.origin.0.contains('*')
            || url.origin().ascii_serialization() != self.origin.0
            || self.binding.id.is_empty()
            || !self.header.starts_with("x-")
            || !self.header.ends_with("-key")
            || HeaderName::from_bytes(self.header.as_bytes()).is_err()
        {
            return Err(Error::msg(
                "Expected exact discovery HTTPS origin and X-…-Key header",
            ));
        }
        Ok(url)
    }
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct FilterCommand {
    program: String,
    args: Vec<String>,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct HelperBinding {
    slot: String,
    id: String,
    program: String,
    args: Vec<String>,
    environment: String,
}

impl HelperBinding {
    fn matches(&self, program: &str, args: &[String], requested: &CredentialBinding) -> bool {
        self.program == program
            && self.args == args
            && self.environment == requested.name
            && self.id == requested.reference.id
    }

    fn read(directory: &Path, slot: &str) -> Option<String> {
        let bytes = read_private(&directory.join(format!("{slot}.helper")), 32768).ok()??;
        String::from_utf8(bytes)
            .ok()
            .filter(|v| !v.is_empty() && !v.contains('\0'))
    }
}

// Only the host can associate a request with the granted helper launch.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct SessionStamp([u8; 32]);

impl SessionStamp {
    pub(super) fn new(value: &str) -> Self {
        Self(Sha256::digest(value.as_bytes()).into())
    }
}

pub(super) type SharedHttp = Arc<tokio::sync::Mutex<Http>>;

pub(super) struct Http {
    directory: PathBuf,
    policy: Policy,
    origin: Url,
    remaining: u64,
    progressive: bool,
    keyed_discovery: bool,
    key_stamp: Option<SessionStamp>,
    pub managed: bool,
    pub blocked_until: Option<i64>,
}

pub(super) struct Request {
    method: Method,
    url: String,
    headers: HeaderMap,
    credential: Option<String>,
    forbidden: bool,
    helper: bool,
    session: Option<SessionStamp>,
}

impl Request {
    pub(super) fn from_helper(request: HttpRequest, session: Option<SessionStamp>) -> Result<Self> {
        let mut parsed = Self::parse_with_session(request, session)?;
        parsed.helper = true;
        Ok(parsed)
    }

    fn single_helper_range(&self) -> bool {
        self.helper
            && self.headers.len() == 1
            && self
                .headers
                .get("range")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("bytes="))
                .and_then(|v| v.split_once('-'))
                .is_some_and(|(a, b)| {
                    a.parse::<u64>().is_ok_and(|start| {
                        a == start.to_string()
                            && (b.is_empty()
                                || b.parse::<u64>()
                                    .is_ok_and(|end| end >= start && b == end.to_string()))
                    })
                })
    }
    pub fn parse(request: HttpRequest) -> Result<Self> {
        Self::parse_with_session(request, None)
    }

    fn parse_with_session(request: HttpRequest, session: Option<SessionStamp>) -> Result<Self> {
        let method = Method::from_bytes(request.method.as_bytes())
            .map_err(|_| Error::msg("Invalid HTTP method token"))?;
        let mut headers = HeaderMap::new();
        let mut forbidden = method.as_str().eq_ignore_ascii_case("CONNECT");
        for header in request.headers {
            let name = HeaderName::from_bytes(header.name.as_bytes())?;
            let mut value = HeaderValue::from_str(&header.value)?;
            if matches!(name.as_str(), "authorization" | "cookie") {
                forbidden |= session.is_none() || headers.contains_key(&name);
                value.set_sensitive(true);
            }
            forbidden |= matches!(
                name.as_str(),
                "host"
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
            url: request.url,
            headers,
            credential: request.credential.map(|reference| reference.id),
            forbidden,
            helper: false,
            session,
        })
    }
}

pub(super) struct Received {
    pub status: u16,
    pub headers: Vec<HttpHeader>,
    pub file: File,
    pub size: u64,
    pub allocation: Option<Arc<StagingAllocation>>,
}

impl HttpConfig {
    pub fn grant(
        &self,
        input: &Input,
        revision: &str,
        component: &str,
        complete: bool,
    ) -> Result<Option<Http>> {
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
        if let Some(helper) = policy.as_ref().and_then(|p| p.helper_credential.as_ref())
            && !input
                .credential_slots
                .get(&helper.slot)
                .is_some_and(|slot| !slot.required)
        {
            return Err(Error::msg(
                "Helper credential requires a declared optional slot",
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
        policy.validate_downloads(input.progressive)?;
        let mut key_stamp = None;
        let mut origin = origin;
        if let Some(key) = &policy.complete_key {
            if !input.progressive
                || policy.credential.is_some()
                || !input
                    .credential_slots
                    .get(&key.binding.slot)
                    .is_some_and(|s| !s.required)
                || policy
                    .helper_credential
                    .as_ref()
                    .is_some_and(|h| h.slot == key.binding.slot)
            {
                return Err(Error::msg(
                    "Expected distinct optional discovery key slot on v0.20 Input",
                ));
            }
            let api = key.validate()?;
            if complete {
                origin = api;
                key_stamp =
                    read_private(&directory.join(format!("{}.token", key.binding.slot)), 4096)
                        .ok()
                        .flatten()
                        .map(|bytes| SessionStamp(Sha256::digest(bytes).into()));
            }
        }
        let keyed_discovery = complete && policy.complete_key.is_some();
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
            keyed_discovery,
            key_stamp,
            managed: false,
            blocked_until: None,
        }))
    }
}

impl Http {
    pub(super) fn permits_helper(&self, name: &str) -> bool {
        self.policy.helper_http.contains(name)
    }

    pub(super) async fn filter_memory(
        &self,
        program: &str,
        args: &[String],
    ) -> Result<super::rpc::AddressSpace, HelperError> {
        use super::rpc::AddressSpace;
        if !self
            .policy
            .sparse_memory_filter
            .as_ref()
            .is_some_and(|filter| filter.program == program && filter.args == args)
        {
            return Ok(AddressSpace::Standard);
        }
        let directory = self.directory.clone();
        let current = task::spawn_blocking(move || read_policy(&directory)).await;
        if !matches!(current, Ok(Ok(Some(ref policy))) if policy == &self.policy) {
            return Err(HelperError::Denied);
        }
        Ok(AddressSpace::Sparse)
    }

    fn binding(&self) -> Option<&Binding> {
        if self.keyed_discovery {
            self.policy.complete_key.as_ref().map(|key| &key.binding)
        } else {
            self.policy.credential.as_ref()
        }
    }

    pub fn credentials(&self, acquisition: bool) -> Vec<CredentialBinding> {
        let binding = match (self.binding(), &self.policy.helper_credential) {
            (Some(b), _) => Some((&b.slot, &b.id)),
            (_, Some(b)) if acquisition => Some((&b.slot, &b.id)),
            _ => None,
        };
        binding
            .into_iter()
            .map(|(slot, id)| CredentialBinding {
                name: slot.clone(),
                reference: CredentialReference { id: id.clone() },
            })
            .collect()
    }

    pub(super) async fn helper_environment(
        &self,
        program: &str,
        args: &[String],
        requested: &CredentialBinding,
    ) -> Result<Environment, HelperError> {
        let binding = self
            .policy
            .helper_credential
            .as_ref()
            .filter(|binding| binding.matches(program, args, requested))
            .ok_or(HelperError::CredentialDenied)?;
        let directory = self.directory.clone();
        let slot = binding.slot.clone();
        let (policy, value) = task::spawn_blocking(move || {
            let policy = read_policy(&directory).ok().flatten();
            let value = HelperBinding::read(&directory, &slot);
            (policy, value)
        })
        .await
        .map_err(|_| HelperError::CredentialUnavailable)?;
        if policy.as_ref() != Some(&self.policy) {
            return Err(HelperError::CredentialDenied);
        }
        Ok(Environment {
            name: binding.environment.clone(),
            value: value.ok_or(HelperError::CredentialUnavailable)?,
        })
    }

    pub fn charge(&mut self, size: u64) -> bool {
        self.remaining.checked_sub(size).is_some_and(|remaining| {
            self.remaining = remaining;
            true
        })
    }

    pub async fn check_cooldown(&self) -> Result<Option<i64>> {
        Self::cooldown(&Origin(self.origin.origin().ascii_serialization())).await
    }

    async fn cooldown(origin: &Origin) -> Result<Option<i64>> {
        let query = ProviderCooldown::query()
            .filter(ProviderCooldown::origin.eq(origin))
            .filter(ProviderCooldown::blocked_until.expr().gt(pg::clock()))
            .select_column(pg::epoch_milliseconds_ceil(
                ProviderCooldown::blocked_until,
            )?);
        pg::compile(&query)?.query()?.scalar().await
    }

    async fn record_cooldown(origin: &Origin, seconds: i64) -> Result<Option<i64>> {
        Insert::new()
            .value(ProviderCooldown::origin, origin)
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
    ) -> Result<Received, HttpError> {
        use HttpError::*;
        if allocate.is_none() {
            self.remaining = self.remaining.min(TRANSFER_BUDGET);
        }
        let unavailable = || Unavailable("HTTP transport unavailable".into());
        let credential = match request.credential.as_deref() {
            None => None,
            Some(id) => Some(
                self.binding()
                    .filter(|binding| id == binding.id)
                    .ok_or(Denied)?,
            ),
        };
        let url = Url::parse(&request.url).map_err(|_| Denied)?;
        if request.forbidden
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
        {
            return Err(Denied);
        }
        let origin = Origin(url.origin().ascii_serialization());
        let api = self
            .policy
            .complete_key
            .as_ref()
            .filter(|_| self.keyed_discovery);
        let address = if let Some(key) = api {
            if origin != key.origin
                || credential.is_none()
                || request.method != Method::GET
                || body.is_some()
                || !request.headers.is_empty()
                || request.helper
            {
                return Err(Denied);
            }
            key.address
        } else if url.origin() == self.origin.origin() && url.scheme() == self.origin.scheme() {
            self.policy.address
        } else {
            self.policy
                .download_address(&url, &request, allocate.is_some(), body.is_some())?
        };
        let directory = self.directory.clone();
        let slot = credential.map(|binding| binding.slot.clone());
        let helper_slot = match request.session {
            Some(_) => Some(
                self.policy
                    .helper_credential
                    .as_ref()
                    .ok_or(Denied)?
                    .slot
                    .clone(),
            ),
            None => None,
        };
        let check = task::spawn_blocking(move || {
            let policy = read_policy(&directory)?;
            let stamp = helper_slot
                .and_then(|slot| HelperBinding::read(&directory, &slot))
                .as_deref()
                .map(SessionStamp::new);
            let token = slot
                .map(|slot| read_private(&directory.join(format!("{slot}.token")), 4096))
                .transpose()?;
            Ok::<_, Error>((policy, token, stamp))
        })
        .await;
        let (current, token, stamp) = match check {
            Ok(Ok(result)) => result,
            _ if credential.is_some() => return Err(CredentialUnavailable),
            _ => return Err(Denied),
        };
        if current.as_ref() != Some(&self.policy) {
            return Err(Denied);
        }
        if stamp != request.session {
            return Err(CredentialUnavailable);
        }
        let mut headers = request.headers;
        if let Some(token) = token {
            if api.is_some()
                && (self.key_stamp.is_none()
                    || self.key_stamp
                        != token
                            .as_ref()
                            .map(|bytes| SessionStamp(Sha256::digest(bytes).into())))
            {
                return Err(CredentialUnavailable);
            }
            let token = token
                .as_deref()
                .and_then(|bytes| std::str::from_utf8(bytes).ok())
                .map(str::trim_end)
                .filter(|token| {
                    !token.is_empty() && token.bytes().all(|byte| byte.is_ascii_graphic())
                })
                .ok_or(CredentialUnavailable)?;
            let (name, value) = match api {
                Some(key) => (
                    HeaderName::from_bytes(key.header.as_bytes()).map_err(|_| Denied)?,
                    token.to_owned(),
                ),
                None => (AUTHORIZATION, format!("Bearer {token}")),
            };
            let mut header = HeaderValue::from_str(&value).map_err(|_| CredentialUnavailable)?;
            header.set_sensitive(true);
            headers.insert(name, header);
        }
        if self.managed {
            self.blocked_until = Self::cooldown(&origin).await.map_err(|_| unavailable())?;
            if self.blocked_until.is_some() {
                return Err(RateLimited);
            }
        }
        let host = url.domain().ok_or(Denied)?;
        let port = url.port_or_known_default().ok_or(Denied)?;
        let mut client = reqwest::Client::builder()
            .tls_backend_rustls()
            .no_proxy()
            .http1_only()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .resolve(host, SocketAddr::new(address, port))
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
            401 | 403 if request.credential.is_some() => {
                return Err(AuthenticationRejected);
            }
            429 => {
                if self.managed {
                    self.blocked_until =
                        Self::record_cooldown(&origin, retry_delay(response.headers()))
                            .await
                            .map_err(|_| unavailable())?;
                }
                return Err(RateLimited);
            }
            _ => {}
        }
        let headers = response
            .headers()
            .iter()
            .map(|(name, value)| {
                let value = std::str::from_utf8(value.as_bytes())
                    .map_err(|_| Failed("Response header is not UTF-8".into()))?;
                Ok(HttpHeader {
                    name: name.as_str().into(),
                    value: value.into(),
                })
            })
            .collect::<Result<Vec<_>, HttpError>>()?;
        let quota = || BodyFailed("HTTP transfer budget exhausted".into());
        let storage = || BodyFailed("HTTP response storage unavailable".into());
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
        .map_err(|_| storage())?;
        let mut size = 0;
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| BodyFailed("Response body interrupted".into()))?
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
            .map_err(|_| storage())?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helper_http_requires_progressive_https_without_bearer() {
        let mut policy: Policy = serde_json::from_str(
            r#"{
            "origin":"https://example.org", "address":"192.0.2.1", "helper_http":["tool"]
        }"#,
        )
        .unwrap();
        assert!(policy.validate_downloads(true).is_ok());
        assert!(policy.validate_downloads(false).is_err());
        policy.credential = Some(Binding {
            slot: "session".into(),
            id: "token".into(),
        });
        assert!(policy.validate_downloads(true).is_err());
        policy.credential = None;
        policy.origin = Origin("http://example.org".into());
        assert!(policy.validate_downloads(true).is_err());
    }

    #[tokio::test]
    async fn discovery_keys_are_origin_scoped_and_rechecked_at_dispatch() {
        laravel::Application::configure()
            .create()
            .scope(check_discovery_key)
            .await;
    }

    async fn check_discovery_key() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let policy = dir.path().join("http.json");
        let key = dir.path().join("listing.token");
        let grant = r#"{
            "origin":"https://feed.example", "address":"192.0.2.1",
            "complete_key":{"origin":"https://api.example", "address":"192.0.2.2",
            "header":"x-service-key", "binding":{"slot":"listing","id":"opaque"}}
        }"#;
        fs::write(&policy, grant).unwrap();
        fs::write(&key, "rotated").unwrap();
        for file in [&policy, &key] {
            fs::set_permissions(file, fs::Permissions::from_mode(0o600)).unwrap();
        }
        let mut http = Http {
            directory: dir.path().to_owned(),
            policy: read_policy(dir.path()).unwrap().unwrap(),
            origin: Url::parse("https://api.example").unwrap(),
            remaining: 100,
            progressive: true,
            keyed_discovery: false,
            key_stamp: None,
            managed: false,
            blocked_until: None,
        };
        for (from, to) in [
            ("x-service-key", "authorization"),
            ("x-service-key", "x-forwarded-for"),
            ("https://api.example", "http://api.example"),
            ("api.example", "*.example"),
            ("api.example", "api.example/path"),
        ] {
            let invalid: Policy = serde_json::from_str(&grant.replace(from, to)).unwrap();
            assert!(invalid.complete_key.unwrap().validate().is_err());
        }
        assert!(http.credentials(false).is_empty() && http.credentials(true).is_empty());
        let request = |url: &str, method: &str, id: &str| {
            Request::parse(HttpRequest {
                method: method.into(),
                url: url.into(),
                credential: Some(CredentialReference { id: id.into() }),
                headers: vec![],
                body: None,
            })
            .unwrap()
        };
        let api = "https://api.example/items";
        assert!(matches!(
            http.request(request(api, "GET", "opaque"), None, None)
                .await,
            Err(HttpError::Denied)
        ));
        http.keyed_discovery = true;
        http.key_stamp = Some(SessionStamp::new("original"));
        assert_eq!(http.credentials(false)[0].name, "listing");
        for denied in [
            request("https://feed.example", "GET", "opaque"),
            request(api, "POST", "opaque"),
            request(api, "GET", "wrong"),
        ] {
            assert!(matches!(
                http.request(denied, None, None).await,
                Err(HttpError::Denied)
            ));
        }
        assert!(matches!(
            http.request(request(api, "GET", "opaque"), None, None)
                .await,
            Err(HttpError::CredentialUnavailable)
        ));
        // A requested slot with a removed file yields Some(None) after
        // transpose, not the None used for an anonymous request.
        fs::remove_file(&key).unwrap();
        assert!(matches!(
            http.request(request(api, "GET", "opaque"), None, None)
                .await,
            Err(HttpError::CredentialUnavailable)
        ));
        fs::remove_file(policy).unwrap();
        assert!(matches!(
            http.request(request(api, "GET", "opaque"), None, None)
                .await,
            Err(HttpError::Denied)
        ));
    }

    #[tokio::test]
    async fn session_is_scoped_to_one_filter_and_rechecked_at_dispatch() {
        laravel::Application::configure()
            .create()
            .scope(check_session)
            .await;
    }

    async fn check_session() {
        use std::fs::{self, Permissions};
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let save = |name: &str, data: &str| {
            let path = directory.path().join(name);
            fs::write(&path, data).unwrap();
            fs::set_permissions(path, Permissions::from_mode(0o600)).unwrap();
        };
        let grant = r#"{
            "origin":"https://example.org", "address":"192.0.2.1", "helper_http":["tool"],
            "downloads":{"https://cdn.example":"192.0.2.2"},
            "sparse_memory_filter":{"program":"tool","args":["extract"]},
            "helper_credential":{"slot":"session", "id":"opaque", "program":"tool",
                "args":["extract"], "environment":"STASHD_CREDENTIAL_SESSION"}
        }"#;
        save("http.json", grant);
        let mut http = Http {
            directory: directory.path().to_owned(),
            policy: read_policy(directory.path()).unwrap().unwrap(),
            origin: Url::parse("https://example.org").unwrap(),
            remaining: 100,
            progressive: true,
            keyed_discovery: false,
            key_stamp: None,
            managed: false,
            blocked_until: None,
        };
        assert!(http.policy.validate_downloads(true).is_ok());
        for name in [
            "PATH",
            "LD_PRELOAD",
            "STASHD_HTTP_FD",
            "STASHD_CREDENTIAL_",
            "STASHD_CREDENTIAL_X=Y",
        ] {
            let policy: Policy =
                serde_json::from_str(&grant.replace("STASHD_CREDENTIAL_SESSION", name)).unwrap();
            assert!(policy.validate_downloads(true).is_err());
        }
        assert!(http.credentials(false).is_empty());
        let mut requested = http.credentials(true).pop().unwrap();
        assert_eq!(requested.name, "session");
        let args = [String::from("extract")];
        use crate::plugins::rpc::AddressSpace;
        assert!(matches!(
            http.filter_memory("tool", &args).await,
            Ok(AddressSpace::Sparse)
        ));
        for (program, argv) in [("tool", vec!["download".into()]), ("other", args.to_vec())] {
            assert!(matches!(
                http.filter_memory(program, &argv).await,
                Ok(AddressSpace::Standard)
            ));
        }
        let denied = |result| assert!(matches!(result, Err(HelperError::CredentialDenied)));
        denied(http.helper_environment("tool", &args, &requested).await);
        requested.name = "STASHD_CREDENTIAL_SESSION".into();
        denied(http.helper_environment("tool", &[], &requested).await);
        denied(http.helper_environment("other", &args, &requested).await);
        requested.reference.id = "other".into();
        denied(http.helper_environment("tool", &args, &requested).await);
        requested.reference.id = "opaque".into();
        assert!(matches!(
            http.helper_environment("tool", &args, &requested).await,
            Err(HelperError::CredentialUnavailable)
        ));
        save("session.helper", "fixture");
        let environment = http
            .helper_environment("tool", &args, &requested)
            .await
            .unwrap();
        assert_eq!(environment.value, "fixture");
        let stamp = Some(SessionStamp::new(&environment.value));
        let request = || HttpRequest {
            method: "GET".into(),
            url: "https://example.org/".into(),
            credential: None,
            body: None,
            headers: ["Cookie", "Authorization"]
                .map(|name| HttpHeader {
                    name: name.into(),
                    value: "value".into(),
                })
                .into(),
        };
        assert!(Request::parse(request()).unwrap().forbidden);
        assert!(Request::from_helper(request(), None).unwrap().forbidden);
        let authorized = Request::from_helper(request(), stamp).unwrap();
        assert!(
            !authorized.forbidden && authorized.headers.values().all(HeaderValue::is_sensitive)
        );
        let mut plain = request();
        plain.headers.clear();
        let cdn = Url::parse("https://cdn.example/file").unwrap();
        assert!(
            http.policy
                .download_address(
                    &cdn,
                    &Request::from_helper(plain, stamp).unwrap(),
                    true,
                    false
                )
                .is_err()
        );
        save("session.helper", "rotated");
        assert!(matches!(
            http.request(authorized, None, None).await,
            Err(HttpError::CredentialUnavailable)
        ));
        fs::remove_file(directory.path().join("http.json")).unwrap();
        assert!(matches!(
            http.filter_memory("tool", &args).await,
            Err(HelperError::Denied)
        ));
        denied(http.helper_environment("tool", &args, &requested).await);
    }

    #[test]
    fn secondary_grants_are_exact_anonymous_acquisition_gets() {
        let mut policy: Policy = serde_json::from_str(
            r#"{
            "origin":"https://publisher.example", "address":"192.0.2.1",
            "downloads":{"https://cdn.example":"192.0.2.2"}
        }"#,
        )
        .unwrap();
        assert!(policy.validate_downloads(true).is_ok());
        assert!(policy.validate_downloads(false).is_err());
        let url = Url::parse("https://cdn.example/file?q=1").unwrap();
        let mut request = Request {
            method: Method::GET,
            url: url.to_string(),
            headers: HeaderMap::new(),
            credential: None,
            forbidden: false,
            helper: false,
            session: None,
        };
        let route = |u: &Url, req: &Request, acquiring, body| {
            policy.download_address(u, req, acquiring, body)
        };
        assert_eq!(
            route(&url, &request, true, false).unwrap().to_string(),
            "192.0.2.2"
        );
        for other in [
            "https://sub.cdn.example",
            "http://cdn.example",
            "https://cdn.example:8080",
        ] {
            assert_eq!(
                route(&Url::parse(other).unwrap(), &request, true, false),
                Err(HttpError::Denied)
            );
        }
        assert!(route(&url, &request, false, false).is_err());
        assert!(route(&url, &request, true, true).is_err());
        request.method = Method::POST;
        assert!(route(&url, &request, true, false).is_err());
        request.method = Method::GET;
        request.credential = Some("token".into());
        assert!(route(&url, &request, true, false).is_err());
        request.credential = None;
        request
            .headers
            .insert("x-header", HeaderValue::from_static("value"));
        assert!(route(&url, &request, true, false).is_err());
        request.headers.clear();
        request
            .headers
            .insert("range", HeaderValue::from_static("bytes=0-100"));
        assert!(route(&url, &request, true, false).is_err());
        request.helper = true;
        assert!(route(&url, &request, true, false).is_ok());
        request
            .headers
            .append("range", HeaderValue::from_static("bytes=101-"));
        assert!(route(&url, &request, true, false).is_err());
        for value in [
            "bytes=1-0",
            "bytes=0-1,2-3",
            "bytes=-",
            "bytes=+0-",
            "bytes=0-secret",
        ] {
            request
                .headers
                .insert("range", HeaderValue::from_static(value));
            assert!(route(&url, &request, true, false).is_err());
        }
        policy.credential = Some(Binding {
            slot: "session".into(),
            id: "id".into(),
        });
        assert!(policy.validate_downloads(true).is_err());
        policy.credential = None;
        for origin in [
            "http://cdn.example",
            "https://*.example",
            "https://192.0.2.3",
            "https://publisher.example",
            "https://cdn.example/path",
        ] {
            policy.downloads = [(origin.to_owned(), policy.address)].into();
            assert!(policy.validate_downloads(true).is_err());
        }
    }
}
