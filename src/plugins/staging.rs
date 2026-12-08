use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::sync::{Arc, Weak};

use laravel::{Error, Result, task};
use serde_json::Value;
use serde_json::value::{RawValue, to_raw_value};
use stashd_protocol::input_world::{
    http_host::{
        HttpClient, HttpClientRequestParams, HttpClientRequestReply, HttpError, HttpResponse,
        OpenHttpClientParams,
    },
    input_host::{CredentialError, OpenCredentialParams, OpenCredentialReply},
    io_host::{
        ByteStream, ByteStreamReadParams, ByteStreamReadReply, OpenStagedArtifactParams,
        OpenStagedArtifactReply, OpenStagingAreaParams, PluginMetadata, StagedArtifact,
        StagedWriter, StagedWriterFinishParams, StagedWriterFinishReply, StagedWriterWriteParams,
        StagedWriterWriteReply, StagingArea, StagingAreaCreateParams, StagingError, StreamError,
    },
};
use stashd_protocol::rpc::{DecimalU64, Outcome, Payload};
use stashd_protocol::{Method, ResourceKind};
use tokio::io::AsyncWriteExt;
use tokio::sync::{Mutex, OwnedMutexGuard};
use uuid::Uuid;

use super::discovery::{decode, deficiencies, validate_metadata};
use super::http::{self, Http};
use super::rpc::record;
use crate::records_and_archives::custody::{Client, Grant, ScopeId, StagingAllocation};

const AREA: ResourceKind = ResourceKind::IoHostStagingArea;
const WRITER: ResourceKind = ResourceKind::IoHostStagedWriter;
const STREAM: ResourceKind = ResourceKind::IoHostByteStream;
const HTTP_CLIENT: ResourceKind = ResourceKind::HttpHostHttpClient;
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
    media: Option<String>,
    metadata: Vec<PluginMetadata>,
    legacy_metadata: Option<Value>,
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
    receipt: StagedArtifact,
    legacy_details: Option<Value>,
    size: u64,
    reservation: Option<String>,
    allocation: Option<Arc<StagingAllocation>>,
}

pub(crate) struct Adopted {
    pub file: File,
    pub details: Value,
}

pub(super) enum Response {
    Encoded(Box<RawValue>),
    Stream(ByteStreamReadReply),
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
        media: Option<String>,
        facets: Vec<PluginMetadata>,
        legacy_metadata: Option<Value>,
        binding: Option<WriterBinding>,
    ) -> Result<Option<StagedWriter>> {
        validate_metadata(&facets)?;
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
        let id = self.register(Resource::Writer(Some(Box::new(Writer {
            id: Uuid::new_v4().simple().to_string(),
            file: Arc::new(file),
            allocation,
            media,
            metadata: facets,
            legacy_metadata,
            size: 0,
            binding,
            temporary_bytes: self.written.clone(),
        }))));
        Ok(Some(StagedWriter::new(id).expect("generated writer ID")))
    }

    pub(super) fn take_writer(&mut self, handle: StagedWriter) -> Result<Option<Box<Writer>>> {
        let id = handle.id();
        self.lookup(id, WRITER)?;
        let Some(Resource::Writer(writer)) = self.resources.remove(id) else {
            unreachable!()
        };
        Ok(writer)
    }

    pub(super) fn return_writer(&mut self, writer: Box<Writer>) -> StagedWriter {
        // At most one owned writer returns per bounded helper resource.
        let id = self.register(Resource::Writer(Some(writer)));
        StagedWriter::new(id).expect("generated writer ID")
    }

    pub(super) fn take_stream(&mut self, handle: ByteStream) -> Result<Stream> {
        let id = handle.id();
        self.lookup(id, STREAM)?;
        let Some(Resource::Stream(stream)) = self.resources.remove(id) else {
            unreachable!()
        };
        Ok(stream)
    }

    pub(super) fn checkpoint_file(
        &self,
        descriptor: &StagedArtifact,
        reservation: &str,
    ) -> Result<(File, Arc<StagingAllocation>)> {
        validate_metadata(&descriptor.metadata)?;
        let artifact = self
            .finished
            .get(&descriptor.reference)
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

    fn register(&mut self, resource: Resource) -> String {
        let id = match &resource {
            Resource::Writer(Some(writer)) => writer.id.clone(),
            _ => Uuid::new_v4().simple().to_string(),
        };
        self.resources.insert(id.clone(), resource);
        id
    }

    fn lookup(&mut self, id: &str, kind: ResourceKind) -> Result<&mut Resource> {
        self.resources
            .get_mut(id)
            .filter(|resource| resource.kind() == kind)
            .ok_or_else(|| Error::msg("Unknown or dropped staging resource"))
    }

    pub(super) fn drop_resource(&mut self, kind: ResourceKind, id: &str) -> Result<()> {
        self.lookup(id, kind)?;
        self.resources.remove(id);
        Ok(())
    }

    pub(super) async fn call(
        &mut self,
        method: Method,
        payload: Payload<'_>,
        bytes_limit: usize,
        http: Option<&mut Http>,
    ) -> Result<Response> {
        let result = match method {
            Method::HttpHostOpenHttpClient => {
                payload.decode::<OpenHttpClientParams>()?;
                if self.resources.len() >= MAX_RESOURCES {
                    return Err(Error::msg("Invocation resource limit exceeded"));
                }
                let id = self.register(Resource::HttpClient);
                to_raw_value(&HttpClient::new(id).expect("generated HTTP client ID"))?
            }
            Method::HttpHostHttpClientRequest => {
                to_raw_value(&self.http_request(payload.decode()?, http).await?)?
            }
            Method::InputHostOpenCredential => {
                payload.decode::<OpenCredentialParams>()?;
                to_raw_value(&OpenCredentialReply::Error(CredentialError::Denied))?
            }
            Method::IoHostOpenStagingArea => {
                payload.decode::<OpenStagingAreaParams>()?;
                if self.resources.len() >= MAX_RESOURCES {
                    return Err(Error::msg("Invocation resource limit exceeded"));
                }
                let id = self.register(Resource::Area);
                to_raw_value(&StagingArea::new(id).expect("generated staging area ID"))?
            }
            Method::IoHostStagingAreaCreate => {
                let args: StagingAreaCreateParams = payload.decode()?;
                self.lookup(args.receiver.0.id(), AREA)?;
                // Legacy bundle hashes include the original facet member ordering.
                let legacy_metadata = if self.allocation.is_none() {
                    Some(crate::json::decode(payload.as_bytes())?["metadata"].take())
                } else {
                    None
                };
                let reply = match self
                    .create_writer(args.media_type, args.metadata, legacy_metadata, None)
                    .await
                {
                    Ok(Some(writer)) => Outcome::Ok(writer),
                    Ok(None) => Outcome::Error(StagingError::Denied),
                    Err(error) if error.downcast_ref::<std::io::Error>().is_some() => {
                        Outcome::Error(StagingError::Failed("Staging storage unavailable".into()))
                    }
                    Err(error) => return Err(error),
                };
                to_raw_value(&reply)?
            }
            Method::IoHostStagedWriterWrite => {
                let args = decode_write(payload)?;
                let progressive = self.allocation.is_some();
                let Resource::Writer(writer) = self.lookup(args.receiver.0.id(), WRITER)? else {
                    unreachable!()
                };
                let Some(mut opened) = writer.take() else {
                    return Ok(Response::Encoded(to_raw_value(
                        &StagedWriterWriteReply::Error(StagingError::Failed(
                            "Writer is closed".into(),
                        )),
                    )?));
                };
                let reply = match opened.append(&args.bytes, progressive).await {
                    Ok(()) => {
                        *writer = Some(opened);
                        Outcome::Ok(())
                    }
                    Err(AppendError::Denied) => Outcome::Error(StagingError::Denied),
                    Err(AppendError::Io) => {
                        Outcome::Error(StagingError::Failed("Staging write failed".into()))
                    }
                };
                to_raw_value(&reply)?
            }
            Method::IoHostStagedWriterFinish => {
                let args: StagedWriterFinishParams = payload.decode()?;
                let can_finish = self.finished.len() < MAX_RESOURCES;
                let Resource::Writer(writer) = self.lookup(args.receiver.0.id(), WRITER)? else {
                    unreachable!()
                };
                let Some(opened) = writer.take() else {
                    return Ok(Response::Encoded(to_raw_value(
                        &StagedWriterFinishReply::Error(StagingError::Failed(
                            "Writer is closed".into(),
                        )),
                    )?));
                };
                let reply = if !can_finish || !opened.is_live().await {
                    Outcome::Error(StagingError::Denied)
                } else {
                    let reference = Uuid::new_v4().simple().to_string();
                    let receipt = StagedArtifact {
                        reference: reference.clone(),
                        media_type: opened.media,
                        size_bytes: DecimalU64(opened.size),
                        metadata: opened.metadata,
                    };
                    let legacy_details = opened
                        .legacy_metadata
                        .map(|metadata| legacy_descriptor(&receipt, metadata))
                        .transpose()?;
                    self.finished.insert(
                        reference.clone(),
                        Artifact {
                            file: opened.file,
                            receipt,
                            legacy_details,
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
                    Outcome::Ok(&self.finished[&reference].receipt)
                };
                to_raw_value(&reply)?
            }
            Method::IoHostOpenStagedArtifact => to_raw_value(&self.open(payload.decode()?)?)?,
            Method::IoHostByteStreamRead => {
                let args: ByteStreamReadParams = payload.decode()?;
                let Resource::Stream(stream) = self.lookup(args.receiver.0.id(), STREAM)? else {
                    unreachable!()
                };
                return Ok(Response::Stream(stream.read(bytes_limit).await?));
            }
            _ => return Err(Error::msg("Capability is not granted to this invocation")),
        };
        Ok(Response::Encoded(result))
    }

    async fn http_request(
        &mut self,
        mut params: HttpClientRequestParams,
        http: Option<&mut Http>,
    ) -> Result<HttpClientRequestReply> {
        self.lookup(params.receiver.0.id(), HTTP_CLIENT)?;
        let body = params.request.body.take();
        let outgoing = http::Request::parse(params.request)?;
        let body = body.map(|handle| self.take_stream(handle)).transpose()?;
        let Some(http) = http else {
            return Ok(Outcome::Error(HttpError::Denied));
        };
        if self.resources.len() >= MAX_RESOURCES {
            return Ok(Outcome::Error(HttpError::Failed(
                "Invocation resource limit exceeded".into(),
            )));
        }
        let failed = |message: &str| Outcome::Error(HttpError::BodyFailed(message.into()));
        let body = match body {
            Some(stream) => {
                if stream.failed {
                    return Ok(failed("Request body unavailable"));
                }
                if stream.remaining > MAX_BYTES {
                    return Ok(failed("HTTP upload exceeds the buffered upload allowance"));
                }
                if !http.charge(stream.remaining) {
                    return Ok(failed("HTTP transfer budget exhausted"));
                }
                match task::spawn_blocking(move || {
                    let mut bytes = vec![0; stream.remaining as usize];
                    stream.file.read_exact_at(&mut bytes, stream.position)?;
                    Ok::<_, std::io::Error>(bytes)
                })
                .await?
                {
                    Ok(bytes) => Some(bytes),
                    Err(_) => return Ok(failed("Request body unavailable")),
                }
            }
            None => None,
        };
        let received = match http.request(outgoing, body, self.disk.clone()).await {
            Ok(received) => received,
            Err(error) => return Ok(Outcome::Error(error)),
        };
        let id = self.register(Resource::Stream(Stream {
            file: Arc::new(received.file),
            position: 0,
            remaining: received.size,
            failed: false,
            _allocation: received.allocation,
        }));
        let body = ByteStream::new(id).expect("generated HTTP response stream ID");
        Ok(Outcome::Ok(HttpResponse {
            status: received.status,
            headers: received.headers,
            body,
        }))
    }

    fn open(&mut self, params: OpenStagedArtifactParams) -> Result<OpenStagedArtifactReply> {
        let receipt = params.artifact;
        let offset = params.offset.0;
        validate_metadata(&receipt.metadata)?;
        let Some(artifact) = self.finished.get(&receipt.reference) else {
            return Ok(Outcome::Error(StreamError::Missing));
        };
        if receipt != artifact.receipt || offset > artifact.size {
            return Ok(Outcome::Error(StreamError::Denied));
        }
        if self.resources.len() >= MAX_RESOURCES {
            return Ok(Outcome::Error(StreamError::Failed(
                "Invocation resource limit exceeded".into(),
            )));
        }
        let remaining = artifact.size - offset;
        let stream = Stream {
            file: Arc::clone(&artifact.file),
            position: offset,
            remaining: remaining.min(params.length.map_or(remaining, |length| length.0)),
            failed: false,
            _allocation: artifact.allocation.clone(),
        };
        let id = self.register(Resource::Stream(stream));
        Ok(Outcome::Ok(
            ByteStream::new(id).expect("generated staged stream ID"),
        ))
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
        let receipts = artifact_list
            .iter()
            .map(wire_receipt)
            .collect::<Result<Vec<_>>>()?;
        let mut references = HashSet::new();
        for receipt in &receipts {
            if !references.insert(&receipt.reference)
                || self
                    .finished
                    .get(&receipt.reference)
                    .is_none_or(|artifact| &artifact.receipt != receipt)
            {
                return Err(Error::msg(
                    "Acquisition returned an invalid or duplicate staged receipt",
                ));
            }
        }
        self.resources.clear();
        receipts
            .into_iter()
            .map(|receipt| {
                let artifact = self
                    .finished
                    .remove(&receipt.reference)
                    .expect("validated receipt");
                let file = Arc::into_inner(artifact.file).expect("invocation streams closed");
                Ok(Adopted {
                    file,
                    details: artifact
                        .legacy_details
                        .ok_or_else(|| Error::msg("Legacy artifact has no custody descriptor"))?,
                })
            })
            .collect()
    }
}

impl Resource {
    fn kind(&self) -> ResourceKind {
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
    async fn read(&mut self, limit: usize) -> Result<ByteStreamReadReply> {
        if self.failed {
            return Ok(Outcome::Error(StreamError::Failed(
                "Staging read failed".into(),
            )));
        }
        if self.remaining == 0 {
            return Ok(Outcome::Ok(None));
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
                Ok(Outcome::Ok(Some(chunk)))
            }
            Err(_) => {
                self.failed = true;
                Ok(Outcome::Error(StreamError::Failed(
                    "Staging read failed".into(),
                )))
            }
        }
    }
}

fn wire_receipt(value: &Value) -> Result<StagedArtifact> {
    let artifact: StagedArtifact = decode(value)?;
    validate_metadata(&artifact.metadata)?;
    Ok(artifact)
}

fn decode_write(payload: Payload<'_>) -> Result<StagedWriterWriteParams> {
    let error = match payload.decode() {
        Ok(args) => return Ok(args),
        Err(error) => error,
    };
    // These messages can be stored in a public acquisition result.
    let value = crate::json::decode(payload.as_bytes())?;
    let fields = record(&value, &["self", "bytes"])?;
    if !fields["bytes"].is_array() {
        return Err(Error::msg("Expected a WIT byte list"));
    }
    if decode::<Vec<u8>>(&fields["bytes"]).is_err() {
        return Err(Error::msg("Invalid WIT byte value"));
    }
    Err(error.into())
}

fn legacy_descriptor(receipt: &StagedArtifact, metadata: Value) -> Result<Value> {
    let mut details = serde_json::to_value(receipt)?;
    details["metadata"] = metadata;
    // The v0.19 bundle was written with the last field swapped into this slot.
    details
        .as_object_mut()
        .expect("staged receipt record")
        .swap_remove("reference");
    Ok(details)
}

pub(super) fn handle(value: &Value) -> Result<(&str, &str)> {
    let handle = record(
        &record(value, &["$resource"])?["$resource"],
        &["type", "id"],
    )?;
    Ok((text(&handle["type"])?, text(&handle["id"])?))
}

fn text(value: &Value) -> Result<&str> {
    value
        .as_str()
        .ok_or_else(|| Error::msg("Expected WIT string"))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::FileExt;
    use std::sync::Arc;

    use super::{Outcome, Stream, StreamError, legacy_descriptor, wire_receipt};

    #[test]
    fn legacy_descriptor_preserves_bundle_member_order() {
        let mut original = crate::json::decode(
            br#"{"reference":"receipt","media-type":null,"size-bytes":"3","metadata":[{"json":"{\"n\":1.20}","schema":"test"}]}"#,
        )
        .unwrap();
        let receipt = wire_receipt(&original).unwrap();
        let details = legacy_descriptor(&receipt, original["metadata"].take()).unwrap();
        assert_eq!(
            details.to_string(),
            r#"{"metadata":[{"json":"{\"n\":1.20}","schema":"test"}],"media-type":null,"size-bytes":"3"}"#
        );
    }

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
                    matches!(stream.read(1).await.unwrap(), Outcome::Error(StreamError::Failed(message))
                    if message == "Staging read failed")
                );
                file.write_all_at(b"x", 0).unwrap();
                assert!(stream.has_failed());
                assert!(
                    matches!(stream.read(1).await.unwrap(), Outcome::Error(StreamError::Failed(message))
                    if message == "Staging read failed")
                );
            })
            .await;
    }
}
