use crate::client::{ClientError, Operation, OperationRequest, OperationResult};
use crate::inventory::HostView;
use base64::Engine as _;
use ferryx_daemon_client::daemon::client::{DaemonClient, DaemonLifecycle};
use ferryx_daemon_client::remote::machine_protocol as m;
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use ferryx_foundation::scoped_contracts::RunTarget;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

pub const UPLOAD_CHUNK_BYTES: usize = 32 * 1024;
pub const PAIRED_UPLOAD_PARALLELISM: usize = 4;
pub const MAX_CHUNK_RETRIES: usize = 3;
/// How long one chunk keeps asking a host whose write slots are full.
const CAPACITY_RETRY_WINDOW: Duration = Duration::from_secs(30);

/// Chunks in flight across every upload of this process. A host has eight write slots and refuses
/// a ninth write at once, so several images pasted together must share one allowance instead of
/// taking four slots each and starving the host's other writes.
static CHUNK_SLOTS: Semaphore = Semaphore::const_new(PAIRED_UPLOAD_PARALLELISM);

pub async fn resolve_paired_host_by_id<L: DaemonLifecycle>(
    daemon: &Arc<DaemonClient<L>>,
    host_id: &str,
) -> Result<HostView, IpcError> {
    let hosts = daemon
        .paired_host_list()
        .await
        .map_err(|error| IpcError::internal(format!("{error:?}")))?;
    let host = hosts
        .into_iter()
        .find(|candidate| candidate.host_id == host_id)
        .ok_or_else(|| {
            IpcError::internal(format!("Paired machine '{host_id}' not found in inventory"))
        })?;

    if host.auth_status != crate::inventory::AuthStatus::Paired {
        return Err(IpcError::internal(
            "Machine authorization required for paired host",
        ));
    }

    Ok(host)
}

pub async fn resolve_paired_host<L: DaemonLifecycle>(
    daemon: &Arc<DaemonClient<L>>,
    data_dir: &Path,
    workspace_id: &str,
) -> Result<HostView, IpcError> {
    let (dir, id) = (data_dir.to_path_buf(), workspace_id.to_string());
    let stored = ferryx_foundation::blocking::run_blocking(move || {
        Ok(crate::projects::resolve_stored_project(&dir, &id))
    })
    .await?
    .ok_or_else(|| {
        IpcError::new(
            IpcErrorCode::WorkspaceNotFound,
            "Paired daemon project not found. Re-select or re-pair this project.",
        )
    })?;

    let host_id = match stored.target {
        RunTarget::PairedDaemon { host_id } => host_id,
        _ => {
            return Err(IpcError::new(
                IpcErrorCode::WorkspaceNotFound,
                "Project is not a paired daemon project.",
            ))
        }
    };

    resolve_paired_host_by_id(daemon, &host_id).await
}

pub async fn upload_temp_bytes<L: DaemonLifecycle>(
    daemon: &Arc<DaemonClient<L>>,
    data_dir: &Path,
    workspace_id: &str,
    file_name: &str,
    bytes: Vec<u8>,
) -> Result<String, IpcError> {
    upload_temp_bytes_with_progress(daemon, data_dir, workspace_id, file_name, bytes, |_| {}).await
}

pub async fn upload_temp_bytes_with_progress<L: DaemonLifecycle, F>(
    daemon: &Arc<DaemonClient<L>>,
    data_dir: &Path,
    workspace_id: &str,
    file_name: &str,
    bytes: Vec<u8>,
    progress: F,
) -> Result<String, IpcError>
where
    F: Fn(u64) + Send + Sync + 'static,
{
    let host = resolve_paired_host(daemon, data_dir, workspace_id).await?;
    upload_temp_bytes_to_host(daemon, &host, file_name, bytes, progress).await
}

pub async fn upload_temp_bytes_to_host<L: DaemonLifecycle, F>(
    daemon: &Arc<DaemonClient<L>>,
    host: &HostView,
    file_name: &str,
    bytes: Vec<u8>,
    progress: F,
) -> Result<String, IpcError>
where
    F: Fn(u64) + Send + Sync + 'static,
{
    if bytes.is_empty() {
        return Err(IpcError::new(
            IpcErrorCode::InvalidRequest,
            "Refusing to upload an empty file",
        ));
    }

    let supports_v2 = match daemon
        .paired_host_operation(OperationRequest {
            host_id: host.host_id.clone(),
            generation: host.generation,
            operation: Operation::Capabilities,
        })
        .await
    {
        Ok(resp) => {
            if let OperationResult::Capabilities(caps) = resp.result {
                caps.capabilities.iter().any(|c| c == "pairedPasteUploadV2")
            } else {
                false
            }
        }
        Err(_) => false,
    };

    let upload_id = uuid::Uuid::new_v4().to_string();
    let total_bytes = bytes.len() as u64;

    if supports_v2 {
        upload_parallel_v2(
            daemon,
            host,
            &upload_id,
            file_name,
            &bytes,
            total_bytes,
            Arc::new(progress),
        )
        .await
    } else {
        let legacy_name =
            ferryx_foundation::util::legacy_safe_drop_file_name(&upload_id, file_name);
        upload_sequential_legacy(daemon, host, &upload_id, &legacy_name, &bytes, progress).await
    }
}

async fn upload_sequential_legacy<L: DaemonLifecycle, F>(
    daemon: &Arc<DaemonClient<L>>,
    host: &HostView,
    upload_id: &str,
    file_name: &str,
    bytes: &[u8],
    progress: F,
) -> Result<String, IpcError>
where
    F: Fn(u64),
{
    let chunks: Vec<&[u8]> = bytes.chunks(UPLOAD_CHUNK_BYTES).collect();
    let total_chunks = chunks.len() as u32;
    let mut final_remote_path = None;
    let mut sent = 0u64;

    for (index, chunk) in chunks.into_iter().enumerate() {
        let request = m::PasteUploadChunkRequest {
            request_id: uuid::Uuid::new_v4().to_string(),
            upload_id: upload_id.to_string(),
            file_name: file_name.to_string(),
            chunk_index: index as u32,
            total_chunks,
            data: base64::engine::general_purpose::STANDARD.encode(chunk),
            offset: None,
            total_bytes: None,
        };

        // A legacy host appends what it receives, so a chunk it may already hold is not repeated.
        let result = send_chunk(daemon, host, request, false).await?;
        sent += chunk.len() as u64;
        progress(sent);
        if let Some(path) = result.remote_path {
            final_remote_path = Some(path);
        }
    }

    final_remote_path
        .ok_or_else(|| IpcError::internal("Paired host did not return a finalized remote path"))
}

#[derive(Debug, Clone)]
pub struct ChunkSpec {
    pub index: u32,
    pub offset: u64,
    pub length: usize,
}

pub fn plan_chunks(total_bytes: usize, chunk_size: usize) -> Vec<ChunkSpec> {
    if total_bytes == 0 {
        return vec![];
    }
    let mut chunks = Vec::new();
    let mut offset = 0usize;
    let mut index = 0u32;
    while offset < total_bytes {
        let length = (total_bytes - offset).min(chunk_size);
        chunks.push(ChunkSpec {
            index,
            offset: offset as u64,
            length,
        });
        offset += length;
        index += 1;
    }
    chunks
}

pub fn is_retryable_client_error(err: &ClientError) -> bool {
    if let Some(ref m) = err.machine_error {
        if m.retryable {
            return true;
        }
        return matches!(
            m.code.as_str(),
            "CAPACITY_EXCEEDED"
                | "RATE_LIMITED"
                | "TIMEOUT"
                | "HOST_UNAVAILABLE"
                | "MACHINE_SERVICE_UNAVAILABLE"
        );
    }
    matches!(
        err.code.as_str(),
        "CAPACITY_EXCEEDED"
            | "RATE_LIMITED"
            | "TIMEOUT"
            | "HOST_UNAVAILABLE"
            | "MACHINE_SERVICE_UNAVAILABLE"
    ) || err.ambiguous
}

/// Whether the host refused the write before starting it because every slot was busy.
fn is_capacity_refusal(err: &ClientError) -> bool {
    let code = err.machine_error.as_ref().map_or(&err.code, |m| &m.code);
    code == "CAPACITY_EXCEEDED" && !err.ambiguous
}

/// When to send a failed chunk again; `None` gives up. A capacity refusal wrote nothing and
/// passes as other writes finish, so it is waited out by time; any other transient failure gets
/// [`MAX_CHUNK_RETRIES`] attempts, and only where the chunk may be repeated.
fn chunk_retry_delay(
    err: &ClientError,
    attempts: usize,
    elapsed: Duration,
    repeatable: bool,
) -> Option<Duration> {
    if is_capacity_refusal(err) {
        return (elapsed < CAPACITY_RETRY_WINDOW)
            .then(|| Duration::from_millis(100 * attempts.min(10) as u64));
    }
    (repeatable && attempts < MAX_CHUNK_RETRIES && is_retryable_client_error(err))
        .then(|| Duration::from_millis(100 * attempts as u64))
}

async fn send_chunk<L: DaemonLifecycle>(
    daemon: &Arc<DaemonClient<L>>,
    host: &HostView,
    mut request: m::PasteUploadChunkRequest,
    repeatable: bool,
) -> Result<m::PasteUploadChunkResult, IpcError> {
    let started = Instant::now();
    let mut attempts = 0usize;
    loop {
        attempts += 1;
        request.request_id = uuid::Uuid::new_v4().to_string();
        let result = {
            let _slot = CHUNK_SLOTS
                .acquire()
                .await
                .map_err(|_| IpcError::internal("Upload slots closed"))?;
            daemon
                .paired_host_operation(OperationRequest {
                    host_id: host.host_id.clone(),
                    generation: host.generation,
                    operation: Operation::PasteUploadChunk {
                        request: request.clone(),
                    },
                })
                .await
        };
        let err = match result {
            Ok(response) => {
                return match response.result {
                    OperationResult::PasteUploadChunk(result) => Ok(result),
                    _ => Err(IpcError::internal("Unexpected OperationResult kind")),
                }
            }
            Err(err) => err,
        };
        let Some(delay) = chunk_retry_delay(&err, attempts, started.elapsed(), repeatable) else {
            return Err(IpcError::internal(format!(
                "Paired chunk {} upload failed after {} attempts: {}: {:?}",
                request.chunk_index, attempts, err.code, err.machine_error
            )));
        };
        tokio::time::sleep(delay).await;
    }
}

async fn upload_parallel_v2<L: DaemonLifecycle, F>(
    daemon: &Arc<DaemonClient<L>>,
    host: &HostView,
    upload_id: &str,
    file_name: &str,
    bytes: &[u8],
    total_bytes: u64,
    progress: Arc<F>,
) -> Result<String, IpcError>
where
    F: Fn(u64) + Send + Sync + 'static,
{
    use futures_util::stream::{self, StreamExt};

    let chunk_specs = plan_chunks(bytes.len(), UPLOAD_CHUNK_BYTES);
    let total_chunks = chunk_specs.len() as u32;
    let sent_counter = Arc::new(AtomicU64::new(0));

    let stream = stream::iter(chunk_specs).map(|spec| {
        let daemon = daemon.clone();
        let host = host.clone();
        let upload_id = upload_id.to_string();
        let file_name = file_name.to_string();
        let chunk_data = bytes[spec.offset as usize..spec.offset as usize + spec.length].to_vec();
        let progress = progress.clone();
        let sent_counter = sent_counter.clone();

        async move {
            let request = m::PasteUploadChunkRequest {
                request_id: uuid::Uuid::new_v4().to_string(),
                upload_id,
                file_name,
                chunk_index: spec.index,
                total_chunks,
                data: base64::engine::general_purpose::STANDARD.encode(&chunk_data),
                offset: Some(spec.offset),
                total_bytes: Some(total_bytes),
            };
            let result = send_chunk(&daemon, &host, request, true).await?;
            let length = chunk_data.len() as u64;
            progress(sent_counter.fetch_add(length, Ordering::SeqCst) + length);
            Ok::<_, IpcError>(result.remote_path)
        }
    });

    let mut buffered = stream.buffer_unordered(PAIRED_UPLOAD_PARALLELISM);
    let mut final_remote_path = None;

    while let Some(result) = buffered.next().await {
        if let Some(p) = result? {
            final_remote_path = Some(p);
        }
    }

    final_remote_path.ok_or_else(|| {
        IpcError::internal("Paired host v2 did not return a finalized remote path on completion")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_chunks_divides_bytes_into_consecutive_offsets() {
        let specs = plan_chunks(100, 32);
        assert_eq!(specs.len(), 4);
        assert_eq!(specs[0].offset, 0);
        assert_eq!(specs[0].length, 32);
        assert_eq!(specs[1].offset, 32);
        assert_eq!(specs[1].length, 32);
        assert_eq!(specs[2].offset, 64);
        assert_eq!(specs[2].length, 32);
        assert_eq!(specs[3].offset, 96);
        assert_eq!(specs[3].length, 4);

        assert_eq!(plan_chunks(0, 32).len(), 0);
        assert_eq!(plan_chunks(32, 32).len(), 1);
    }

    #[test]
    fn is_retryable_client_error_identifies_transient_and_rejects_definitive() {
        let retryable_machine = ClientError {
            code: "CAPACITY_EXCEEDED".into(),
            machine_error: Some(Box::new(m::MachineError {
                code: "CAPACITY_EXCEEDED".into(),
                message: "busy".into(),
                retryable: true,
                request_id: "req-1".into(),
                details: serde_json::Map::new(),
            })),
            request_id: None,
            ambiguous: false,
        };
        assert!(is_retryable_client_error(&retryable_machine));

        let fatal = ClientError {
            code: "UNAUTHORIZED".into(),
            machine_error: Some(Box::new(m::MachineError {
                code: "UNAUTHORIZED".into(),
                message: "denied".into(),
                retryable: false,
                request_id: "req-2".into(),
                details: serde_json::Map::new(),
            })),
            request_id: None,
            ambiguous: false,
        };
        assert!(!is_retryable_client_error(&fatal));

        let ambiguous_transport = ClientError {
            code: "HOST_UNAVAILABLE".into(),
            machine_error: None,
            request_id: Some("req-3".into()),
            ambiguous: true,
        };
        assert!(is_retryable_client_error(&ambiguous_transport));
    }

    #[test]
    fn a_full_host_is_waited_out_and_a_legacy_chunk_is_never_repeated() {
        let error = |code: &str, ambiguous| ClientError {
            code: code.into(),
            machine_error: None,
            request_id: None,
            ambiguous,
        };
        let full = error("CAPACITY_EXCEEDED", false);
        let late = CAPACITY_RETRY_WINDOW - Duration::from_millis(1);
        for repeatable in [true, false] {
            assert!(chunk_retry_delay(&full, MAX_CHUNK_RETRIES * 4, late, repeatable).is_some());
            assert!(chunk_retry_delay(&full, 1, CAPACITY_RETRY_WINDOW, repeatable).is_none());
        }
        let lost = error("HOST_UNAVAILABLE", true);
        assert!(chunk_retry_delay(&lost, 1, Duration::ZERO, true).is_some());
        assert!(chunk_retry_delay(&lost, MAX_CHUNK_RETRIES, Duration::ZERO, true).is_none());
        assert!(chunk_retry_delay(&lost, 1, Duration::ZERO, false).is_none());
    }

    #[test]
    fn paste_upload_chunk_fits_the_forwarded_body_cap() {
        let request = ferryx_daemon_client::remote::machine_protocol::PasteUploadChunkRequest {
            request_id: "3941b9de-b16d-4d9a-ae0a-118f90fd91f4".into(),
            upload_id: "3941b9de-b16d-4d9a-ae0a-118f90fd91f5".into(),
            file_name: "x".repeat(255),
            chunk_index: u32::MAX,
            total_chunks: u32::MAX,
            data: base64::Engine::encode(
                &base64::engine::general_purpose::STANDARD,
                vec![0u8; UPLOAD_CHUNK_BYTES],
            ),
            offset: Some(u64::MAX),
            total_bytes: Some(u64::MAX),
        };
        assert!(serde_json::to_vec(&request).unwrap().len() < 64 * 1024);
    }
}
