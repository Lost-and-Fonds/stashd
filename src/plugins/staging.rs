use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::sync::{Arc, Weak};

use laravel::{Error, Result, task};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::sync::{Mutex, OwnedMutexGuard};
use uuid::Uuid;

use super::discovery::{deficiencies, metadata};
use super::http::{self, Http};
use super::rpc::{canonical_u64, record};
use crate::records_and_archives::custody::{Client, Grant, ScopeId, StagingAllocation};

const AREA: &str = "stashd:plugin/io-host.staging-area";
const WRITER: &str = "stashd:plugin/io-host.staged-writer";
const STREAM: &str = "stashd:plugin/io-host.byte-stream";
const HTTP_CLIENT: &str = "stashd:plugin/http-host.http-client";
pub(super) const MAX_BYTES: u64 = 16 * 1024 * 1024;
const MAX_RESOURCES: usize = 64;

#[derive(Default)]
pub(crate) struct Staging {
    resources: HashMap<String, Resource>,
    finished: HashMap<String, Artifact>,
    written: Arc<Mutex<u64>>,
    allocation: Option<Arc<StagingAllocation>>,
    disk: Option<Disk>,
}

#[derive(Clone)]
pub(super) struct Disk {
    pub client: Arc<Client>,
    pub scope: ScopeId,
    pub grant: Grant,
}

impl Disk {
    pub(super) fn allocate(&self, bytes: u64) -> Result<StagingAllocation> {
        self.client.staging(self.scope, self.grant, bytes)
    }
}

enum Resource {
    Area,
    Writer(Option<Box<Writer>>),
    Stream(Stream),
    HttpClient,
}

pub(super) struct Writer {
    id: String,
    file: Arc<File>,
    allocation: Option<Arc<StagingAllocation>>,
    media: Value,
    metadata: Value,
    size: u64,
    binding: Option<WriterBinding>,
    temporary_bytes: Arc<Mutex<u64>>,
}

pub(super) struct WriterBinding {
    pub(super) id: String,
    pub(super) remaining: Weak<Mutex<Option<u64>>>,
    pub(super) exact: Option<u64>,
    pub(super) allocation: Arc<StagingAllocation>,
}

pub(super) struct Stream {
    file: Arc<File>,
    position: u64,
    remaining: u64,
    failed: bool,
    _allocation: Option<Arc<StagingAllocation>>,
}

struct Artifact {
    file: Arc<File>,
    receipt: Value,
    size: u64,
    reservation: Option<String>,
    allocation: Option<Arc<StagingAllocation>>,
}

pub(crate) struct Adopted {
    pub file: File,
    pub details: Value,
}

pub(super) enum Response {
    Json(Value),
    Bytes(Vec<u8>),
}

impl Staging {
    pub(super) fn progressive(allocation: StagingAllocation, disk: Disk) -> Self {
        Self {
            allocation: Some(Arc::new(allocation)),
            disk: Some(disk),
            ..Self::default()
        }
    }

    pub(super) async fn create_writer(
        &mut self,
        media: &Value,
        facets: &Value,
        binding: Option<WriterBinding>,
    ) -> Result<Option<Value>> {
        if !media.is_null() && !media.is_string() {
            return Err(Error::msg("Invalid staged media type"));
        }
        metadata(facets)?;
        if self.resources.len() >= MAX_RESOURCES || self.finished.len() >= MAX_RESOURCES {
            return Ok(None);
        }
        let allocation = binding
            .as_ref()
            .map(|binding| binding.allocation.clone())
            .or_else(|| self.allocation.clone());
        let storage = allocation.clone();
        let file = task::spawn_blocking(move || match storage {
            Some(allocation) => allocation.tempfile(),
            None => tempfile::tempfile(),
        })
        .await??;
        Ok(Some(self.allocate(
            WRITER,
            Resource::Writer(Some(Box::new(Writer {
                id: Uuid::new_v4().simple().to_string(),
                file: Arc::new(file),
                allocation,
                media: media.clone(),
                metadata: facets.clone(),
                size: 0,
                binding,
                temporary_bytes: self.written.clone(),
            }))),
        )))
    }

    pub(super) fn take_writer(&mut self, value: &Value) -> Result<Option<Box<Writer>>> {
        self.resource(value, WRITER)?;
        let (_, id) = handle(value)?;
        let Some(Resource::Writer(writer)) = self.resources.remove(id) else {
            unreachable!()
        };
        Ok(writer)
    }

    pub(super) fn return_writer(&mut self, writer: Box<Writer>) -> Value {
        // At most one owned writer returns per bounded helper resource.
        self.allocate(WRITER, Resource::Writer(Some(writer)))
    }

    pub(super) fn take_stream(&mut self, value: &Value) -> Result<Stream> {
        self.resource(value, STREAM)?;
        let (_, id) = handle(value)?;
        let Some(Resource::Stream(stream)) = self.resources.remove(id) else {
            unreachable!()
        };
        Ok(stream)
    }

    pub(super) fn checkpoint_file(
        &self,
        descriptor: &Value,
        reservation: &str,
    ) -> Result<(File, Arc<StagingAllocation>)> {
        let reference = validate_receipt(descriptor)?;
        let artifact = self
            .finished
            .get(reference)
            .filter(|artifact| {
                &artifact.receipt == descriptor
                    && artifact.reservation.as_deref() == Some(reservation)
            })
            .ok_or_else(|| {
                Error::msg("Checkpoint requires this reservation's exact staged descriptor")
            })?;
        Ok((
            artifact.file.try_clone()?,
            artifact.allocation.clone().expect("reservation allocation"),
        ))
    }

    fn allocate(&mut self, kind: &str, resource: Resource) -> Value {
        let id = match &resource {
            Resource::Writer(Some(writer)) => writer.id.clone(),
            _ => Uuid::new_v4().simple().to_string(),
        };
        self.resources.insert(id.clone(), resource);
        json!({"$resource":{"type":kind,"id":id}})
    }

    fn resource(&mut self, value: &Value, expected: &str) -> Result<&mut Resource> {
        let (kind, id) = handle(value)?;
        if kind != expected {
            return Err(Error::msg("Wrong staging resource type"));
        }
        self.resources
            .get_mut(id)
            .filter(|resource| resource.kind() == kind)
            .ok_or_else(|| Error::msg("Unknown or dropped staging resource"))
    }

    pub(super) async fn call(
        &mut self,
        method: &str,
        params: Value,
        bytes_limit: usize,
        http: Option<&mut Http>,
    ) -> Result<Response> {
        let result = match method {
            "stashd:plugin/http-host.open-http-client" => {
                record(&params, &[])?;
                if self.resources.len() >= MAX_RESOURCES {
                    return Err(Error::msg("Invocation resource limit exceeded"));
                }
                self.allocate(HTTP_CLIENT, Resource::HttpClient)
            }
            "stashd:plugin/http-host.http-client.request" => {
                self.http_request(params, http).await?
            }
            "stashd:plugin/input-host.open-credential" => {
                let reference = &record(&params, &["reference"])?["reference"];
                http::text(&record(reference, &["id"])?["id"])?;
                json!({"error":"denied"})
            }
            "stashd:plugin/io-host.open-staging-area" => {
                record(&params, &[])?;
                if self.resources.len() >= MAX_RESOURCES {
                    return Err(Error::msg("Invocation resource limit exceeded"));
                }
                self.allocate(AREA, Resource::Area)
            }
            "stashd:plugin/io-host.staging-area.create" => {
                let fields = record(&params, &["self", "media-type", "metadata"])?;
                self.resource(&fields["self"], AREA)?;
                match self
                    .create_writer(&fields["media-type"], &fields["metadata"], None)
                    .await
                {
                    Ok(Some(writer)) => json!({"ok":writer}),
                    Ok(None) => json!({"error":"denied"}),
                    Err(error) if error.downcast_ref::<std::io::Error>().is_some() => {
                        failed("Staging storage unavailable")
                    }
                    Err(error) => return Err(error),
                }
            }
            "stashd:plugin/io-host.staged-writer.write" => {
                let fields = record(&params, &["self", "bytes"])?;
                let bytes = fields["bytes"]
                    .as_array()
                    .ok_or_else(|| Error::msg("Expected a WIT byte list"))?
                    .iter()
                    .map(|byte| byte.as_u64().and_then(|number| u8::try_from(number).ok()))
                    .collect::<Option<Vec<_>>>()
                    .ok_or_else(|| Error::msg("Invalid WIT byte value"))?;
                let progressive = self.allocation.is_some();
                let Resource::Writer(writer) = self.resource(&fields["self"], WRITER)? else {
                    unreachable!()
                };
                let Some(mut opened) = writer.take() else {
                    return Ok(Response::Json(failed("Writer is closed")));
                };
                match opened.append(&bytes, progressive).await {
                    Ok(()) => {
                        *writer = Some(opened);
                        json!({"ok":null})
                    }
                    Err(AppendError::Denied) => json!({"error":"denied"}),
                    Err(AppendError::Io) => failed("Staging write failed"),
                }
            }
            "stashd:plugin/io-host.staged-writer.finish" => {
                let fields = record(&params, &["self"])?;
                let can_finish = self.finished.len() < MAX_RESOURCES;
                let Resource::Writer(writer) = self.resource(&fields["self"], WRITER)? else {
                    unreachable!()
                };
                let Some(opened) = writer.take() else {
                    return Ok(Response::Json(failed("Writer is closed")));
                };
                if !can_finish || !opened.is_live().await {
                    json!({"error":"denied"})
                } else {
                    let reference = Uuid::new_v4().simple().to_string();
                    let receipt = json!({"reference":reference,"media-type":opened.media,
                        "size-bytes":opened.size.to_string(),"metadata":opened.metadata});
                    self.finished.insert(
                        reference,
                        Artifact {
                            file: opened.file,
                            receipt: receipt.clone(),
                            size: opened.size,
                            reservation: opened.binding.as_ref().map(|binding| binding.id.clone()),
                            allocation: opened.allocation,
                        },
                    );
                    if self.allocation.is_some() {
                        crate::records_and_archives::publication_boundary(
                            "acquisition-writer-finished",
                        );
                    }
                    json!({"ok":receipt})
                }
            }
            "stashd:plugin/io-host.open-staged-artifact" => self.open(params)?,
            "stashd:plugin/io-host.byte-stream.read" => {
                let fields = record(&params, &["self"])?;
                let Resource::Stream(stream) = self.resource(&fields["self"], STREAM)? else {
                    unreachable!()
                };
                return stream.read(bytes_limit).await;
            }
            "stashd:plugin/rpc.resource-drop" => {
                let fields = record(&params, &["resource"])?;
                let (kind, id) = handle(&fields["resource"])?;
                self.resource(&fields["resource"], kind)?;
                self.resources.remove(id);
                Value::Null
            }
            _ => return Err(Error::msg("Capability is not granted to this invocation")),
        };
        Ok(Response::Json(result))
    }

    async fn http_request(&mut self, params: Value, http: Option<&mut Http>) -> Result<Value> {
        let fields = record(&params, &["self", "request"])?;
        self.resource(&fields["self"], HTTP_CLIENT)?;
        let request = record(
            &fields["request"],
            &["method", "url", "credential", "headers", "body"],
        )?;
        let outgoing = http::Request::parse(request)?;
        let body = if request["body"].is_null() {
            None
        } else {
            let body = &request["body"];
            self.resource(body, STREAM)?;
            let (_, id) = handle(body)?;
            let Some(Resource::Stream(stream)) = self.resources.remove(id) else {
                unreachable!()
            };
            Some(stream)
        };
        let Some(http) = http else {
            return Ok(json!({"error":"denied"}));
        };
        if self.resources.len() >= MAX_RESOURCES {
            return Ok(failed("Invocation resource limit exceeded"));
        }
        let body = match body {
            Some(stream) => {
                if stream.failed {
                    return Ok(http::failure("body-failed", "Request body unavailable"));
                }
                if stream.remaining > MAX_BYTES {
                    return Ok(http::failure(
                        "body-failed",
                        "HTTP upload exceeds the buffered upload allowance",
                    ));
                }
                if !http.charge(stream.remaining) {
                    return Ok(http::failure(
                        "body-failed",
                        "HTTP transfer budget exhausted",
                    ));
                }
                match task::spawn_blocking(move || {
                    let mut bytes = vec![0; stream.remaining as usize];
                    stream.file.read_exact_at(&mut bytes, stream.position)?;
                    Ok::<_, std::io::Error>(bytes)
                })
                .await?
                {
                    Ok(bytes) => Some(bytes),
                    Err(_) => return Ok(http::failure("body-failed", "Request body unavailable")),
                }
            }
            None => None,
        };
        let received = match http.request(outgoing, body, self.disk.clone()).await {
            Ok(received) => received,
            Err(error) => return Ok(error),
        };
        let body = self.allocate(
            STREAM,
            Resource::Stream(Stream {
                file: Arc::new(received.file),
                position: 0,
                remaining: received.size,
                failed: false,
                _allocation: received.allocation,
            }),
        );
        Ok(json!({"ok":{"status":received.status,"headers":received.headers,"body":body}}))
    }

    fn open(&mut self, params: Value) -> Result<Value> {
        let fields = record(&params, &["artifact", "offset", "length"])?;
        let receipt = &fields["artifact"];
        let reference = validate_receipt(receipt)?;
        let offset = size(&fields["offset"])?;
        let length = (!fields["length"].is_null())
            .then(|| size(&fields["length"]))
            .transpose()?;
        let Some(artifact) = self.finished.get(reference) else {
            return Ok(json!({"error":"missing"}));
        };
        if receipt != &artifact.receipt || offset > artifact.size {
            return Ok(json!({"error":"denied"}));
        }
        if self.resources.len() >= MAX_RESOURCES {
            return Ok(failed("Invocation resource limit exceeded"));
        }
        let remaining = artifact.size - offset;
        let stream = Stream {
            file: Arc::clone(&artifact.file),
            position: offset,
            remaining: remaining.min(length.unwrap_or(remaining)),
            failed: false,
            _allocation: artifact.allocation.clone(),
        };
        Ok(json!({"ok": self.allocate(STREAM, Resource::Stream(stream))}))
    }

    pub(crate) fn adopt(mut self, value: &Value) -> Result<Vec<Adopted>> {
        let artifact_list = record(value, &["artifacts", "outcome"])?["artifacts"]
            .as_array()
            .ok_or_else(|| Error::msg("Invalid acquisition artifact list"))?;
        let outcome = &value["outcome"];
        if outcome.as_str() != Some("complete") {
            let fields = record(outcome, &["tag", "value"])?;
            if fields["tag"].as_str() != Some("partial") {
                return Err(Error::msg("Invalid acquisition preservation outcome"));
            }
            deficiencies(&fields["value"])?;
        }
        let mut references = HashSet::new();
        for receipt in artifact_list {
            let reference = validate_receipt(receipt)?;
            if !references.insert(reference)
                || self
                    .finished
                    .get(reference)
                    .is_none_or(|artifact| &artifact.receipt != receipt)
            {
                return Err(Error::msg(
                    "Acquisition returned an invalid or duplicate staged receipt",
                ));
            }
        }
        self.resources.clear();
        artifact_list
            .iter()
            .map(|receipt| {
                let reference = validate_receipt(receipt)?;
                let mut artifact = self.finished.remove(reference).expect("validated receipt");
                artifact
                    .receipt
                    .as_object_mut()
                    .expect("receipt object")
                    .remove("reference");
                let file = Arc::into_inner(artifact.file).expect("invocation streams closed");
                Ok(Adopted {
                    file,
                    details: artifact.receipt,
                })
            })
            .collect()
    }
}

impl Resource {
    fn kind(&self) -> &'static str {
        match self {
            Self::Area => AREA,
            Self::Writer(_) => WRITER,
            Self::Stream(_) => STREAM,
            Self::HttpClient => HTTP_CLIENT,
        }
    }
}

pub(super) enum AppendError {
    Denied,
    Io,
}

enum Quota {
    Reserved(OwnedMutexGuard<Option<u64>>),
    Temporary(OwnedMutexGuard<u64>),
}

impl Writer {
    pub(super) async fn is_live(&self) -> bool {
        if let Some(binding) = &self.binding {
            return match binding.remaining.upgrade() {
                Some(budget) => budget.lock().await.is_some(),
                None => false,
            };
        }
        true
    }

    pub(super) async fn append(
        &mut self,
        bytes: &[u8],
        progressive: bool,
    ) -> std::result::Result<(), AppendError> {
        use crate::operations::telemetry::{self, AcquisitionPhase, AcquisitionProgress};
        let size = bytes.len() as u64;
        if progressive {
            telemetry::acquisition_progress(AcquisitionProgress::BytesReceived, size);
        }
        let quota = if let Some(binding) = &self.binding {
            let budget = binding.remaining.upgrade().ok_or(AppendError::Denied)?;
            let budget = budget.lock_owned().await;
            if budget.is_none_or(|available| size > available)
                || binding.exact.is_some_and(|exact| self.size + size > exact)
            {
                return Err(AppendError::Denied);
            }
            Quota::Reserved(budget)
        } else {
            let written = self.temporary_bytes.clone().lock_owned().await;
            if size > MAX_BYTES - *written {
                return Err(AppendError::Denied);
            }
            Quota::Temporary(written)
        };
        let file = self.file.clone();
        let charged = self.allocation.clone();
        let offset = self.size;
        let bytes = bytes.to_vec();
        // A cancelled RPC wait cannot release a charge while a file write is still running.
        task::spawn_blocking(move || {
            let _charged = charged;
            file.write_all_at(&bytes, offset)
                .map_err(|_| AppendError::Io)?;
            match quota {
                Quota::Reserved(mut available) => {
                    *available.as_mut().expect("live locked quota") -= size
                }
                Quota::Temporary(mut written) => *written += size,
            }
            Ok(())
        })
        .await
        .map_err(|_| AppendError::Io)??;
        self.size += size;
        telemetry::acquisition_bytes(AcquisitionPhase::ExternalStaging, size);
        Ok(())
    }
}

impl Stream {
    pub(super) fn has_failed(&self) -> bool {
        self.failed
    }

    pub(super) async fn pipe(
        mut self,
        mut output: tokio::process::ChildStdin,
    ) -> std::io::Result<()> {
        while self.remaining != 0 {
            let count = self.remaining.min(65536) as usize;
            let file = self.file.clone();
            let position = self.position;
            let bytes = task::spawn_blocking(move || {
                let mut bytes = vec![0; count];
                file.read_exact_at(&mut bytes, position)?;
                Ok::<_, std::io::Error>(bytes)
            })
            .await
            .map_err(std::io::Error::other)??;
            output.write_all(&bytes).await?;
            self.position += count as u64;
            self.remaining -= count as u64;
        }
        output.shutdown().await
    }
    async fn read(&mut self, limit: usize) -> Result<Response> {
        if self.failed {
            return Ok(Response::Json(failed("Staging read failed")));
        }
        if self.remaining == 0 {
            return Ok(Response::Json(json!({"ok":null})));
        }
        let file = Arc::clone(&self.file);
        let position = self.position;
        let count = self.remaining.min(limit as u64) as usize;
        if count == 0 {
            return Err(Error::msg("Peer frame cannot accept a stream byte"));
        }
        let chunk = task::spawn_blocking(move || {
            let mut bytes = vec![0; count];
            file.read_exact_at(&mut bytes, position)?;
            Ok::<_, std::io::Error>(bytes)
        })
        .await?;
        match chunk {
            Ok(chunk) => {
                self.position += count as u64;
                self.remaining -= count as u64;
                Ok(Response::Bytes(chunk))
            }
            Err(_) => {
                self.failed = true;
                Ok(Response::Json(failed("Staging read failed")))
            }
        }
    }
}

fn validate_receipt(value: &Value) -> Result<&str> {
    let fields = record(
        value,
        &["reference", "media-type", "size-bytes", "metadata"],
    )?;
    if !fields["media-type"].is_null() && !fields["media-type"].is_string() {
        return Err(Error::msg("Invalid staged media type"));
    }
    metadata(&fields["metadata"])?;
    size(&fields["size-bytes"])?;
    text(&fields["reference"])
}

pub(super) fn handle(value: &Value) -> Result<(&str, &str)> {
    let handle = record(
        &record(value, &["$resource"])?["$resource"],
        &["type", "id"],
    )?;
    Ok((text(&handle["type"])?, text(&handle["id"])?))
}

pub(super) fn size(value: &Value) -> Result<u64> {
    let value = text(value)?;
    if !canonical_u64(value) {
        return Err(Error::msg("Invalid staged byte size or range"));
    }
    Ok(value.parse()?)
}

fn text(value: &Value) -> Result<&str> {
    value
        .as_str()
        .ok_or_else(|| Error::msg("Expected WIT string"))
}

fn failed(message: &str) -> Value {
    json!({"error":{"tag":"failed","value":message}})
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::FileExt;
    use std::sync::Arc;

    use super::{Response, Stream, failed};

    #[tokio::test]
    async fn read_failure_terminates_the_stream() {
        laravel::Application::configure()
            .create()
            .scope(async || {
                let file = Arc::new(tempfile::tempfile().unwrap());
                let mut stream = Stream {
                    file: file.clone(),
                    position: 0,
                    remaining: 1,
                    failed: false,
                    _allocation: None,
                };
                assert!(
                    matches!(stream.read(1).await.unwrap(), Response::Json(value)
                    if value == failed("Staging read failed"))
                );
                file.write_all_at(b"x", 0).unwrap();
                assert!(stream.has_failed());
                assert!(
                    matches!(stream.read(1).await.unwrap(), Response::Json(value)
                    if value == failed("Staging read failed"))
                );
            })
            .await;
    }
}
