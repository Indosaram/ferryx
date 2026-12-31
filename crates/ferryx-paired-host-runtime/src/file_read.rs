//! Paired-host file read: host-side range serving and desktop-side chunked fetch into the
//! remote-file cache. The peer already holds terminal control of the host, so this adds no
//! authority beyond what the terminal grants; admission matches paste-upload.
use crate::client::{ClientError, Operation, OperationRequest, OperationResult};
use base64::Engine as _;
use ferryx_daemon_client::daemon::client::{DaemonClient, DaemonLifecycle};
pub use ferryx_daemon_client::paired_host::file_read::PAIRED_FILE_READ_CAPABILITY;
use ferryx_daemon_client::remote::machine_protocol as m;
use ferryx_foundation::blocking::run_blocking;
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use ferryx_foundation::scoped_contracts::Epoch;
use std::future::Future;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

/// Advertised by a local daemon whose protocol carries [Operation::FileRead].
pub const PAIRED_FILE_READ_PROXY_CAPABILITY: &str = "pairedFileReadProxyV1";
const MAX_PATH_CHARS: usize = 4096;

/// Typed host-side refusal; `code()` is the machine error code put on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostReadError {
    InvalidRequest,
    InvalidPath,
    NotFound,
    NotRegularFile,
    TooLarge,
    Denied,
    Unavailable,
}

impl HostReadError {
    pub fn code(self) -> &'static str {
        match self {
            Self::InvalidRequest => "INVALID_REQUEST",
            Self::InvalidPath => "INVALID_PATH",
            Self::NotFound => "NOT_FOUND",
            Self::NotRegularFile => "UNSUPPORTED_PATH",
            Self::TooLarge => "PAYLOAD_TOO_LARGE",
            Self::Denied => "PERMISSION_DENIED",
            Self::Unavailable => "MACHINE_SERVICE_UNAVAILABLE",
        }
    }
    pub fn status(self) -> u16 {
        match self {
            Self::InvalidRequest | Self::InvalidPath | Self::NotRegularFile => 400,
            Self::NotFound => 404,
            Self::TooLarge => 413,
            Self::Denied => 403,
            Self::Unavailable => 503,
        }
    }
}

fn io_error(error: std::io::Error) -> HostReadError {
    match error.kind() {
        std::io::ErrorKind::NotFound => HostReadError::NotFound,
        std::io::ErrorKind::PermissionDenied => HostReadError::Denied,
        _ => HostReadError::Unavailable,
    }
}

/// True when `path` needs no base directory: `~`, `~/...`, or absolute.
pub fn is_home_or_absolute(path: &str) -> bool {
    path == "~" || path.starts_with("~/") || Path::new(path).is_absolute()
}

/// Lexically resolves a terminal path token on the host. `~` expands to `home`; a relative
/// path joins `cwd` (must be absolute) or else `session_base`; `..` may not climb above root.
pub fn resolve_host_path(
    input: &str,
    cwd: Option<&str>,
    home: Option<&Path>,
    session_base: Option<&Path>,
) -> Result<PathBuf, HostReadError> {
    if input.is_empty() || input.len() > MAX_PATH_CHARS || input.chars().any(char::is_control) {
        return Err(HostReadError::InvalidPath);
    }
    let joined = if input == "~" || input.starts_with("~/") {
        let home = home.ok_or(HostReadError::Unavailable)?;
        home.join(input[1..].trim_start_matches('/'))
    } else if Path::new(input).is_absolute() {
        PathBuf::from(input)
    } else {
        let base = match cwd {
            Some(c) => {
                let c = Path::new(c);
                if !c.is_absolute() || c.to_str().is_some_and(|s| s.chars().any(char::is_control)) {
                    return Err(HostReadError::InvalidPath);
                }
                c.to_path_buf()
            }
            None => session_base
                .ok_or(HostReadError::InvalidPath)?
                .to_path_buf(),
        };
        base.join(input)
    };
    let mut out = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => out.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    return Err(HostReadError::InvalidPath);
                }
                out.pop();
            }
            Component::Normal(part) => out.push(part),
        }
    }
    if !out.is_absolute() {
        return Err(HostReadError::InvalidPath);
    }
    Ok(out)
}

/// Serves one chunk; call only on a blocking worker. Reads exactly the requested range.
pub fn serve_host_read(
    request: &m::FileReadRequest,
    home: Option<&Path>,
    session_base: Option<&Path>,
) -> Result<m::FileReadResult, HostReadError> {
    if request.length == 0 || request.length > m::FILE_READ_CHUNK_MAX_BYTES {
        return Err(HostReadError::InvalidRequest);
    }
    let path = resolve_host_path(&request.path, request.cwd.as_deref(), home, session_base)?;
    let resolved_path = path.to_str().ok_or(HostReadError::InvalidPath)?.to_string();
    if request.copy
        && std::fs::symlink_metadata(&path)
            .map_err(io_error)?
            .file_type()
            .is_symlink()
    {
        return Err(HostReadError::NotRegularFile);
    }
    // Refuse FIFOs, devices and directories before open(): opening a FIFO for read blocks
    // until a writer appears, which would pin this blocking worker forever.
    if !std::fs::metadata(&path).map_err(io_error)?.is_file() {
        return Err(HostReadError::NotRegularFile);
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        // Closes the stat/open race: a path swapped to a FIFO still opens without blocking,
        // and the fstat below refuses it. Regular files ignore O_NONBLOCK.
        use std::os::unix::fs::OpenOptionsExt;
        // A copy also refuses a path swapped to a symlink after the check above.
        options.custom_flags(libc::O_NONBLOCK | if request.copy { libc::O_NOFOLLOW } else { 0 });
    }
    #[cfg(windows)]
    if request.copy {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_OPEN_REPARSE_POINT: open a link itself, so the fstat below refuses it.
        options.custom_flags(0x0020_0000);
    }
    let mut file = options.open(&path).map_err(|error| {
        #[cfg(unix)]
        if request.copy && error.raw_os_error() == Some(libc::ELOOP) {
            return HostReadError::NotRegularFile;
        }
        io_error(error)
    })?;
    let meta = file.metadata().map_err(io_error)?;
    if !meta.is_file() {
        return Err(HostReadError::NotRegularFile);
    }
    let total_bytes = meta.len();
    let version = content_version(&meta);
    if !request.copy
        && !request.stream
        && total_bytes > ferryx_foundation::remote_file_cache::REMOTE_FILE_MAX_BYTES as u64
    {
        return Err(HostReadError::TooLarge);
    }
    if request.offset > total_bytes {
        return Err(HostReadError::InvalidRequest);
    }
    file.seek(SeekFrom::Start(request.offset))
        .map_err(io_error)?;
    let want = (total_bytes - request.offset).min(u64::from(request.length));
    let mut data = Vec::with_capacity(want as usize);
    file.take(want).read_to_end(&mut data).map_err(io_error)?;
    let end = request.offset + data.len() as u64;
    Ok(m::FileReadResult {
        resolved_path,
        total_bytes,
        offset: request.offset,
        data: base64::engine::general_purpose::STANDARD.encode(&data),
        eof: end >= total_bytes,
        version,
    })
}

/// Stamp for one file's content identity: size, mtime nanos and (on unix) device/inode.
pub fn content_version(meta: &std::fs::Metadata) -> String {
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        format!("{}-{}-{}-{}", meta.len(), mtime, meta.dev(), meta.ino())
    }
    #[cfg(not(unix))]
    {
        format!("{}-{}", meta.len(), mtime)
    }
}

fn invalid_response(message: &str) -> IpcError {
    IpcError::new(IpcErrorCode::PairedHostInvalidResponse, message.to_string())
        .with_details(serde_json::json!({ "reason": "pairedFileReadInvalidResponse" }))
}

/// Keeps only a cwd the host can anchor on (absolute on either platform) and refuses a
/// relative token that has neither such a cwd nor a host session whose live cwd the host
/// can read: the host would otherwise answer with a misleading invalid-path refusal, and
/// the UI must be able to say that the terminal's directory is unknown.
pub fn admit_paired_cwd(
    path: &str,
    cwd: Option<String>,
    session_id: Option<&str>,
) -> Result<Option<String>, IpcError> {
    // The host may run another OS than this desktop, so absolute means absolute on either.
    let any_absolute = |p: &str| {
        let b = p.as_bytes();
        Path::new(p).is_absolute()
            || p.starts_with('/')
            || p.starts_with("\\\\")
            || (b.len() >= 3
                && b[0].is_ascii_alphabetic()
                && b[1] == b':'
                && matches!(b[2], b'\\' | b'/'))
    };
    let cwd = cwd.filter(|c| any_absolute(c));
    if cwd.is_none() && session_id.is_none() && !is_home_or_absolute(path) && !any_absolute(path) {
        return Err(IpcError::new(
            IpcErrorCode::InvalidRequest,
            "The paired terminal's current directory is unknown, so a relative path cannot be resolved",
        )
        .with_details(serde_json::json!({ "reason": "remoteCwdUnknown" })));
    }
    Ok(cwd)
}

/// Maximum number of `FileRead` chunk RPCs kept in flight concurrently after chunk 0
/// establishes the file's total length, version stamp, and chunk stride.
const FILE_READ_PIPELINE_DEPTH: usize = 12;

/// Pulls pages from `fetch(offset)` until eof and returns (resolved path, bytes). Every page
/// must continue at the requested offset with a stable path and size within `max_bytes`.
pub async fn read_all_chunks<F, Fut>(
    mut fetch: F,
    max_bytes: usize,
) -> Result<(String, Vec<u8>), IpcError>
where
    F: FnMut(u64) -> Fut,
    Fut: Future<Output = Result<m::FileReadResult, IpcError>>,
{
    use futures_util::stream::{self, StreamExt as _};

    // Fetch page 0 first to validate the file size limit and discover the host's chunk stride.
    let first = fetch(0).await?;
    if first.offset != 0 {
        return Err(invalid_response("paired host answered a different offset"));
    }
    ferryx_foundation::remote_file_cache::ensure_within_limit_u64(
        first.total_bytes,
        max_bytes,
    )?;
    let resolved_path = first.resolved_path;
    let total = first.total_bytes;
    let version = first.version;
    let first_chunk = base64::engine::general_purpose::STANDARD
        .decode(&first.data)
        .map_err(|_| invalid_response("paired host sent invalid base64"))?;
    if first_chunk.is_empty() && !first.eof {
        return Err(invalid_response("paired host made no progress"));
    }
    if first_chunk.len() as u64 > total {
        return Err(invalid_response(
            "paired host sent more bytes than the file holds",
        ));
    }
    if first.eof {
        if first_chunk.len() as u64 != total {
            return Err(invalid_response("paired file ended before its stated size"));
        }
        return Ok((resolved_path, first_chunk));
    }

    let stride = first_chunk.len() as u64;
    let mut bytes = Vec::with_capacity(total as usize);
    bytes.extend_from_slice(&first_chunk);

    // Pipeline remaining offsets in order up to `FILE_READ_PIPELINE_DEPTH` concurrent requests.
    let mut next_offset = bytes.len() as u64;
    let mut offsets = Vec::new();
    while next_offset < total {
        offsets.push(next_offset);
        next_offset = next_offset.saturating_add(stride);
    }

    {
        let mut pipelined = stream::iter(offsets)
            .map(|offset| {
                let fut = fetch(offset);
                async move { (offset, fut.await) }
            })
            .buffered(FILE_READ_PIPELINE_DEPTH);
        while let Some((expected_offset, page_result)) = pipelined.next().await {
            let page = page_result?;
            if page.offset != expected_offset {
                return Err(invalid_response("paired host answered a different offset"));
            }
            if page.resolved_path != resolved_path
                || page.total_bytes != total
                || page.version != version
            {
                return Err(invalid_response(
                    "paired file changed while it was being read",
                ));
            }
            let chunk = base64::engine::general_purpose::STANDARD
                .decode(&page.data)
                .map_err(|_| invalid_response("paired host sent invalid base64"))?;
            if chunk.is_empty() && !page.eof {
                return Err(invalid_response("paired host made no progress"));
            }
            bytes.extend_from_slice(&chunk);
            if bytes.len() as u64 > total {
                return Err(invalid_response(
                    "paired host sent more bytes than the file holds",
                ));
            }
            if page.eof {
                if bytes.len() as u64 != total {
                    return Err(invalid_response("paired file ended before its stated size"));
                }
                return Ok((resolved_path, bytes));
            }
            let expected_end = expected_offset.saturating_add(stride).min(total);
            if bytes.len() as u64 != expected_end {
                // A non-EOF page returned fewer bytes than the initial stride; drop the
                // pre-scheduled pipeline and finish sequentially from the actual cursor.
                break;
            }
        }
    }

    // Sequential fallback for variable-stride hosts or a final page that did not set `eof`.
    loop {
        let offset = bytes.len() as u64;
        let page = fetch(offset).await?;
        if page.offset != offset {
            return Err(invalid_response("paired host answered a different offset"));
        }
        if page.resolved_path != resolved_path
            || page.total_bytes != total
            || page.version != version
        {
            return Err(invalid_response(
                "paired file changed while it was being read",
            ));
        }
        let chunk = base64::engine::general_purpose::STANDARD
            .decode(&page.data)
            .map_err(|_| invalid_response("paired host sent invalid base64"))?;
        if chunk.is_empty() && !page.eof {
            return Err(invalid_response("paired host made no progress"));
        }
        bytes.extend_from_slice(&chunk);
        if bytes.len() as u64 > total {
            return Err(invalid_response(
                "paired host sent more bytes than the file holds",
            ));
        }
        if page.eof {
            if bytes.len() as u64 != total {
                return Err(invalid_response("paired file ended before its stated size"));
            }
            return Ok((resolved_path, bytes));
        }
    }
}

fn client_error(error: ClientError) -> IpcError {
    // A bodyless 403 never came from the host's file-read handler (its refusals carry a
    // typed envelope); it is a relay or host that does not admit this route yet.
    let bodyless_403 = error.code == "PERMISSION_DENIED"
        && error.machine_error.as_ref().is_some_and(|e| {
            e.request_id.is_empty()
                && e.details.get("httpStatus").and_then(|v| v.as_u64()) == Some(403)
        });
    if bodyless_403 {
        return IpcError::new(
            IpcErrorCode::Unsupported,
            "The paired host or its relay must be updated before it can serve terminal file links",
        )
        .with_details(serde_json::json!({ "reason": "pairedHostNeedsUpdate", "httpStatus": 403 }));
    }
    let code = if error.code == "REMOTE_CWD_UNKNOWN" {
        IpcErrorCode::InvalidRequest
    } else {
        IpcErrorCode::from_code_str(&error.code)
    };
    let reason = match error.code.as_str() {
        "NOT_FOUND" => "remoteFileMissing",
        "PAYLOAD_TOO_LARGE" => "remoteFileTooLarge",
        "UNSUPPORTED_PATH" => "remoteFileNotRegular",
        "INVALID_PATH" => "invalidRemotePath",
        "REMOTE_CWD_UNKNOWN" => "remoteCwdUnknown",
        _ => "pairedFileReadFailed",
    };
    let mut details = serde_json::json!({ "reason": reason, "pairedCode": error.code });
    if error.code == "PAYLOAD_TOO_LARGE" {
        if let Some(obj) = details.as_object_mut() {
            obj.insert(
                "maxBytes".to_string(),
                serde_json::json!(ferryx_foundation::remote_file_cache::REMOTE_FILE_MAX_BYTES),
            );
        }
    }
    IpcError::new(
        code,
        format!("Paired host file read failed: {}", error.code),
    )
    .with_details(details)
}

/// Refuses before paging when the running daemon predates the FileRead proxy operation.
async fn ensure_daemon_proxies_file_read<L: DaemonLifecycle>(
    daemon: &DaemonClient<L>,
) -> Result<(), IpcError> {
    let capabilities = daemon.paired_daemon_capabilities().await.map_err(|error| {
        IpcError::new(
            IpcErrorCode::from_code_str(&error.code),
            format!("Paired daemon capability query failed: {}", error.code),
        )
        .with_details(
            serde_json::json!({ "reason": "pairedFileReadFailed", "pairedCode": error.code }),
        )
    })?;
    if capabilities
        .iter()
        .any(|c| c == PAIRED_FILE_READ_PROXY_CAPABILITY)
    {
        return Ok(());
    }
    Err(IpcError::new(
        IpcErrorCode::Unsupported,
        "The background daemon must be restarted before it can fetch paired terminal file links",
    )
    .with_details(serde_json::json!({ "reason": "daemonNeedsRestart" })))
}

/// Error returned by [`PairedRemoteFileReader::read_range`].
#[derive(Debug)]
pub enum PairedRangeError {
    /// The remote file's size, path, or content version changed since open.
    Changed,
    /// Underlying transport, permission, or protocol failure.
    Ipc(IpcError),
}

/// Random-access streaming reader for one regular file on a paired host.
///
/// Requests bounded `<= FILE_READ_CHUNK_MAX_BYTES` pages with `stream: true`, and falls back
/// automatically to `copy: true` when talking to an older host that rejects >8 MiB reads without
/// `copy`. Never buffers the entire file in memory.
pub struct PairedRemoteFileReader<L: DaemonLifecycle> {
    daemon: Arc<DaemonClient<L>>,
    host_id: String,
    generation: Epoch,
    session_id: Option<String>,
    cwd: Option<String>,
    request_path: String,
    resolved_path: String,
    total_bytes: u64,
    version: String,
    use_copy_fallback: bool,
}

/// Initial open result: the random-access reader plus the first chunk already fetched during probe.
pub struct PairedRemoteFileOpen<L: DaemonLifecycle> {
    pub reader: PairedRemoteFileReader<L>,
    pub initial_chunk: Vec<u8>,
}

async fn execute_paired_page<L: DaemonLifecycle>(
    daemon: &Arc<DaemonClient<L>>,
    host_id: &str,
    generation: Epoch,
    session_id: Option<String>,
    cwd: Option<String>,
    path: String,
    offset: u64,
    length: u32,
    copy: bool,
    stream: bool,
) -> Result<m::FileReadResult, IpcError> {
    let request = m::FileReadRequest {
        request_id: uuid::Uuid::new_v4().to_string(),
        session_id,
        cwd,
        path,
        offset,
        length,
        copy,
        stream,
    };
    let operation = OperationRequest {
        host_id: host_id.to_owned(),
        generation,
        operation: Operation::FileRead { request },
    };
    match daemon
        .paired_host_operation(operation)
        .await
        .map_err(client_error)?
        .result
    {
        OperationResult::FileRead(page) => Ok(page),
        _ => Err(invalid_response(
            "paired host answered a different operation",
        )),
    }
}

impl<L: DaemonLifecycle> PairedRemoteFileReader<L> {
    /// Resolves `workspace_id`, checks capabilities, probes page 0, and returns a streaming reader.
    pub async fn open_workspace(
        daemon: &Arc<DaemonClient<L>>,
        data_dir: &Path,
        workspace_id: &str,
        session_id: Option<String>,
        cwd: Option<String>,
        path: String,
    ) -> Result<PairedRemoteFileOpen<L>, IpcError> {
        let cwd = admit_paired_cwd(&path, cwd, session_id.as_deref())?;
        let host = crate::upload::resolve_paired_host(daemon, data_dir, workspace_id).await?;
        ensure_daemon_proxies_file_read(daemon).await?;
        let caps = daemon
            .paired_host_operation(OperationRequest {
                host_id: host.host_id.clone(),
                generation: host.generation,
                operation: Operation::Capabilities,
            })
            .await
            .map_err(client_error)?;
        let supported = matches!(&caps.result, OperationResult::Capabilities(c)
            if c.capabilities.iter().any(|v| v == PAIRED_FILE_READ_CAPABILITY));
        if !supported {
            return Err(IpcError::new(
                IpcErrorCode::Unsupported,
                "The paired host must be updated before it can serve terminal file links",
            )
            .with_details(serde_json::json!({ "reason": "pairedHostNeedsUpdate" })));
        }
        Self::open_host(
            Arc::clone(daemon),
            host.host_id,
            host.generation,
            session_id,
            cwd,
            path,
        )
        .await
    }

    /// Probes page 0 directly against `(host_id, generation)`.
    pub async fn open_host(
        daemon: Arc<DaemonClient<L>>,
        host_id: String,
        generation: Epoch,
        session_id: Option<String>,
        cwd: Option<String>,
        path: String,
    ) -> Result<PairedRemoteFileOpen<L>, IpcError> {
        let mut use_copy_fallback = false;
        let first = match execute_paired_page(
            &daemon,
            &host_id,
            generation,
            session_id.clone(),
            cwd.clone(),
            path.clone(),
            0,
            m::FILE_READ_CHUNK_MAX_BYTES,
            false,
            true,
        )
        .await
        {
            Ok(page) => page,
            Err(err) if err.code == IpcErrorCode::PayloadTooLarge => {
                // Older paired hosts do not recognize `stream: true` and cap `copy: false` at
                // 8 MiB. Retry with `copy: true`, which older hosts already accept for unbounded
                // ranged reads of regular files.
                use_copy_fallback = true;
                match execute_paired_page(
                    &daemon,
                    &host_id,
                    generation,
                    session_id.clone(),
                    cwd.clone(),
                    path.clone(),
                    0,
                    m::FILE_READ_CHUNK_MAX_BYTES,
                    true,
                    false,
                )
                .await
                {
                    Ok(page) => page,
                    Err(copy_err)
                        if copy_err
                            .details
                            .as_ref()
                            .and_then(|d| d.get("reason"))
                            .and_then(|v| v.as_str())
                            == Some("remoteFileNotRegular") =>
                    {
                        return Err(IpcError::new(
                            IpcErrorCode::Unsupported,
                            "Update Ferryx on the paired host to stream large symlinked files",
                        )
                        .with_details(serde_json::json!({ "reason": "pairedHostNeedsUpdate" })));
                    }
                    Err(copy_err) => return Err(copy_err),
                }
            }
            Err(err) => return Err(err),
        };
        if first.offset != 0 {
            return Err(invalid_response("paired host answered a different offset"));
        }
        let initial_chunk = base64::engine::general_purpose::STANDARD
            .decode(&first.data)
            .map_err(|_| invalid_response("paired host sent invalid base64"))?;
        if initial_chunk.len() as u64 > first.total_bytes {
            return Err(invalid_response(
                "paired host sent more bytes than the file holds",
            ));
        }
        if initial_chunk.is_empty() && !first.eof && first.total_bytes > 0 {
            return Err(invalid_response("paired host made no progress"));
        }
        if first.eof && initial_chunk.len() as u64 != first.total_bytes {
            return Err(invalid_response("paired file ended before its stated size"));
        }
        let reader = Self {
            daemon,
            host_id,
            generation,
            session_id,
            cwd,
            request_path: path,
            resolved_path: first.resolved_path,
            total_bytes: first.total_bytes,
            version: first.version,
            use_copy_fallback,
        };
        Ok(PairedRemoteFileOpen {
            reader,
            initial_chunk,
        })
    }

    pub fn resolved_path(&self) -> &str {
        &self.resolved_path
    }

    pub fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    /// Reads up to `len` bytes starting at `offset`, clamping to `total_bytes`.
    pub async fn read_range(&self, offset: u64, len: usize) -> Result<Vec<u8>, PairedRangeError> {
        if offset >= self.total_bytes || len == 0 {
            return Ok(Vec::new());
        }
        let target_len = (self.total_bytes - offset).min(len as u64) as usize;
        let mut out = Vec::with_capacity(target_len);
        let mut cursor = offset;
        while out.len() < target_len {
            let want = (target_len - out.len()).min(m::FILE_READ_CHUNK_MAX_BYTES as usize) as u32;
            let page = execute_paired_page(
                &self.daemon,
                &self.host_id,
                self.generation,
                self.session_id.clone(),
                self.cwd.clone(),
                self.request_path.clone(),
                cursor,
                want,
                self.use_copy_fallback,
                !self.use_copy_fallback,
            )
            .await
            .map_err(|err| {
                if err.code == IpcErrorCode::NotFound
                    || (!self.use_copy_fallback && err.code == IpcErrorCode::PayloadTooLarge)
                {
                    PairedRangeError::Changed
                } else {
                    PairedRangeError::Ipc(err)
                }
            })?;
            if page.offset != cursor {
                return Err(PairedRangeError::Ipc(invalid_response(
                    "paired host answered a different offset",
                )));
            }
            if page.resolved_path != self.resolved_path
                || page.total_bytes != self.total_bytes
                || (!self.version.is_empty() && page.version != self.version)
            {
                return Err(PairedRangeError::Changed);
            }
            let chunk = base64::engine::general_purpose::STANDARD
                .decode(&page.data)
                .map_err(|_| {
                    PairedRangeError::Ipc(invalid_response("paired host sent invalid base64"))
                })?;
            if chunk.len() > want as usize {
                return Err(PairedRangeError::Ipc(invalid_response(
                    "paired host sent more bytes than requested",
                )));
            }
            if chunk.is_empty() {
                if page.eof {
                    break;
                }
                return Err(PairedRangeError::Ipc(invalid_response(
                    "paired host made no progress",
                )));
            }
            cursor += chunk.len() as u64;
            out.extend_from_slice(&chunk);
            if page.eof {
                break;
            }
        }
        Ok(out)
    }

    /// Probes whether the remote file has been modified or removed since open.
    pub async fn has_changed(&self) -> Result<bool, IpcError> {
        let probe = execute_paired_page(
            &self.daemon,
            &self.host_id,
            self.generation,
            self.session_id.clone(),
            self.cwd.clone(),
            self.request_path.clone(),
            0,
            1,
            self.use_copy_fallback,
            !self.use_copy_fallback,
        )
        .await;
        match probe {
            Ok(page) => Ok(page.resolved_path != self.resolved_path
                || page.total_bytes != self.total_bytes
                || (!self.version.is_empty() && page.version != self.version)),
            Err(err)
                if err.code == IpcErrorCode::NotFound
                    || (!self.use_copy_fallback && err.code == IpcErrorCode::PayloadTooLarge) =>
            {
                Ok(true)
            }
            Err(err) => Err(err),
        }
    }
}

/// Destination mode for unbounded streaming downloads from a remote host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteDownloadDestination {
    /// Save into the quarantined remote-files cache (for external open / editor handoff).
    Cache,
    /// Save into the user's Downloads directory with a unique filename.
    Downloads,
}

async fn stream_open_reader_to_disk<L: DaemonLifecycle>(
    open: PairedRemoteFileOpen<L>,
    workspace_id: &str,
    cache_root: &Path,
    download_dir: Option<&Path>,
    destination: RemoteDownloadDestination,
) -> Result<(PathBuf, String, u64), IpcError> {
    let resolved_path = open.reader.resolved_path().to_string();
    let total_bytes = open.reader.total_bytes();
    let cache_target = ferryx_foundation::remote_file_cache::remote_cache_path(
        cache_root,
        workspace_id,
        &resolved_path,
    );
    let download_dir_buf = download_dir.map(Path::to_path_buf);

    let (temp_path, file) = {
        let cache_target = cache_target.clone();
        let download_dir_buf = download_dir_buf.clone();
        run_blocking(move || match destination {
            RemoteDownloadDestination::Cache => {
                ferryx_foundation::remote_file_cache::open_cache_temp_file(&cache_target)
            }
            RemoteDownloadDestination::Downloads => {
                let dir = download_dir_buf.ok_or_else(|| {
                    IpcError::new(
                        IpcErrorCode::IoError,
                        "Downloads directory is unavailable".to_string(),
                    )
                })?;
                ferryx_foundation::remote_file_cache::open_download_temp_file(&dir)
            }
        })
        .await?
    };

    // Declare guard before `file` so cancellation/drop closes the handle before unlinking.
    let mut temp_guard = ferryx_foundation::remote_file_cache::TempFileGuard::new(temp_path.clone());
    let mut file = Some(file);
    let mut written: u64 = 0;

    async fn write_download_chunk(
        file_slot: &mut Option<std::fs::File>,
        chunk: Vec<u8>,
    ) -> Result<(), IpcError> {
        use std::io::Write;
        let mut handle = file_slot.take().ok_or_else(|| {
            IpcError::new(
                IpcErrorCode::IoError,
                "Download file handle was unexpectedly closed".to_string(),
            )
        })?;
        let res = run_blocking(move || {
            handle.write_all(&chunk).map_err(|e| {
                IpcError::new(
                    IpcErrorCode::IoError,
                    format!("Failed to write downloaded remote file: {e}"),
                )
            })?;
            Ok(handle)
        })
        .await;
        match res {
            Ok(handle) => {
                *file_slot = Some(handle);
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    let stream_res: Result<(), IpcError> = async {
        if !open.initial_chunk.is_empty() {
            written += open.initial_chunk.len() as u64;
            write_download_chunk(&mut file, open.initial_chunk).await?;
        }
        while written < total_bytes {
            let chunk = open
                .reader
                .read_range(written, m::FILE_READ_CHUNK_MAX_BYTES as usize)
                .await
                .map_err(|err| match err {
                    PairedRangeError::Changed => {
                        invalid_response("paired file changed while it was being read")
                    }
                    PairedRangeError::Ipc(e) => e,
                })?;
            if chunk.is_empty() {
                return Err(invalid_response("paired file ended before its stated size"));
            }
            written += chunk.len() as u64;
            if written > total_bytes {
                return Err(invalid_response(
                    "paired host sent more bytes than the file holds",
                ));
            }
            write_download_chunk(&mut file, chunk).await?;
        }
        if let Some(handle) = file.take() {
            run_blocking(move || {
                handle.sync_all().map_err(|e| {
                    IpcError::new(
                        IpcErrorCode::IoError,
                        format!("Failed to flush downloaded remote file: {e}"),
                    )
                })
            })
            .await?;
        }
        Ok(())
    }
    .await;

    if let Err(err) = stream_res {
        drop(file);
        return Err(err);
    }

    temp_guard.disarm();
    let final_path = {
        let resolved = resolved_path.clone();
        run_blocking(move || match destination {
            RemoteDownloadDestination::Cache => {
                ferryx_foundation::remote_file_cache::publish_cache_temp_file(
                    &cache_target,
                    &temp_path,
                )
            }
            RemoteDownloadDestination::Downloads => {
                let dir = download_dir_buf.ok_or_else(|| {
                    IpcError::new(
                        IpcErrorCode::IoError,
                        "Downloads directory is unavailable".to_string(),
                    )
                })?;
                ferryx_foundation::remote_file_cache::publish_download_temp_file(
                    &dir,
                    &resolved,
                    &temp_path,
                )
            }
        })
        .await?
    };

    Ok((final_path, resolved_path, written))
}

/// Streams a paired-host file directly to disk (Downloads or quarantined cache) with no whole-file
/// size cap and constant memory usage.
pub async fn download_paired_file<L: DaemonLifecycle>(
    daemon: &Arc<DaemonClient<L>>,
    data_dir: &Path,
    cache_root: &Path,
    download_dir: Option<&Path>,
    workspace_id: &str,
    session_id: Option<String>,
    cwd: Option<String>,
    path: String,
    destination: RemoteDownloadDestination,
) -> Result<(PathBuf, String, u64), IpcError> {
    let open = PairedRemoteFileReader::open_workspace(
        daemon,
        data_dir,
        workspace_id,
        session_id,
        cwd,
        path,
    )
    .await?;
    stream_open_reader_to_disk(open, workspace_id, cache_root, download_dir, destination).await
}

/// Streams a paired-host file directly to `download_dir` by `(host_id, generation)` without
/// requiring a workspace record and with no 8 MiB ceiling (used by Remote Desktop file download).
pub async fn download_paired_file_by_host<L: DaemonLifecycle>(
    daemon: &Arc<DaemonClient<L>>,
    host_id: &str,
    generation: Epoch,
    path: &str,
    cache_root: &Path,
    download_dir: &Path,
) -> Result<(PathBuf, String, u64), IpcError> {
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_PATH_CHARS {
        return Err(IpcError::new(
            IpcErrorCode::InvalidRequest,
            "Enter an absolute or home-relative (~/) remote file path",
        ));
    }
    let open = PairedRemoteFileReader::open_host(
        Arc::clone(daemon),
        host_id.to_owned(),
        generation,
        None,
        None,
        trimmed.to_owned(),
    )
    .await?;
    stream_open_reader_to_disk(
        open,
        host_id,
        cache_root,
        Some(download_dir),
        RemoteDownloadDestination::Downloads,
    )
    .await
}

/// Fetches `path` from the paired host behind `workspace_id` into the remote-files cache.
/// `session_id` must already be the HOST-side session id. Returns (local, remote, length).
pub async fn fetch_paired_file<L: DaemonLifecycle>(
    daemon: &Arc<DaemonClient<L>>,
    data_dir: &Path,
    cache_root: &Path,
    workspace_id: &str,
    session_id: Option<String>,
    cwd: Option<String>,
    path: String,
) -> Result<(PathBuf, String, u64), IpcError> {
    let cwd = admit_paired_cwd(&path, cwd, session_id.as_deref())?;
    let host = crate::upload::resolve_paired_host(daemon, data_dir, workspace_id).await?;
    ensure_daemon_proxies_file_read(daemon).await?;
    let caps = daemon
        .paired_host_operation(OperationRequest {
            host_id: host.host_id.clone(),
            generation: host.generation,
            operation: Operation::Capabilities,
        })
        .await
        .map_err(client_error)?;
    let supported = matches!(&caps.result, OperationResult::Capabilities(c)
        if c.capabilities.iter().any(|v| v == PAIRED_FILE_READ_CAPABILITY));
    if !supported {
        return Err(IpcError::new(
            IpcErrorCode::Unsupported,
            "The paired host must be updated before it can serve terminal file links",
        )
        .with_details(serde_json::json!({ "reason": "pairedHostNeedsUpdate" })));
    }
    let max_bytes = ferryx_foundation::remote_file_cache::remote_fetch_limit_for_path(&path);
    let allow_above_legacy =
        max_bytes > ferryx_foundation::remote_file_cache::REMOTE_FILE_MAX_BYTES;
    let use_copy_fallback = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (remote_path, bytes) = read_all_chunks(
        |offset| {
            let daemon = Arc::clone(daemon);
            let host_id = host.host_id.clone();
            let generation = host.generation;
            let session_id = session_id.clone();
            let cwd = cwd.clone();
            let path = path.clone();
            let use_copy_fallback = Arc::clone(&use_copy_fallback);
            async move {
                let copy = use_copy_fallback.load(std::sync::atomic::Ordering::Relaxed);
                let stream = allow_above_legacy && !copy;
                match execute_paired_page(
                    &daemon,
                    &host_id,
                    generation,
                    session_id.clone(),
                    cwd.clone(),
                    path.clone(),
                    offset,
                    m::FILE_READ_CHUNK_MAX_BYTES,
                    copy,
                    stream,
                )
                .await
                {
                    Ok(page) => Ok(page),
                    Err(err)
                        if allow_above_legacy
                            && offset == 0
                            && !copy
                            && err.code == IpcErrorCode::PayloadTooLarge =>
                    {
                        use_copy_fallback.store(true, std::sync::atomic::Ordering::Relaxed);
                        execute_paired_page(
                            &daemon,
                            &host_id,
                            generation,
                            session_id,
                            cwd,
                            path,
                            offset,
                            m::FILE_READ_CHUNK_MAX_BYTES,
                            true,
                            false,
                        )
                        .await
                    }
                    Err(err) => Err(err),
                }
            }
        },
        max_bytes,
    )
    .await?;
    let target = ferryx_foundation::remote_file_cache::remote_cache_path(
        cache_root,
        workspace_id,
        &remote_path,
    );
    let length = bytes.len() as u64;
    let local = run_blocking(move || {
        ferryx_foundation::remote_file_cache::write_cache_file(&target, &bytes)
    })
    .await?;
    Ok((local, remote_path, length))
}

/// Reads a regular file directly from a paired host by `(host_id, generation)` without needing a
/// workspace record (used by Remote Desktop file download).
pub async fn read_paired_file_bytes_by_host<L: DaemonLifecycle>(
    daemon: &Arc<DaemonClient<L>>,
    host_id: &str,
    generation: Epoch,
    path: &str,
    max_bytes: usize,
) -> Result<(String, Vec<u8>), IpcError> {
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_PATH_CHARS {
        return Err(IpcError::new(
            IpcErrorCode::InvalidRequest,
            "Enter an absolute or home-relative (~/) remote file path",
        ));
    }
    let host_id = host_id.to_owned();
    let path_owned = trimmed.to_owned();
    read_all_chunks(
        move |offset| {
            let daemon = Arc::clone(daemon);
            let host_id = host_id.clone();
            let path = path_owned.clone();
            let request = m::FileReadRequest {
                request_id: uuid::Uuid::new_v4().to_string(),
                session_id: None,
                cwd: None,
                path,
                offset,
                length: m::FILE_READ_CHUNK_MAX_BYTES,
                copy: false,
                stream: false,
            };
            let operation = OperationRequest {
                host_id,
                generation,
                operation: Operation::FileRead { request },
            };
            async move {
                match daemon
                    .paired_host_operation(operation)
                    .await
                    .map_err(client_error)?
                    .result
                {
                    OperationResult::FileRead(page) => Ok(page),
                    _ => Err(invalid_response(
                        "paired host answered a different operation",
                    )),
                }
            }
        },
        max_bytes,
    )
    .await
}

/// Maps the desktop's session id to the host-side session the read anchors on.
///
/// A relayed proxy id (`daemon-session:`) must resolve: dropping it would send a
/// session-less request and skip the host's check that the shell runs on that host.
/// Any other id is forwarded unchanged, and no id stays no id.
pub async fn resolve_host_session_id<F, Fut>(
    session_id: Option<String>,
    lookup: F,
) -> Result<Option<String>, IpcError>
where
    F: FnOnce(String) -> Fut,
    Fut: Future<Output = Result<Option<String>, ClientError>>,
{
    match session_id {
        Some(id) if ferryx_terminal_types::session::is_paired_session_id(&id) => {
            match lookup(id).await {
                Ok(Some(host_id)) => Ok(Some(host_id)),
                Err(_) => Err(IpcError::new(
                    IpcErrorCode::SessionNotFound,
                    "The paired terminal session could not be looked up",
                )
                .with_details(serde_json::json!({ "reason": "pairedLookupFailed" }))),
                Ok(None) => Err(IpcError::new(
                    IpcErrorCode::SessionNotFound,
                    "The paired terminal session is no longer available",
                )
                .with_details(serde_json::json!({ "reason": "pairedSessionUnavailable" }))),
            }
        }
        other => Ok(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_host_cwd_preserves_the_typed_refusal() {
        let error = client_error(ClientError::local("REMOTE_CWD_UNKNOWN"));
        assert_eq!(error.code, IpcErrorCode::InvalidRequest);
        assert_eq!(error.details.unwrap()["reason"], "remoteCwdUnknown");
    }

    #[tokio::test]
    async fn relayed_session_ids_fail_closed_instead_of_dropping_the_session() {
        let ok = |host: Option<&'static str>| {
            move |_id: String| async move { Ok(host.map(str::to_owned)) }
        };
        assert_eq!(
            resolve_host_session_id(Some("daemon-session:abc".into()), ok(Some("host-s1")))
                .await
                .unwrap(),
            Some("host-s1".to_string())
        );
        // Lookup found nothing or failed: refuse, never forward None.
        assert!(
            resolve_host_session_id(Some("daemon-session:abc".into()), ok(None))
                .await
                .is_err()
        );
        let failed = |_id: String| async move {
            Err::<Option<String>, _>(ClientError::local("HOST_UNAVAILABLE"))
        };
        assert!(
            resolve_host_session_id(Some("daemon-session:abc".into()), failed)
                .await
                .is_err()
        );
        // Non-relayed ids and no id pass through unchanged.
        assert_eq!(
            resolve_host_session_id(Some("local-1".into()), ok(None))
                .await
                .unwrap(),
            Some("local-1".to_string())
        );
        assert_eq!(resolve_host_session_id(None, ok(None)).await.unwrap(), None);
    }

    fn bodyless(status: u16) -> ClientError {
        let mut details = serde_json::Map::new();
        details.insert("status".into(), serde_json::json!(status));
        details.insert("httpStatus".into(), serde_json::json!(status));
        details.insert("contentTypeClass".into(), serde_json::json!("none"));
        ClientError {
            code: "PERMISSION_DENIED".into(),
            machine_error: Some(Box::new(m::MachineError {
                code: "PERMISSION_DENIED".into(),
                message: "denied".into(),
                retryable: false,
                request_id: String::new(),
                details,
            })),
            request_id: None,
            ambiguous: false,
        }
    }

    #[test]
    fn bodyless_403_maps_to_needs_update_not_permission_denied() {
        let error = client_error(bodyless(403));
        assert_eq!(error.code, IpcErrorCode::Unsupported);
        assert_eq!(
            error.details.as_ref().unwrap()["reason"],
            "pairedHostNeedsUpdate"
        );
        // A typed host refusal (the file itself is unreadable) stays a permission error.
        let mut typed = bodyless(403);
        typed.machine_error.as_mut().unwrap().details.clear();
        typed.machine_error.as_mut().unwrap().request_id =
            "3941b9de-b16d-4d9a-ae0a-118f90fd91f4".into();
        assert_eq!(client_error(typed).code, IpcErrorCode::PermissionDenied);
    }

    #[cfg(unix)]
    async fn fake_daemon(
        capabilities: Vec<&'static str>,
    ) -> (
        tempfile::TempDir,
        DaemonClient<ferryx_daemon_client::daemon::client::ConnectOnlyLifecycle>,
        tokio::task::JoinHandle<()>,
    ) {
        use ferryx_daemon_client::daemon::protocol::{DaemonRequest, DAEMON_PROTOCOL_VERSION};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let root = tempfile::tempdir().unwrap();
        let socket = root.path().join("d.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let caps = capabilities.clone();
                tokio::spawn(async move {
                    let (reader, mut writer) = stream.into_split();
                    let mut lines = BufReader::new(reader).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let reply = match serde_json::from_str::<DaemonRequest>(&line) {
                            Ok(DaemonRequest::Handshake { .. }) => serde_json::json!({
                                "type": "handshakeOk", "version": DAEMON_PROTOCOL_VERSION,
                                "pid": 1, "epoch": 1
                            }),
                            Ok(DaemonRequest::GetCapabilities) => serde_json::json!({
                                "type": "capabilitiesOk", "capabilities": caps
                            }),
                            _ => serde_json::json!({"type": "error", "message": "unknown request"}),
                        };
                        let mut bytes = serde_json::to_vec(&reply).unwrap();
                        bytes.push(b'\n');
                        if writer.write_all(&bytes).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        let client = DaemonClient::<ferryx_daemon_client::daemon::client::ConnectOnlyLifecycle>::new_with_socket(socket);
        (root, client, task)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn old_daemon_without_file_read_proxy_needs_restart() {
        let (_root, client, task) = fake_daemon(vec!["pairedHostInventoryV1"]).await;
        let error = ensure_daemon_proxies_file_read(&client).await.unwrap_err();
        assert_eq!(error.code, IpcErrorCode::Unsupported);
        assert_eq!(
            error.details.as_ref().unwrap()["reason"],
            "daemonNeedsRestart"
        );
        task.abort();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn daemon_advertising_file_read_proxy_is_admitted() {
        let (_root, client, task) = fake_daemon(vec![
            "pairedHostInventoryV1",
            PAIRED_FILE_READ_PROXY_CAPABILITY,
        ])
        .await;
        ensure_daemon_proxies_file_read(&client)
            .await
            .expect("capable daemon admitted");
        task.abort();
    }

    #[test]
    fn daemon_capability_constant_is_stable() {
        assert_eq!(PAIRED_FILE_READ_PROXY_CAPABILITY, "pairedFileReadProxyV1");
    }

    fn req(path: &str, cwd: Option<&str>, offset: u64, length: u32) -> m::FileReadRequest {
        m::FileReadRequest {
            request_id: "3941b9de-b16d-4d9a-ae0a-118f90fd91f4".into(),
            session_id: None,
            cwd: cwd.map(str::to_owned),
            path: path.into(),
            offset,
            length,
            copy: false,
            stream: false,
        }
    }

    #[test]
    fn paired_relative_token_without_cwd_or_session_is_refused_as_cwd_unknown() {
        for cwd in [None, Some("relative/dir".to_string())] {
            let err = admit_paired_cwd("src/main.rs", cwd.clone(), None).unwrap_err();
            assert_eq!(err.code, IpcErrorCode::InvalidRequest, "{cwd:?}");
            assert_eq!(
                err.details.as_ref().unwrap()["reason"],
                "remoteCwdUnknown",
                "{cwd:?}"
            );
        }
        // A host session lets the host anchor on its live cwd or worktree.
        assert_eq!(
            admit_paired_cwd("src/main.rs", None, Some("host-s1")).unwrap(),
            None
        );
        // An invalid cwd is dropped, never forwarded.
        assert_eq!(
            admit_paired_cwd("src/main.rs", Some("rel".into()), Some("host-s1")).unwrap(),
            None
        );
        assert_eq!(
            admit_paired_cwd("src/main.rs", Some("/repo".into()), None).unwrap(),
            Some("/repo".to_string())
        );
        for path in ["/etc/hosts", "~", "~/a.png"] {
            assert_eq!(admit_paired_cwd(path, None, None).unwrap(), None, "{path}");
        }
        // A Windows host's absolute paths need no cwd either, whatever the desktop OS.
        for path in [r"C:\logs\run.txt", r"\\srv\share\a.txt"] {
            assert_eq!(admit_paired_cwd(path, None, None).unwrap(), None, "{path}");
        }
        assert_eq!(
            admit_paired_cwd("a.txt", Some(r"C:\repo".into()), None).unwrap(),
            Some(r"C:\repo".to_string())
        );
    }

    /// An absolute directory on the host OS: `resolve_host_path` resolves host-native paths, and
    /// a POSIX "/repo" has no drive, so it is not absolute on Windows.
    fn host_abs(parts: &[&str]) -> PathBuf {
        let mut path = if cfg!(windows) {
            PathBuf::from(r"C:\")
        } else {
            PathBuf::from("/")
        };
        for part in parts {
            path.push(part);
        }
        path
    }

    fn text(path: &Path) -> &str {
        path.to_str().expect("UTF-8 fixture path")
    }

    #[test]
    fn resolve_host_path_expands_home() {
        let home = host_abs(&["home", "u"]);
        assert_eq!(
            resolve_host_path("~", None, Some(&home), None).unwrap(),
            home
        );
        assert_eq!(
            resolve_host_path("~/shots/a.png", None, Some(&home), None).unwrap(),
            home.join("shots").join("a.png")
        );
        assert_eq!(
            resolve_host_path("~/x", None, None, None).unwrap_err(),
            HostReadError::Unavailable
        );
    }

    #[test]
    fn resolve_host_path_joins_relative_onto_cwd_then_session() {
        let repo = host_abs(&["repo"]);
        let other = host_abs(&["other"]);
        let wt = host_abs(&["wt"]);
        assert_eq!(
            resolve_host_path("shot.png", Some(text(&repo)), None, Some(&other)).unwrap(),
            repo.join("shot.png")
        );
        assert_eq!(
            resolve_host_path("shot.png", None, None, Some(&wt)).unwrap(),
            wt.join("shot.png")
        );
        assert_eq!(
            resolve_host_path("shot.png", None, None, None).unwrap_err(),
            HostReadError::InvalidPath
        );
        assert_eq!(
            resolve_host_path("shot.png", Some("rel"), None, None).unwrap_err(),
            HostReadError::InvalidPath
        );
    }

    #[test]
    fn resolve_host_path_keeps_absolute_and_normalizes_dot_dot() {
        let repo = host_abs(&["repo"]);
        let hosts = host_abs(&["etc", "hosts"]);
        assert_eq!(
            resolve_host_path(text(&hosts), Some(text(&repo)), None, None).unwrap(),
            hosts
        );
        assert_eq!(
            resolve_host_path("src/../docs/./a.md", Some(text(&repo)), None, None).unwrap(),
            repo.join("docs").join("a.md")
        );
        let climb = format!("{}..{}etc", text(&host_abs(&[])), std::path::MAIN_SEPARATOR);
        assert_eq!(
            resolve_host_path(&climb, None, None, None).unwrap_err(),
            HostReadError::InvalidPath
        );
        assert_eq!(
            resolve_host_path("a\nb", Some(text(&repo)), None, None).unwrap_err(),
            HostReadError::InvalidPath
        );
    }

    #[test]
    fn serve_host_read_ranges_and_refusals() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_str().unwrap();
        std::fs::write(dir.path().join("f.bin"), b"0123456789").unwrap();
        std::fs::create_dir(dir.path().join("d")).unwrap();

        let first = serve_host_read(&req("f.bin", Some(root), 0, 4), None, None).unwrap();
        assert_eq!((first.total_bytes, first.offset, first.eof), (10, 0, false));
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(first.data)
                .unwrap(),
            b"0123"
        );
        let last = serve_host_read(&req("f.bin", Some(root), 8, 4), None, None).unwrap();
        assert!(last.eof);
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(last.data)
                .unwrap(),
            b"89"
        );

        assert_eq!(
            serve_host_read(&req("nope", Some(root), 0, 4), None, None).unwrap_err(),
            HostReadError::NotFound
        );
        assert_eq!(
            serve_host_read(&req("d", Some(root), 0, 4), None, None).unwrap_err(),
            HostReadError::NotRegularFile
        );
        assert_eq!(
            serve_host_read(&req("f.bin", Some(root), 11, 4), None, None).unwrap_err(),
            HostReadError::InvalidRequest
        );
        assert_eq!(
            serve_host_read(
                &req("f.bin", Some(root), 0, m::FILE_READ_CHUNK_MAX_BYTES + 1),
                None,
                None
            )
            .unwrap_err(),
            HostReadError::InvalidRequest
        );

        let big = std::fs::File::create(dir.path().join("big")).unwrap();
        big.set_len(ferryx_foundation::remote_file_cache::REMOTE_FILE_MAX_BYTES as u64 + 1)
            .unwrap();
        let err = serve_host_read(&req("big", Some(root), 0, 4), None, None).unwrap_err();
        assert_eq!(
            (err, err.code(), err.status()),
            (HostReadError::TooLarge, "PAYLOAD_TOO_LARGE", 413)
        );
        let mut whole = req("big", Some(root), 0, 4);
        whole.copy = true;
        let page = serve_host_read(&whole, None, None).unwrap();
        assert_eq!(
            page.total_bytes,
            ferryx_foundation::remote_file_cache::REMOTE_FILE_MAX_BYTES as u64 + 1
        );

        let mut streamed = req("big", Some(root), 0, 4);
        streamed.stream = true;
        let page = serve_host_read(&streamed, None, None).unwrap();
        assert_eq!(
            page.total_bytes,
            ferryx_foundation::remote_file_cache::REMOTE_FILE_MAX_BYTES as u64 + 1
        );
    }

    #[cfg(unix)]
    #[test]
    fn copy_reads_refuse_a_final_symlink_that_viewer_reads_follow() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_str().unwrap();
        std::fs::write(dir.path().join("secret"), b"secret").unwrap();
        std::os::unix::fs::symlink(dir.path().join("secret"), dir.path().join("link")).unwrap();
        assert!(serve_host_read(&req("link", Some(root), 0, 4), None, None).is_ok());
        let mut streamed = req("link", Some(root), 0, 4);
        streamed.stream = true;
        assert!(
            serve_host_read(&streamed, None, None).is_ok(),
            "stream reads follow symlinks like normal previews"
        );
        let mut copy = req("link", Some(root), 0, 4);
        copy.copy = true;
        assert_eq!(
            serve_host_read(&copy, None, None).unwrap_err(),
            HostReadError::NotRegularFile
        );
    }

    #[cfg(unix)]
    #[test]
    fn serve_host_read_refuses_fifo_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("pipe");
        let c_path = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(
            unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) },
            0,
            "mkfifo failed"
        );
        let root = dir.path().to_str().unwrap().to_string();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(serve_host_read(&req("pipe", Some(&root), 0, 4), None, None));
        });
        let outcome = rx.recv_timeout(std::time::Duration::from_secs(5));
        if outcome.is_err() {
            // Release a reader stuck in open() so the leaked thread can finish.
            use std::os::unix::fs::OpenOptionsExt;
            let _ = std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&fifo);
        }
        let result = outcome.expect("serve_host_read blocked on a FIFO instead of refusing it");
        assert_eq!(result.unwrap_err(), HostReadError::NotRegularFile);
    }

    #[test]
    fn serve_host_read_version_tracks_content_identity() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_str().unwrap().to_string();
        let file = dir.path().join("v.txt");
        std::fs::write(&file, b"aaaa").unwrap();
        let first = serve_host_read(&req("v.txt", Some(&root), 0, 4), None, None).unwrap();
        assert!(!first.version.is_empty(), "host must stamp a version");
        let again = serve_host_read(&req("v.txt", Some(&root), 0, 4), None, None).unwrap();
        assert_eq!(
            first.version, again.version,
            "unchanged file keeps its version"
        );
        // Same-size atomic replacement: a new inode and mtime must change the stamp.
        let staged = dir.path().join("v.tmp");
        std::fs::write(&staged, b"bbbb").unwrap();
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
        std::fs::File::options()
            .write(true)
            .open(&staged)
            .unwrap()
            .set_modified(later)
            .unwrap();
        std::fs::rename(&staged, &file).unwrap();
        let after = serve_host_read(&req("v.txt", Some(&root), 0, 4), None, None).unwrap();
        assert_eq!(after.total_bytes, first.total_bytes);
        assert_ne!(
            after.version, first.version,
            "same-size rewrite must change the version"
        );
    }

    fn page(path: &str, total: u64, offset: u64, data: &[u8], eof: bool) -> m::FileReadResult {
        m::FileReadResult {
            resolved_path: path.into(),
            total_bytes: total,
            offset,
            data: base64::engine::general_purpose::STANDARD.encode(data),
            eof,
            version: "v1".into(),
        }
    }

    async fn assemble(
        file: &'static [u8],
        chunk: usize,
        max: usize,
    ) -> Result<(String, Vec<u8>), IpcError> {
        read_all_chunks(
            |offset| async move {
                let start = offset as usize;
                let end = (start + chunk).min(file.len());
                Ok(page(
                    "/h/f",
                    file.len() as u64,
                    offset,
                    &file[start..end],
                    end == file.len(),
                ))
            },
            max,
        )
        .await
    }

    #[tokio::test]
    async fn read_all_chunks_assembles_pages_in_order() {
        let (path, bytes) = assemble(b"abcdefghij", 3, 100).await.unwrap();
        assert_eq!(
            (path.as_str(), bytes.as_slice()),
            ("/h/f", b"abcdefghij".as_slice())
        );
        let (_, empty) = assemble(b"", 3, 100).await.unwrap();
        assert!(empty.is_empty());
    }

    #[tokio::test]
    async fn read_all_chunks_refuses_oversize_short_and_shifting_pages() {
        let err = assemble(b"abcdefghij", 3, 5).await.unwrap_err();
        assert_eq!(err.code, IpcErrorCode::PayloadTooLarge);

        let short = read_all_chunks(
            |o| async move { Ok(page("/h/f", 10, o, b"abc", true)) },
            100,
        )
        .await;
        assert_eq!(
            short.unwrap_err().code,
            IpcErrorCode::PairedHostInvalidResponse
        );

        let shifted = read_all_chunks(
            |o| async move {
                let total = if o == 0 { 6 } else { 7 };
                Ok(page("/h/f", total, o, b"abc", false))
            },
            100,
        )
        .await;
        assert_eq!(
            shifted.unwrap_err().code,
            IpcErrorCode::PairedHostInvalidResponse
        );

        let wrong_offset = read_all_chunks(
            |_| async move { Ok(page("/h/f", 6, 3, b"abc", false)) },
            100,
        )
        .await;
        assert_eq!(
            wrong_offset.unwrap_err().code,
            IpcErrorCode::PairedHostInvalidResponse
        );
    }

    #[tokio::test]
    async fn read_all_chunks_refuses_same_size_rewrite_between_pages() {
        let rewritten = read_all_chunks(
            |o| async move {
                let mut p = page("/h/f", 6, o, b"abc", o != 0);
                if o != 0 {
                    p.version = "v2".into();
                }
                Ok(p)
            },
            100,
        )
        .await;
        let err = rewritten.unwrap_err();
        assert_eq!(err.code, IpcErrorCode::PairedHostInvalidResponse);
        assert!(
            err.message.contains("changed while it was being read"),
            "{}",
            err.message
        );
    }

    #[tokio::test]
    async fn read_all_chunks_pipelines_multiple_requests_concurrently() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let chunk_size = 4usize;
        let payload: Vec<u8> = (0..64u8).collect();
        let total = payload.len() as u64;
        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_in_flight = Arc::new(AtomicUsize::new(0));
        let payload = Arc::new(payload);

        let (path, bytes) = read_all_chunks(
            |offset| {
                let in_flight = Arc::clone(&in_flight);
                let max_in_flight = Arc::clone(&max_in_flight);
                let payload = Arc::clone(&payload);
                async move {
                    let current = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    max_in_flight.fetch_max(current, Ordering::SeqCst);
                    tokio::task::yield_now().await;
                    let start = offset as usize;
                    let end = (start + chunk_size).min(payload.len());
                    in_flight.fetch_sub(1, Ordering::SeqCst);
                    Ok(page(
                        "/h/pipelined.bin",
                        total,
                        offset,
                        &payload[start..end],
                        end == payload.len(),
                    ))
                }
            },
            1024,
        )
        .await
        .unwrap();

        assert_eq!(path, "/h/pipelined.bin");
        assert_eq!(bytes, *payload);
        assert!(
            max_in_flight.load(Ordering::SeqCst) >= 4,
            "expected pipelined concurrency >= 4, got {}",
            max_in_flight.load(Ordering::SeqCst)
        );
    }

    #[tokio::test]
    async fn read_all_chunks_falls_back_cleanly_on_variable_chunk_stride() {
        let payload = b"0123456789abcdef";
        let (path, bytes) = read_all_chunks(
            |offset| async move {
                // Page 0 returns 4 bytes, page at offset 4 returns only 2 bytes, then 4 bytes.
                let len = if offset == 4 { 2 } else { 4 };
                let start = offset as usize;
                let end = (start + len).min(payload.len());
                Ok(page(
                    "/h/var.bin",
                    payload.len() as u64,
                    offset,
                    &payload[start..end],
                    end == payload.len(),
                ))
            },
            1024,
        )
        .await
        .unwrap();
        assert_eq!(path, "/h/var.bin");
        assert_eq!(bytes.as_slice(), payload.as_slice());
    }
}
