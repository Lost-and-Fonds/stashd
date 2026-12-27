use std::collections::HashMap;
use std::fs::File;
use std::marker::PhantomData;
use std::os::unix::fs::FileExt;
use std::sync::{Arc, Weak};

use laravel::{Error, Result, task};
use serde_json::Value;
use serde_json::value::{RawValue, to_raw_value};
use stashd_protocol::input_world::{
    http_host::{
        HttpClientRequestParams, HttpClientRequestReply, HttpClientResource, HttpError,
        HttpResponse, OpenHttpClientParams,
    },
    input_host::{
        AcquisitionReservation, CredentialError, OpenCredentialParams, OpenCredentialReply,
    },
    io_host::{
        ByteStream, ByteStreamReadParams, ByteStreamReadReply, ByteStreamResource,
        OpenStagedArtifactParams, OpenStagedArtifactReply, OpenStagingAreaParams, PluginMetadata,
        StagedArtifact, StagedWriter, StagedWriterFinishParams, StagedWriterFinishReply,
        StagedWriterResource, StagedWriterWriteParams, StagedWriterWriteReply,
        StagingAreaCreateParams, StagingAreaResource, StagingError, StreamError,
    },
};
use stashd_protocol::rpc::{DecimalU64, Handle, Outcome, Payload, Resource};
use stashd_protocol::{Method, ResourceKind};
use tokio::io::AsyncWriteExt;
use tokio::sync::{Mutex, OwnedMappedMutexGuard, OwnedMutexGuard};
use uuid::Uuid;

use super::discovery::{decode, deficiencies, validate_metadata};
use super::http::{self, SharedHttp};
use super::rpc::record;
use crate::records_and_archives::custody::{Client, Grant, ScopeId, StagingAllocation};

pub(super) const MAX_BYTES: u64 = 16 * 1024 * 1024;
const MAX_RESOURCES: usize = 64;

#[derive(Default)]
pub(crate) struct Staging {
    areas: Registry<StagingAreaResource, ()>,
    writers: Registry<StagedWriterResource, Option<Writer>>,
    streams: Registry<ByteStreamResource, Stream>,
    http_clients: Registry<HttpClientResource, ()>,
    finished: HashMap<String, Artifact>,
    written: Arc<Mutex<u64>>,
    allocation: Option<Arc<StagingAllocation>>,
    pub(super) disk: Option<Disk>,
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

struct Registry<R, T> {
    entries: HashMap<String, T>,
    kind: PhantomData<R>,
}

impl<R, T> Default for Registry<R, T> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            kind: PhantomData,
        }
    }
}

impl<R: Resource, T> Registry<R, T> {
    fn register(&mut self, resource: T) -> Handle<R> {
        // UUIDs always render as a nonempty string.
        let handle =
            Handle::new(Uuid::new_v4().simple().to_string()).expect("generated resource ID");
        self.insert(&handle, resource);
        handle
    }

    fn insert(&mut self, handle: &Handle<R>, resource: T) {
        self.entries.insert(handle.id().to_owned(), resource);
    }

    fn get_mut(&mut self, handle: &Handle<R>) -> Result<&mut T> {
        self.entries
            .get_mut(handle.id())
            .ok_or_else(unknown_resource)
    }

    fn remove(&mut self, handle: &Handle<R>) -> Result<T> {
        self.entries
            .remove(handle.id())
            .ok_or_else(unknown_resource)
    }
}

pub(super) struct TransferredWriter {
    handle: StagedWriter,
    writer: Writer,
}

struct Writer {
    file: Arc<File>,
    media: Option<String>,
    metadata: Vec<PluginMetadata>,
    size: u64,
    source: WriterSource,
}

enum WriterSource {
    Legacy {
        metadata: Value,
        budget: Arc<Mutex<u64>>,
    },
    Temporary {
        allocation: Arc<StagingAllocation>,
        budget: Arc<Mutex<u64>>,
    },
    Reserved(WriterBinding),
}

pub(super) struct WriterBinding {
    pub(super) reservation: AcquisitionReservation,
    pub(super) remaining: Weak<Mutex<Option<u64>>>,
    pub(super) exact: Option<u64>,
    pub(super) allocation: Arc<StagingAllocation>,
}

pub(super) struct Stream {
    file: Arc<File>,
    position: u64,
    remaining: u64,
    failed: bool,
    allocation: Option<Arc<StagingAllocation>>,
}

struct Artifact {
    file: Arc<File>,
    receipt: StagedArtifact,
    source: ArtifactSource,
}

enum ArtifactSource {
    Legacy(Value),
    Temporary(Arc<StagingAllocation>),
    Reserved {
        reservation: AcquisitionReservation,
        allocation: Arc<StagingAllocation>,
    },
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

    pub(super) async fn open_reserved_writer(
        &mut self,
        media: Option<String>,
        metadata: Vec<PluginMetadata>,
        binding: WriterBinding,
    ) -> Result<Option<StagedWriter>> {
        self.create_writer(media, metadata, WriterSource::Reserved(binding))
            .await
    }

    async fn create_writer(
        &mut self,
        media: Option<String>,
        metadata: Vec<PluginMetadata>,
        source: WriterSource,
    ) -> Result<Option<StagedWriter>> {
        validate_metadata(&metadata)?;
        if self.at_resource_limit() || self.finished.len() >= MAX_RESOURCES {
            return Ok(None);
        }
        let storage = source.allocation().cloned();
        let file = task::spawn_blocking(move || match storage {
            Some(allocation) => allocation.tempfile(),
            None => tempfile::tempfile(),
        })
        .await??;
        Ok(Some(self.writers.register(Some(Writer {
            file: Arc::new(file),
            media,
            metadata,
            size: 0,
            source,
        }))))
    }

    pub(super) fn take_writer(
        &mut self,
        handle: StagedWriter,
    ) -> Result<Option<TransferredWriter>> {
        Ok(self
            .writers
            .remove(&handle)?
            .map(|writer| TransferredWriter { handle, writer }))
    }

    pub(super) async fn return_writer(
        &mut self,
        transfer: TransferredWriter,
    ) -> Option<StagedWriter> {
        let TransferredWriter { handle, writer } = transfer;
        if !writer.is_live().await {
            return None;
        }
        // At most one previously issued writer returns per bounded helper resource.
        self.writers.insert(&handle, Some(writer));
        Some(handle)
    }

    pub(super) fn take_stream(&mut self, handle: ByteStream) -> Result<Stream> {
        self.streams.remove(&handle)
    }

    pub(super) fn checkpoint_file(
        &self,
        descriptor: &StagedArtifact,
        reservation: &AcquisitionReservation,
    ) -> Result<(File, Arc<StagingAllocation>)> {
        validate_metadata(&descriptor.metadata)?;
        if let Some(artifact) = self.finished.get(&descriptor.reference)
            && &artifact.receipt == descriptor
            && let ArtifactSource::Reserved {
                reservation: owner,
                allocation,
            } = &artifact.source
            && owner.id() == reservation.id()
        {
            return Ok((artifact.file.try_clone()?, allocation.clone()));
        }
        Err(Error::msg(
            "Checkpoint requires this reservation's exact staged descriptor",
        ))
    }

    fn at_resource_limit(&self) -> bool {
        self.areas.entries.len()
            + self.writers.entries.len()
            + self.streams.entries.len()
            + self.http_clients.entries.len()
            >= MAX_RESOURCES
    }

    pub(super) fn drop_resource(&mut self, kind: ResourceKind, id: &str) -> Result<()> {
        let removed = match kind {
            ResourceKind::IoHostStagingArea => self.areas.entries.remove(id).is_some(),
            ResourceKind::IoHostStagedWriter => self.writers.entries.remove(id).is_some(),
            ResourceKind::IoHostByteStream => self.streams.entries.remove(id).is_some(),
            ResourceKind::HttpHostHttpClient => self.http_clients.entries.remove(id).is_some(),
            _ => false,
        };
        removed.then_some(()).ok_or_else(unknown_resource)
    }

    pub(super) async fn call(
        &mut self,
        method: Method,
        payload: Payload<'_>,
        bytes_limit: usize,
        http: Option<&SharedHttp>,
    ) -> Result<Response> {
        let result = match method {
            Method::HttpHostOpenHttpClient => {
                payload.decode::<OpenHttpClientParams>()?;
                if self.at_resource_limit() {
                    return Err(Error::msg("Invocation resource limit exceeded"));
                }
                to_raw_value(&self.http_clients.register(()))?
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
                if self.at_resource_limit() {
                    return Err(Error::msg("Invocation resource limit exceeded"));
                }
                to_raw_value(&self.areas.register(()))?
            }
            Method::IoHostStagingAreaCreate => {
                let args: StagingAreaCreateParams = payload.decode()?;
                self.areas.get_mut(&args.receiver.0)?;
                let budget = self.written.clone();
                let source = match &self.allocation {
                    Some(allocation) => WriterSource::Temporary {
                        allocation: allocation.clone(),
                        budget,
                    },
                    // Legacy bundle hashes include the original facet member ordering.
                    None => WriterSource::Legacy {
                        metadata: crate::json::decode(payload.as_bytes())?["metadata"].take(),
                        budget,
                    },
                };
                let reply = match self
                    .create_writer(args.media_type, args.metadata, source)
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
                let writer = self.writers.get_mut(&args.receiver.0)?;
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
                let writer = self.writers.get_mut(&args.receiver.0)?;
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
                    let artifact = opened.finish()?;
                    let receipt = &self
                        .finished
                        .entry(artifact.receipt.reference.clone())
                        .insert_entry(artifact)
                        .into_mut()
                        .receipt;
                    if self.allocation.is_some() {
                        crate::records_and_archives::publication_boundary(
                            "acquisition-writer-finished",
                        );
                    }
                    Outcome::Ok(receipt)
                };
                to_raw_value(&reply)?
            }
            Method::IoHostOpenStagedArtifact => to_raw_value(&self.open(payload.decode()?)?)?,
            Method::IoHostByteStreamRead => {
                let args: ByteStreamReadParams = payload.decode()?;
                let stream = self.streams.get_mut(&args.receiver.0)?;
                return Ok(Response::Stream(stream.read(bytes_limit).await?));
            }
            _ => return Err(Error::msg("Capability is not granted to this invocation")),
        };
        Ok(Response::Encoded(result))
    }

    async fn http_request(
        &mut self,
        mut params: HttpClientRequestParams,
        http: Option<&SharedHttp>,
    ) -> Result<HttpClientRequestReply> {
        self.http_clients.get_mut(&params.receiver.0)?;
        let body = params.request.body.take();
        let outgoing = http::Request::parse(params.request)?;
        let body = body.map(|handle| self.take_stream(handle)).transpose()?;
        let Some(http) = http else {
            return Ok(Outcome::Error(HttpError::Denied));
        };
        if self.at_resource_limit() {
            return Ok(Outcome::Error(HttpError::Failed(
                "Invocation resource limit exceeded".into(),
            )));
        }
        let mut http = http.lock().await;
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
                match stream.read_chunk(stream.remaining as usize).await? {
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
        let body = self.streams.register(Stream {
            file: Arc::new(received.file),
            position: 0,
            remaining: received.size,
            failed: false,
            allocation: received.allocation,
        });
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
        let size = artifact.receipt.size_bytes.0;
        if receipt != artifact.receipt || offset > size {
            return Ok(Outcome::Error(StreamError::Denied));
        }
        if self.at_resource_limit() {
            return Ok(Outcome::Error(StreamError::Failed(
                "Invocation resource limit exceeded".into(),
            )));
        }
        let remaining = size - offset;
        let stream = Stream {
            file: Arc::clone(&artifact.file),
            position: offset,
            remaining: remaining.min(params.length.map_or(remaining, |length| length.0)),
            failed: false,
            allocation: match &artifact.source {
                ArtifactSource::Legacy(_) => None,
                ArtifactSource::Temporary(allocation)
                | ArtifactSource::Reserved { allocation, .. } => Some(allocation.clone()),
            },
        };
        Ok(Outcome::Ok(self.streams.register(stream)))
    }

    pub(crate) fn adopt_legacy(mut self, value: &Value) -> Result<Vec<Adopted>> {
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
        drop(self.streams);
        receipts
            .into_iter()
            .map(|receipt| {
                let artifact = match self.finished.remove(&receipt.reference) {
                    Some(artifact) if artifact.receipt == receipt => artifact,
                    _ => {
                        return Err(Error::msg(
                            "Acquisition returned an invalid or duplicate staged receipt",
                        ));
                    }
                };
                let ArtifactSource::Legacy(details) = artifact.source else {
                    return Err(Error::msg("Legacy artifact has no custody descriptor"));
                };
                // A detached blocking read may still own a reference after its stream has closed.
                let file = Arc::try_unwrap(artifact.file).or_else(|file| file.try_clone())?;
                Ok(Adopted { file, details })
            })
            .collect()
    }
}

fn unknown_resource() -> Error {
    Error::msg("Unknown or dropped staging resource")
}

impl WriterSource {
    fn allocation(&self) -> Option<&Arc<StagingAllocation>> {
        match self {
            Self::Legacy { .. } => None,
            Self::Temporary { allocation, .. } => Some(allocation),
            Self::Reserved(binding) => Some(&binding.allocation),
        }
    }
}

enum AppendError {
    Denied,
    Io,
}

enum Quota {
    Reserved(OwnedMappedMutexGuard<Option<u64>, u64>),
    Temporary(OwnedMutexGuard<u64>),
}

impl TransferredWriter {
    pub(super) async fn is_live(&self) -> bool {
        self.writer.is_live().await
    }

    pub(super) async fn append(&mut self, bytes: &[u8]) -> Result<()> {
        self.writer
            .append(bytes, true)
            .await
            .map_err(|_| Error::msg("Helper writer refused output"))
    }
}

impl Writer {
    async fn is_live(&self) -> bool {
        if let WriterSource::Reserved(binding) = &self.source {
            return match binding.remaining.upgrade() {
                Some(budget) => budget.lock().await.is_some(),
                None => false,
            };
        }
        true
    }

    async fn append(
        &mut self,
        bytes: &[u8],
        progressive: bool,
    ) -> std::result::Result<(), AppendError> {
        use crate::operations::telemetry::{self, AcquisitionPhase, AcquisitionProgress};
        let size = bytes.len() as u64;
        if progressive {
            telemetry::acquisition_progress(AcquisitionProgress::BytesReceived, size);
        }
        let quota = match &self.source {
            WriterSource::Reserved(binding) => {
                let budget = binding.remaining.upgrade().ok_or(AppendError::Denied)?;
                let budget = OwnedMutexGuard::try_map(budget.lock_owned().await, Option::as_mut)
                    .map_err(|_| AppendError::Denied)?;
                if size > *budget || binding.exact.is_some_and(|exact| size > exact - self.size) {
                    return Err(AppendError::Denied);
                }
                Quota::Reserved(budget)
            }
            WriterSource::Legacy { budget, .. } | WriterSource::Temporary { budget, .. } => {
                let written = budget.clone().lock_owned().await;
                if size > MAX_BYTES - *written {
                    return Err(AppendError::Denied);
                }
                Quota::Temporary(written)
            }
        };
        let file = self.file.clone();
        let charged = self.source.allocation().cloned();
        let offset = self.size;
        let bytes = bytes.to_vec();
        // A cancelled RPC wait cannot release a charge while a file write is still running.
        task::spawn_blocking(move || {
            let _charged = charged;
            file.write_all_at(&bytes, offset)
                .map_err(|_| AppendError::Io)?;
            match quota {
                Quota::Reserved(mut available) => *available -= size,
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

    fn finish(self) -> Result<Artifact> {
        let receipt = StagedArtifact {
            reference: Uuid::new_v4().simple().to_string(),
            media_type: self.media,
            size_bytes: DecimalU64(self.size),
            metadata: self.metadata,
        };
        let source = match self.source {
            WriterSource::Legacy { metadata, .. } => {
                ArtifactSource::Legacy(legacy_descriptor(&receipt, metadata)?)
            }
            WriterSource::Temporary { allocation, .. } => ArtifactSource::Temporary(allocation),
            WriterSource::Reserved(binding) => ArtifactSource::Reserved {
                reservation: binding.reservation,
                allocation: binding.allocation,
            },
        };
        Ok(Artifact {
            file: self.file,
            receipt,
            source,
        })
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
            let bytes = self
                .read_chunk(count)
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
        let count = self.remaining.min(limit as u64) as usize;
        if count == 0 {
            return Err(Error::msg("Peer frame cannot accept a stream byte"));
        }
        match self.read_chunk(count).await? {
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

    fn read_chunk(&self, count: usize) -> tokio::task::JoinHandle<std::io::Result<Vec<u8>>> {
        let file = self.file.clone();
        let position = self.position;
        let allocation = self.allocation.clone();
        task::spawn_blocking(move || {
            // An aborted reader may leave this blocking task running.
            let _charged = allocation;
            let mut bytes = vec![0; count];
            file.read_exact_at(&mut bytes, position)?;
            Ok(bytes)
        })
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

    use serde_json::{Value, json};
    use stashd_protocol::rpc::{Frame, decode_frame};

    use super::{
        Method, Outcome, ResourceKind, Response, StagedWriter, Staging, Stream, StreamError,
        WriterSource, legacy_descriptor, wire_receipt,
    };

    async fn callback(
        staging: &mut Staging,
        method: Method,
        params: Value,
    ) -> laravel::Result<Value> {
        let frame = serde_json::to_vec(&json!({
            "kind": "request", "protocol": 1, "id": "callback", "invocation": "test",
            "method": method.as_str(), "params": params,
        }))?;
        let Frame::Request { params, .. } = decode_frame(&frame)? else {
            panic!("expected a callback request");
        };
        Ok(match staging.call(method, params, 16, None).await? {
            Response::Encoded(value) => serde_json::from_str(value.get())?,
            Response::Stream(value) => serde_json::to_value(value)?,
        })
    }

    #[tokio::test]
    async fn rejects_wrong_kind_unknown_and_stale_handles() {
        use Method::{IoHostByteStreamRead, IoHostOpenStagingArea};
        use ResourceKind::{IoHostByteStream, IoHostStagingArea};

        let mut staging = Staging::default();
        let area = callback(&mut staging, IoHostOpenStagingArea, json!({}))
            .await
            .unwrap();
        let id = area["$resource"]["id"].as_str().unwrap();
        let error = callback(&mut staging, IoHostByteStreamRead, json!({"self": area}))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("Mismatched WIT resource type"));

        for id in [id, "never-issued"] {
            let forged = json!({"$resource": {"type": IoHostByteStream.as_str(), "id": id}});
            let error = callback(&mut staging, IoHostByteStreamRead, json!({"self": forged}))
                .await
                .unwrap_err();
            assert_eq!(error.to_string(), "Unknown or dropped staging resource");
        }
        assert!(staging.drop_resource(IoHostByteStream, id).is_err());
        assert!(
            Staging::default()
                .drop_resource(IoHostStagingArea, id)
                .is_err()
        );
        staging.drop_resource(IoHostStagingArea, id).unwrap();
        assert!(staging.drop_resource(IoHostStagingArea, id).is_err());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn transferred_writer_returns_with_the_same_id_and_bytes() {
        laravel::Application::configure()
            .create()
            .scope(async || {
                let mut staging = Staging::default();
                let source = WriterSource::Legacy {
                    metadata: json!([]),
                    budget: staging.written.clone(),
                };
                let handle = staging
                    .create_writer(None, vec![], source)
                    .await
                    .unwrap()
                    .unwrap();
                let id = handle.id().to_owned();
                let peer_handle = || StagedWriter::new(id.clone()).unwrap();
                let write = |bytes| json!({"self": peer_handle(), "bytes": bytes});
                let method = Method::IoHostStagedWriterWrite;
                callback(&mut staging, method, write([1])).await.unwrap();

                let mut transfer = staging.take_writer(handle).unwrap().unwrap();
                assert!(callback(&mut staging, method, write([2])).await.is_err());
                transfer.append(&[3]).await.unwrap();
                let returned = staging.return_writer(transfer).await.unwrap();
                assert_eq!(returned.id(), id);
                callback(&mut staging, method, write([4])).await.unwrap();

                let transfer = staging.take_writer(returned).unwrap().unwrap();
                let mut bytes = [0; 3];
                transfer.writer.file.read_exact_at(&mut bytes, 0).unwrap();
                assert_eq!(bytes, [1, 3, 4]);
                drop(transfer);
                assert!(staging.take_writer(peer_handle()).is_err());
            })
            .await;
    }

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
                    allocation: None,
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
