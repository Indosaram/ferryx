//! `ferryx file cp`: copy one file to or from a paired host.
//!
//! The bytes ride the paired-host operation the daemon already sends over direct QUIC,
//! falling back to the relay. This is not OpenSSH scp.
use crate::daemon::protocol::{DaemonRequest, DaemonResponse, DAEMON_PROTOCOL_VERSION};
use crate::paired_host::client::{Operation, OperationRequest, OperationResult};
use crate::paired_host::inventory::{AuthStatus, HostView};
use crate::remote::machine_protocol as m;
use base64::Engine as _;
use serde_json::{json, Value};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};

const EXIT_OK: i32 = 0;
const EXIT_INVALID: i32 = 2;
const EXIT_NOT_FOUND: i32 = 3;
const EXIT_REFUSED: i32 = 4;
const EXIT_FAILURE: i32 = 5;

pub const FILE_CP_USAGE: &str = "usage: ferryx-cli file cp <src> <dst> [--json]\n       one side is <host>:<path> (paired host id, label or machine id; path is absolute or ~/)";

#[derive(Debug, PartialEq, Eq)]
pub struct FileCp {
    pub host: String,
    pub remote_path: String,
    pub local_path: PathBuf,
    pub put: bool,
    pub json: bool,
}

pub fn parse_file_cp(args: &[String]) -> Result<FileCp, String> {
    if args.get(1).map(String::as_str) != Some("file")
        || args.get(2).map(String::as_str) != Some("cp")
    {
        return Err(FILE_CP_USAGE.into());
    }
    let mut json = false;
    let mut positionals = Vec::new();
    for arg in args.iter().skip(3) {
        if arg == "--json" {
            json = true;
        } else if arg.starts_with('-') {
            return Err(format!("unknown flag {arg}\n{FILE_CP_USAGE}"));
        } else {
            positionals.push(arg.clone());
        }
    }
    if positionals.len() != 2 {
        return Err(FILE_CP_USAGE.into());
    }
    let src = split_remote(&positionals[0]);
    let dst = split_remote(&positionals[1]);
    match (src, dst) {
        (None, Some((host, remote_path))) => Ok(FileCp {
            host,
            remote_path,
            local_path: PathBuf::from(&positionals[0]),
            put: true,
            json,
        }),
        (Some((host, remote_path)), None) => Ok(FileCp {
            host,
            remote_path,
            local_path: PathBuf::from(&positionals[1]),
            put: false,
            json,
        }),
        _ => Err(format!(
            "exactly one of src or dst must be <host>:<path>\n{FILE_CP_USAGE}"
        )),
    }
}

fn split_remote(spec: &str) -> Option<(String, String)> {
    let (host, path) = spec.split_once(':')?;
    if host.is_empty() || path.is_empty() || host.contains('/') || host.contains('\\') {
        return None;
    }
    if host.len() == 1 && host.as_bytes()[0].is_ascii_alphabetic() {
        return None;
    }
    if !remote_path_ok(path) {
        return None;
    }
    Some((host.to_string(), path.to_string()))
}

fn remote_path_ok(path: &str) -> bool {
    if path == "~" || path.starts_with("~/") || path.starts_with('/') {
        return true;
    }
    let bytes = path.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
}

pub fn run_file_cli(args: &[String]) -> i32 {
    let command = match parse_file_cp(args) {
        Ok(command) => command,
        Err(message) => {
            let (value, _) = failure("INVALID_REQUEST", &message);
            return finish(value, EXIT_INVALID, false);
        }
    };
    let json = command.json;
    match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => {
            let (value, code) = runtime.block_on(copy_file(command));
            finish(value, code, json)
        }
        Err(error) => finish(
            failure("INTERNAL", &error.to_string()).0,
            EXIT_FAILURE,
            json,
        ),
    }
}

fn finish(value: Value, code: i32, json: bool) -> i32 {
    if json || code != EXIT_OK {
        println!("{value}");
    } else if let Some(message) = value.get("message").and_then(Value::as_str) {
        println!("{message}");
    }
    code
}

fn failure(code: &str, message: &str) -> (Value, i32) {
    (
        json!({ "ok": false, "code": code, "message": message }),
        exit_code_for(code),
    )
}

/// The documented exit code for a failure code: 3 when the daemon, the host or the path is
/// not there, 4 when the host refuses, 5 for everything else.
fn exit_code_for(code: &str) -> i32 {
    match code {
        "NOT_FOUND" | "DIRECTORY_NOT_FOUND" | "TARGET_EXPIRED" | "HOST_UNAVAILABLE" => {
            EXIT_NOT_FOUND
        }
        "UNAUTHORIZED" | "FORBIDDEN" | "PERMISSION_DENIED" | "UNSUPPORTED" | "UNSUPPORTED_PATH"
        | "REPAIR_REQUIRED" => EXIT_REFUSED,
        _ => EXIT_FAILURE,
    }
}

/// A paired-host operation that failed: the code the host (or the daemon, when the host gave
/// no answer) reported, so the exit code can follow it, and a line for the person.
#[derive(Debug)]
struct OpError {
    code: String,
    message: String,
}

impl OpError {
    fn internal(message: impl Into<String>) -> Self {
        Self {
            code: "INTERNAL".into(),
            message: message.into(),
        }
    }

    fn into_failure(self) -> (Value, i32) {
        failure(&self.code, &self.message)
    }
}

fn wrong_answer() -> OpError {
    OpError::internal("paired host answered a different operation")
}

async fn copy_file(command: FileCp) -> (Value, i32) {
    let stream = match connect_daemon().await {
        Ok(stream) => stream,
        Err(failed) => return failed,
    };
    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut reader = tokio::io::BufReader::new(read_half);
    if let Err(message) = handshake(&mut reader, &mut write_half).await {
        return failure("INTERNAL", &message);
    }
    match exchange(
        &mut reader,
        &mut write_half,
        &DaemonRequest::GetCapabilities,
    )
    .await
    {
        Ok(DaemonResponse::CapabilitiesOk { capabilities }) => {
            if let Some(missing) = required_capabilities(&command, &capabilities) {
                return (
                    json!({ "ok": false, "code": "UNSUPPORTED", "message": format!("this daemon does not advertise {missing}; restart it") }),
                    EXIT_REFUSED,
                );
            }
        }
        Ok(other) => {
            return failure(
                "INTERNAL",
                &format!("unexpected capabilities response: {other:?}"),
            )
        }
        Err(message) => return failure("INTERNAL", &message),
    }
    let hosts = match exchange(&mut reader, &mut write_half, &DaemonRequest::PairedHostList).await {
        Ok(DaemonResponse::PairedHostListOk { hosts }) => hosts,
        Ok(DaemonResponse::PairedHostError { error }) => return map_service(&error),
        Ok(other) => return failure("INTERNAL", &format!("unexpected host list: {other:?}")),
        Err(message) => return failure("INTERNAL", &message),
    };
    let host = match crate::cli::host_ref::resolve_host(&hosts, &command.host) {
        Ok(host) => host,
        Err(miss) => {
            let (mut value, _) = failure(miss.code, &miss.message);
            if let Some(details) = miss.details() {
                value["details"] = details;
            }
            return (value, miss.exit_code());
        }
    };
    if host.auth_status != AuthStatus::Paired {
        return (
            json!({ "ok": false, "code": "UNAUTHORIZED", "message": "machine authorization required for this paired host" }),
            EXIT_REFUSED,
        );
    }
    let result = if command.put {
        if std::fs::symlink_metadata(&command.local_path).is_ok_and(|meta| meta.is_dir()) {
            put_tree(
                &mut reader,
                &mut write_half,
                &host,
                &command.remote_path,
                &command.local_path,
                0,
            )
            .await
        } else {
            put_file_pipelined(
                &mut reader,
                &mut write_half,
                &host,
                &command.local_path,
                &command.remote_path,
                Some(connect_worker_daemon),
            )
            .await
        }
    } else {
        get_any_pipelined(
            &mut reader,
            &mut write_half,
            &host,
            &command.local_path,
            &command.remote_path,
            Some(connect_worker_daemon),
        )
        .await
    };
    result
}

fn required_capabilities(command: &FileCp, capabilities: &[String]) -> Option<&'static str> {
    let mut needed = vec![if command.put {
        crate::paired_host::file_write::PAIRED_FILE_WRITE_PROXY_CAPABILITY
    } else {
        crate::paired_host::file_read::PAIRED_FILE_READ_PROXY_CAPABILITY
    }];
    if command.put && std::fs::symlink_metadata(&command.local_path).is_ok_and(|meta| meta.is_dir())
    {
        needed.push(crate::paired_host::file_tree::PAIRED_FILE_MKDIR_PROXY_CAPABILITY);
    }
    if !command.put {
        needed.push(crate::paired_host::file_tree::PAIRED_FILE_LIST_PROXY_CAPABILITY);
    }
    needed
        .into_iter()
        .find(|need| !capabilities.iter().any(|cap| cap == *need))
}

/// Maximum concurrent daemon IPC worker connections used to pipeline multi-chunk
/// `FileWrite` / `FileRead` transfers over the daemon's multiplexed host tunnel.
const FILE_CP_PIPELINE_WORKERS: usize = 8;

#[cfg(unix)]
type DaemonStream = tokio::net::UnixStream;
#[cfg(not(unix))]
type DaemonStream = tokio::net::TcpStream;

type DaemonWorker = (
    tokio::io::BufReader<tokio::io::ReadHalf<DaemonStream>>,
    tokio::io::WriteHalf<DaemonStream>,
);

async fn connect_worker_daemon() -> Result<DaemonWorker, String> {
    let stream = connect_daemon()
        .await
        .map_err(|(value, _)| value.to_string())?;
    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut reader = tokio::io::BufReader::new(read_half);
    handshake(&mut reader, &mut write_half).await?;
    Ok((reader, write_half))
}

#[allow(dead_code)]
async fn put_file<R, W>(
    reader: &mut tokio::io::BufReader<R>,
    writer: &mut W,
    host: &HostView,
    local: &Path,
    remote: &str,
) -> (Value, i32)
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    type NoWorker = fn() -> std::future::Ready<
        Result<
            (
                tokio::io::BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
                tokio::io::WriteHalf<tokio::io::DuplexStream>,
            ),
            String,
        >,
    >;
    put_file_pipelined(
        reader,
        writer,
        host,
        local,
        remote,
        Option::<NoWorker>::None,
    )
    .await
}

async fn put_file_pipelined<R, W, C, CFut, WR, WW>(
    reader: &mut tokio::io::BufReader<R>,
    writer: &mut W,
    host: &HostView,
    local: &Path,
    remote: &str,
    connect_worker: Option<C>,
) -> (Value, i32)
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
    C: Fn() -> CFut,
    CFut: std::future::Future<Output = Result<(tokio::io::BufReader<WR>, WW), String>>,
    WR: tokio::io::AsyncRead + Unpin,
    WW: tokio::io::AsyncWrite + Unpin,
{
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    let mut file = match std::fs::File::open(local) {
        Ok(file) => file,
        Err(error) => {
            return failure(
                "NOT_FOUND",
                &format!("cannot read {}: {error}", local.display()),
            )
        }
    };
    let total = match file.metadata() {
        Ok(meta) if meta.is_file() => meta.len(),
        Ok(_) => return failure("INVALID_REQUEST", "source is not a regular file"),
        Err(error) => return failure("INTERNAL", &error.to_string()),
    };
    let mut upload_id = uuid::Uuid::new_v4().to_string();
    let mut restarted = false;
    let chunk_max = m::FILE_WRITE_CHUNK_MAX_BYTES as usize;
    let num_chunks = if total == 0 {
        1
    } else {
        total.div_ceil(chunk_max as u64)
    };

    'upload: loop {
        // Pipeline all non-final chunks concurrently when a worker pool is available, waiting for
        // every prior chunk to succeed before sending the final completing chunk.
        if num_chunks > 1 {
            if let Some(ref connect) = connect_worker {
                let want_workers = ((num_chunks - 1) as usize).min(FILE_CP_PIPELINE_WORKERS);
                if want_workers >= 2 {
                    let workers: Vec<_> =
                        futures_util::future::join_all((0..want_workers).map(|_| connect()))
                            .await
                            .into_iter()
                            .filter_map(Result::ok)
                            .collect();
                    if workers.len() >= 2 {
                        let (tx, rx) =
                            tokio::sync::mpsc::channel::<(u64, Vec<u8>)>(workers.len() * 2);
                        let rx = Arc::new(tokio::sync::Mutex::new(rx));
                        let cancel = Arc::new(AtomicBool::new(false));
                        let non_final_chunks = num_chunks - 1;

                        let producer = {
                            let cancel = Arc::clone(&cancel);
                            let file = &mut file;
                            async move {
                                for idx in 0..non_final_chunks {
                                    if cancel.load(Ordering::Acquire) {
                                        break;
                                    }
                                    let offset = idx * chunk_max as u64;
                                    let want = (total - offset).min(chunk_max as u64) as usize;
                                    let mut buf = vec![0u8; want];
                                    if let Err(error) = file.read_exact(&mut buf) {
                                        cancel.store(true, Ordering::Release);
                                        return Err(failure(
                                            "INTERNAL",
                                            &format!(
                                                "local file ended before its declared length: {error}"
                                            ),
                                        ));
                                    }
                                    if tx.send((offset, buf)).await.is_err() {
                                        break;
                                    }
                                }
                                Ok(())
                            }
                        };

                        let worker_futs =
                            workers.into_iter().map(|(mut w_reader, mut w_writer)| {
                                let rx = Arc::clone(&rx);
                                let cancel = Arc::clone(&cancel);
                                let upload_id = upload_id.as_str();
                                async move {
                                    loop {
                                        if cancel.load(Ordering::Acquire) {
                                            return Ok(());
                                        }
                                        let item = {
                                            let mut guard = rx.lock().await;
                                            guard.recv().await
                                        };
                                        let Some((offset, bytes)) = item else {
                                            return Ok(());
                                        };
                                        if cancel.load(Ordering::Acquire) {
                                            return Ok(());
                                        }
                                        let request = m::FileWriteRequest {
                                            request_id: uuid::Uuid::new_v4().to_string(),
                                            path: remote.to_string(),
                                            upload_id: upload_id.to_string(),
                                            offset,
                                            total_bytes: total,
                                            data: base64::engine::general_purpose::STANDARD
                                                .encode(&bytes),
                                        };
                                        match operation(
                                            &mut w_reader,
                                            &mut w_writer,
                                            host,
                                            Operation::FileWrite { request },
                                        )
                                        .await
                                        {
                                            Ok(OperationResult::FileWrite(_)) => {}
                                            Ok(_) => {
                                                cancel.store(true, Ordering::Release);
                                                return Err(wrong_answer());
                                            }
                                            Err(error) => {
                                                cancel.store(true, Ordering::Release);
                                                return Err(error);
                                            }
                                        }
                                    }
                                }
                            });

                        let (prod_res, worker_results) =
                            tokio::join!(producer, futures_util::future::join_all(worker_futs));
                        for res in worker_results {
                            if let Err(error) = res {
                                if error.code == "STAGING_LOST" && !restarted {
                                    restarted = true;
                                    upload_id = uuid::Uuid::new_v4().to_string();
                                    if file.seek(SeekFrom::Start(0)).is_err() {
                                        return failure(
                                            "INTERNAL",
                                            "could not restart the local read",
                                        );
                                    }
                                    continue 'upload;
                                }
                                return error.into_failure();
                            }
                        }
                        if let Err(failed) = prod_res {
                            return failed;
                        }

                        // Every non-final chunk succeeded; send the final completing chunk now.
                        let final_offset = non_final_chunks * chunk_max as u64;
                        let final_len = (total - final_offset) as usize;
                        let mut final_buf = vec![0u8; final_len];
                        if let Err(error) = file.read_exact(&mut final_buf) {
                            return failure(
                                "INTERNAL",
                                &format!("local file ended before its declared length: {error}"),
                            );
                        }
                        let request = m::FileWriteRequest {
                            request_id: uuid::Uuid::new_v4().to_string(),
                            path: remote.to_string(),
                            upload_id: upload_id.clone(),
                            offset: final_offset,
                            total_bytes: total,
                            data: base64::engine::general_purpose::STANDARD.encode(&final_buf),
                        };
                        match operation(reader, writer, host, Operation::FileWrite { request })
                            .await
                        {
                            Ok(OperationResult::FileWrite(result)) if result.complete => {
                                return ok_copy(total, &result.path, "put");
                            }
                            Ok(OperationResult::FileWrite(_)) => {
                                return failure(
                                    "INTERNAL",
                                    "the paired host did not publish the file",
                                );
                            }
                            Err(error) if error.code == "STAGING_LOST" && !restarted => {
                                restarted = true;
                                upload_id = uuid::Uuid::new_v4().to_string();
                                if file.seek(SeekFrom::Start(0)).is_err() {
                                    return failure("INTERNAL", "could not restart the local read");
                                }
                                continue 'upload;
                            }
                            Err(error) => return error.into_failure(),
                            Ok(_) => {
                                return failure(
                                    "INTERNAL",
                                    "paired host answered a different operation",
                                )
                            }
                        }
                    }
                }
            }
        }

        // Sequential fallback for single-chunk files or single-connection callers.
        let mut offset = 0u64;
        loop {
            let mut buf = vec![0u8; chunk_max];
            let read = if total == 0 && offset == 0 {
                0
            } else {
                match file.read(&mut buf) {
                    Ok(0) if offset != total => {
                        return failure("INTERNAL", "local file ended before its declared length")
                    }
                    Ok(n) => n,
                    Err(error) => return failure("INTERNAL", &error.to_string()),
                }
            };
            let bytes = if total == 0 { &[][..] } else { &buf[..read] };
            let request = m::FileWriteRequest {
                request_id: uuid::Uuid::new_v4().to_string(),
                path: remote.to_string(),
                upload_id: upload_id.clone(),
                offset,
                total_bytes: total,
                data: base64::engine::general_purpose::STANDARD.encode(bytes),
            };
            match operation(reader, writer, host, Operation::FileWrite { request }).await {
                Ok(OperationResult::FileWrite(result)) if result.complete => {
                    return ok_copy(total, &result.path, "put");
                }
                Ok(OperationResult::FileWrite(_)) if offset + bytes.len() as u64 == total => {
                    return failure("INTERNAL", "the paired host did not publish the file");
                }
                Ok(OperationResult::FileWrite(_)) => {
                    offset += bytes.len() as u64;
                }
                Err(error) if error.code == "STAGING_LOST" && !restarted => {
                    restarted = true;
                    upload_id = uuid::Uuid::new_v4().to_string();
                    if file.seek(SeekFrom::Start(0)).is_err() {
                        return failure("INTERNAL", "could not restart the local read");
                    }
                    continue 'upload;
                }
                Err(error) => return error.into_failure(),
                Ok(_) => return failure("INTERNAL", "paired host answered a different operation"),
            }
            if total == 0 {
                break 'upload;
            }
        }
    }
    ok_copy(total, remote, "put")
}

async fn get_file<R, W>(
    reader: &mut tokio::io::BufReader<R>,
    writer: &mut W,
    host: &HostView,
    local: &Path,
    remote: &str,
) -> (Value, i32)
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    type NoWorker = fn() -> std::future::Ready<
        Result<
            (
                tokio::io::BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
                tokio::io::WriteHalf<tokio::io::DuplexStream>,
            ),
            String,
        >,
    >;
    get_file_pipelined(
        reader,
        writer,
        host,
        local,
        remote,
        Option::<NoWorker>::None,
    )
    .await
}

async fn get_file_pipelined<R, W, C, CFut, WR, WW>(
    reader: &mut tokio::io::BufReader<R>,
    writer: &mut W,
    host: &HostView,
    local: &Path,
    remote: &str,
    connect_worker: Option<C>,
) -> (Value, i32)
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
    C: Fn() -> CFut,
    CFut: std::future::Future<Output = Result<(tokio::io::BufReader<WR>, WW), String>>,
    WR: tokio::io::AsyncRead + Unpin,
    WW: tokio::io::AsyncWrite + Unpin,
{
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;

    let parent = local.parent().unwrap_or_else(|| Path::new("."));
    if !parent.as_os_str().is_empty() && !parent.exists() {
        return failure(
            "NOT_FOUND",
            &format!("local directory {} does not exist", parent.display()),
        );
    }
    let partial = parent.join(format!(".{}.ferryx-partial", uuid::Uuid::new_v4()));
    let mut out = match std::fs::File::create(&partial) {
        Ok(file) => file,
        Err(error) => return failure("INTERNAL", &error.to_string()),
    };
    // Fetch chunk 0 first to discover `total_bytes`, `version`, and the host's chunk stride.
    let first_request = m::FileReadRequest {
        request_id: uuid::Uuid::new_v4().to_string(),
        session_id: None,
        cwd: None,
        path: remote.to_string(),
        offset: 0,
        length: m::FILE_READ_CHUNK_MAX_BYTES,
        copy: true,
        stream: false,
    };
    let first_page = match operation(
        reader,
        writer,
        host,
        Operation::FileRead {
            request: first_request,
        },
    )
    .await
    {
        Ok(OperationResult::FileRead(page)) => page,
        Err(error) => {
            let _ = std::fs::remove_file(&partial);
            return error.into_failure();
        }
        Ok(_) => {
            let _ = std::fs::remove_file(&partial);
            return failure("INTERNAL", "paired host answered a different operation");
        }
    };
    let version = first_page.version;
    let total = first_page.total_bytes;
    let first_bytes = match base64::engine::general_purpose::STANDARD.decode(first_page.data) {
        Ok(bytes) => bytes,
        Err(_) => {
            let _ = std::fs::remove_file(&partial);
            return failure("INTERNAL", "remote file page was not base64");
        }
    };
    if out.write_all(&first_bytes).is_err() {
        let _ = std::fs::remove_file(&partial);
        return failure("INTERNAL", "failed to write the local copy");
    }
    let mut offset = first_bytes.len() as u64;

    if !first_page.eof && offset < total {
        if offset == 0 {
            let _ = std::fs::remove_file(&partial);
            return failure("INTERNAL", "paired host made no progress");
        }
        let stride = offset;
        let mut offsets = Vec::new();
        let mut next_offset = offset;
        while next_offset < total {
            offsets.push(next_offset);
            next_offset = next_offset.saturating_add(stride);
        }

        let mut completed_via_pipeline = false;
        if offsets.len() > 1 {
            if let Some(ref connect) = connect_worker {
                let want_workers = offsets.len().min(FILE_CP_PIPELINE_WORKERS);
                let workers: Vec<_> =
                    futures_util::future::join_all((0..want_workers).map(|_| connect()))
                        .await
                        .into_iter()
                        .filter_map(Result::ok)
                        .collect();
                if workers.len() >= 2 {
                    let (tx, mut rx) =
                        tokio::sync::mpsc::channel::<(u64, Vec<u8>)>(workers.len() * 2);
                    let next_idx = Arc::new(AtomicUsize::new(0));
                    let cancel = Arc::new(AtomicBool::new(false));
                    let offsets_ref = &offsets;
                    let version_ref = version.as_str();

                    let worker_futs: Vec<_> = workers
                        .into_iter()
                        .map(|(mut w_reader, mut w_writer)| {
                            let tx = tx.clone();
                            let next_idx = Arc::clone(&next_idx);
                            let cancel = Arc::clone(&cancel);
                            async move {
                                loop {
                                    if cancel.load(Ordering::Acquire) {
                                        return Ok(());
                                    }
                                    let idx = next_idx.fetch_add(1, Ordering::AcqRel);
                                    let Some(&expected_offset) = offsets_ref.get(idx) else {
                                        return Ok(());
                                    };
                                    let request = m::FileReadRequest {
                                        request_id: uuid::Uuid::new_v4().to_string(),
                                        session_id: None,
                                        cwd: None,
                                        path: remote.to_string(),
                                        offset: expected_offset,
                                        length: m::FILE_READ_CHUNK_MAX_BYTES,
                                        copy: true,
                                        stream: false,
                                    };
                                    let page = match operation(
                                        &mut w_reader,
                                        &mut w_writer,
                                        host,
                                        Operation::FileRead { request },
                                    )
                                    .await
                                    {
                                        Ok(OperationResult::FileRead(page)) => page,
                                        Err(error) => {
                                            cancel.store(true, Ordering::Release);
                                            return Err(error);
                                        }
                                        Ok(_) => {
                                            cancel.store(true, Ordering::Release);
                                            return Err(wrong_answer());
                                        }
                                    };
                                    if !page.version.is_empty() && page.version != version_ref {
                                        cancel.store(true, Ordering::Release);
                                        return Err(OpError::internal(
                                            "remote file changed during the copy",
                                        ));
                                    }
                                    if page.offset != expected_offset {
                                        cancel.store(true, Ordering::Release);
                                        return Err(OpError::internal(
                                            "paired host answered a different offset",
                                        ));
                                    }
                                    let bytes = match base64::engine::general_purpose::STANDARD
                                        .decode(page.data)
                                    {
                                        Ok(bytes) => bytes,
                                        Err(_) => {
                                            cancel.store(true, Ordering::Release);
                                            return Err(OpError::internal(
                                                "remote file page was not base64",
                                            ));
                                        }
                                    };
                                    let expected_len = (total - expected_offset).min(stride);
                                    if bytes.len() as u64 != expected_len {
                                        cancel.store(true, Ordering::Release);
                                        return Err(OpError::internal(
                                            "remote file chunk length did not match declared size",
                                        ));
                                    }
                                    if tx.send((expected_offset, bytes)).await.is_err() {
                                        return Ok(());
                                    }
                                }
                            }
                        })
                        .collect();
                    drop(tx);

                    let writer_fut = {
                        let cancel = Arc::clone(&cancel);
                        let out = &mut out;
                        async move {
                            let mut written = 0u64;
                            while let Some((chunk_offset, chunk_bytes)) = rx.recv().await {
                                if out.seek(SeekFrom::Start(chunk_offset)).is_err()
                                    || out.write_all(&chunk_bytes).is_err()
                                {
                                    cancel.store(true, Ordering::Release);
                                    return Err(failure(
                                        "INTERNAL",
                                        "failed to write the local copy",
                                    ));
                                }
                                written += chunk_bytes.len() as u64;
                            }
                            Ok(written)
                        }
                    };

                    let (worker_results, write_res) =
                        tokio::join!(futures_util::future::join_all(worker_futs), writer_fut);
                    for res in worker_results {
                        if let Err(error) = res {
                            let _ = std::fs::remove_file(&partial);
                            return error.into_failure();
                        }
                    }
                    match write_res {
                        Ok(written) => {
                            offset += written;
                            completed_via_pipeline = true;
                        }
                        Err(failed) => {
                            let _ = std::fs::remove_file(&partial);
                            return failed;
                        }
                    }
                }
            }
        }

        if !completed_via_pipeline {
            loop {
                let request = m::FileReadRequest {
                    request_id: uuid::Uuid::new_v4().to_string(),
                    session_id: None,
                    cwd: None,
                    path: remote.to_string(),
                    offset,
                    length: m::FILE_READ_CHUNK_MAX_BYTES,
                    copy: true,
                    stream: false,
                };
                let page = match operation(reader, writer, host, Operation::FileRead { request })
                    .await
                {
                    Ok(OperationResult::FileRead(page)) => page,
                    Err(error) => {
                        let _ = std::fs::remove_file(&partial);
                        return error.into_failure();
                    }
                    Ok(_) => {
                        let _ = std::fs::remove_file(&partial);
                        return failure("INTERNAL", "paired host answered a different operation");
                    }
                };
                if !page.version.is_empty() && page.version != version {
                    let _ = std::fs::remove_file(&partial);
                    return failure("INTERNAL", "remote file changed during the copy");
                }
                let bytes = match base64::engine::general_purpose::STANDARD.decode(page.data) {
                    Ok(bytes) => bytes,
                    Err(_) => {
                        let _ = std::fs::remove_file(&partial);
                        return failure("INTERNAL", "remote file page was not base64");
                    }
                };
                if out.write_all(&bytes).is_err() {
                    let _ = std::fs::remove_file(&partial);
                    return failure("INTERNAL", "failed to write the local copy");
                }
                offset += bytes.len() as u64;
                if page.eof || offset >= page.total_bytes {
                    break;
                }
            }
        }
    }

    if out.sync_all().is_err() {
        let _ = std::fs::remove_file(&partial);
        return failure("INTERNAL", "failed to flush the local copy");
    }
    drop(out);
    // rename replaces an existing file in one step on every target (Windows: MoveFileExW
    // with MOVEFILE_REPLACE_EXISTING), so the destination is never missing.
    if std::fs::rename(&partial, local).is_err() {
        let _ = std::fs::remove_file(&partial);
        return failure("INTERNAL", "failed to publish the local copy");
    }
    ok_copy(offset, remote, "get")
}

fn join_remote(parent: &str, name: &str) -> Result<String, String> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.chars().any(char::is_control)
    {
        return Err(format!("refusing child name {name}"));
    }
    if parent == "~" {
        return Ok(format!("~/{name}"));
    }
    let sep = if parent.contains('\\') && !parent.contains('/') {
        '\\'
    } else {
        '/'
    };
    if parent.ends_with(sep) {
        Ok(format!("{parent}{name}"))
    } else {
        Ok(format!("{parent}{sep}{name}"))
    }
}

/// Joins a remote entry name under the local root. The name must be one plain component
/// here too: on Windows a name such as C:x carries a drive prefix that would replace the root.
fn local_child(local: &Path, name: &str) -> Result<PathBuf, String> {
    let mut components = Path::new(name).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) => Ok(local.join(name)),
        _ => Err(format!("refusing child name {name}")),
    }
}

/// Where a fetched file lands: `local` itself, or the remote file's name inside `local` when
/// `local` is an existing directory, as `cp` and `scp` do.
fn local_destination(local: &Path, remote: &str) -> Result<PathBuf, String> {
    if !local.is_dir() {
        return Ok(local.to_path_buf());
    }
    let name = remote
        .rsplit(['/', '\\'])
        .find(|part| !part.is_empty())
        .ok_or_else(|| format!("{remote} names no file"))?;
    local_child(local, name)
}

const TREE_DEPTH_MAX: u32 = 64;
struct Copied {
    bytes: u64,
    files: u64,
    dirs: u64,
}

fn ok_tree(copied: Copied, path: &str, direction: &str) -> (Value, i32) {
    (
        json!({ "ok": true, "direction": direction, "bytes": copied.bytes, "files": copied.files, "directories": copied.dirs, "path": path, "message": format!("copied {} files ({} bytes) {direction} {path}", copied.files, copied.bytes) }),
        EXIT_OK,
    )
}

fn ensure_local_dir(path: &Path) -> Result<(), (Value, i32)> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(failure(
            "UNSUPPORTED_PATH",
            "refusing to copy onto a symlink",
        )),
        Ok(meta) if meta.is_dir() => Ok(()),
        Ok(_) => Err(failure(
            "INVALID_REQUEST",
            "local destination is not a directory",
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let parent = path.parent().unwrap_or_else(|| Path::new("."));
            if !parent.as_os_str().is_empty() && !parent.exists() {
                return Err(failure(
                    "NOT_FOUND",
                    &format!("local directory {} does not exist", parent.display()),
                ));
            }
            std::fs::create_dir(path).map_err(|error| failure("INTERNAL", &error.to_string()))
        }
        Err(error) => Err(failure("INTERNAL", &error.to_string())),
    }
}

async fn mkdir_remote<R, W>(
    reader: &mut tokio::io::BufReader<R>,
    writer: &mut W,
    host: &HostView,
    path: &str,
) -> Result<(), OpError>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    let request = m::FileMkdirRequest {
        request_id: uuid::Uuid::new_v4().to_string(),
        path: path.to_string(),
    };
    match operation(reader, writer, host, Operation::FileMkdir { request }).await {
        Ok(OperationResult::FileMkdir(_)) => Ok(()),
        Ok(_) => Err(wrong_answer()),
        Err(error) => Err(error),
    }
}

async fn list_all<R, W>(
    reader: &mut tokio::io::BufReader<R>,
    writer: &mut W,
    host: &HostView,
    path: &str,
) -> Result<Vec<m::FileListEntry>, OpError>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    let mut cursor = None;
    let mut entries = Vec::new();
    loop {
        let request = m::FileListRequest {
            request_id: uuid::Uuid::new_v4().to_string(),
            path: path.to_string(),
            cursor: cursor.clone(),
        };
        match operation(reader, writer, host, Operation::FileList { request }).await {
            Ok(OperationResult::FileList(page)) => {
                let next = page.entries.last().map(|entry| entry.name.clone());
                let truncated = page.truncated;
                entries.extend(page.entries);
                if !truncated {
                    return Ok(entries);
                }
                let Some(next) = next else {
                    let message = "directory page was truncated with no entries";
                    return Err(OpError::internal(message));
                };
                cursor = Some(next);
            }
            Ok(_) => return Err(wrong_answer()),
            Err(error) => return Err(error),
        }
    }
}

async fn put_tree<R, W>(
    reader: &mut tokio::io::BufReader<R>,
    writer: &mut W,
    host: &HostView,
    remote: &str,
    local: &Path,
    depth: u32,
) -> (Value, i32)
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    match put_tree_counted(reader, writer, host, remote, local, depth).await {
        Ok(copied) => ok_tree(copied, remote, "put"),
        Err(failed) => failed,
    }
}

async fn put_tree_counted<R, W>(
    reader: &mut tokio::io::BufReader<R>,
    writer: &mut W,
    host: &HostView,
    remote: &str,
    local: &Path,
    depth: u32,
) -> Result<Copied, (Value, i32)>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    if depth > TREE_DEPTH_MAX {
        return Err(failure("INVALID_REQUEST", "directory is too deep"));
    }
    let meta = std::fs::symlink_metadata(local)
        .map_err(|error| failure("NOT_FOUND", &error.to_string()))?;
    if meta.file_type().is_symlink() {
        return Err(failure(
            "UNSUPPORTED_PATH",
            &format!("refusing to copy symlink {}", local.display()),
        ));
    }
    if meta.is_file() {
        let (value, code) = put_file(reader, writer, host, local, remote).await;
        if code != EXIT_OK {
            return Err((value, code));
        }
        return Ok(Copied {
            bytes: value.get("bytes").and_then(Value::as_u64).unwrap_or(0),
            files: 1,
            dirs: 0,
        });
    }
    if !meta.is_dir() {
        return Err(failure(
            "UNSUPPORTED_PATH",
            &format!("refusing to copy {}", local.display()),
        ));
    }
    mkdir_remote(reader, writer, host, remote)
        .await
        .map_err(OpError::into_failure)?;
    let mut copied = Copied {
        bytes: 0,
        files: 0,
        dirs: 1,
    };
    for child in
        std::fs::read_dir(local).map_err(|error| failure("INTERNAL", &error.to_string()))?
    {
        let child = child.map_err(|error| failure("INTERNAL", &error.to_string()))?;
        let name = child
            .file_name()
            .into_string()
            .map_err(|_| failure("INVALID_PATH", "a child name is not utf-8"))?;
        let child_remote =
            join_remote(remote, &name).map_err(|message| failure("INVALID_PATH", &message))?;
        let nested = Box::pin(put_tree_counted(
            reader,
            writer,
            host,
            &child_remote,
            &local.join(name),
            depth + 1,
        ))
        .await?;
        copied.bytes += nested.bytes;
        copied.files += nested.files;
        copied.dirs += nested.dirs;
    }
    Ok(copied)
}

#[allow(dead_code)]
async fn get_any<R, W>(
    reader: &mut tokio::io::BufReader<R>,
    writer: &mut W,
    host: &HostView,
    local: &Path,
    remote: &str,
) -> (Value, i32)
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    type NoWorker = fn() -> std::future::Ready<
        Result<
            (
                tokio::io::BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
                tokio::io::WriteHalf<tokio::io::DuplexStream>,
            ),
            String,
        >,
    >;
    get_any_pipelined(
        reader,
        writer,
        host,
        local,
        remote,
        Option::<NoWorker>::None,
    )
    .await
}

async fn get_any_pipelined<R, W, C, CFut, WR, WW>(
    reader: &mut tokio::io::BufReader<R>,
    writer: &mut W,
    host: &HostView,
    local: &Path,
    remote: &str,
    connect_worker: Option<C>,
) -> (Value, i32)
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
    C: Fn() -> CFut,
    CFut: std::future::Future<Output = Result<(tokio::io::BufReader<WR>, WW), String>>,
    WR: tokio::io::AsyncRead + Unpin,
    WW: tokio::io::AsyncWrite + Unpin,
{
    match list_all(reader, writer, host, remote).await {
        Ok(_) => match get_tree_counted(reader, writer, host, remote, local, 0).await {
            Ok(copied) => ok_tree(copied, remote, "get"),
            Err(failed) => failed,
        },
        Err(error) if error.code == "NOT_DIRECTORY" => match local_destination(local, remote) {
            Ok(local) => {
                get_file_pipelined(reader, writer, host, &local, remote, connect_worker).await
            }
            Err(message) => failure("INVALID_PATH", &message),
        },
        Err(error) => error.into_failure(),
    }
}

async fn get_tree_counted<R, W>(
    reader: &mut tokio::io::BufReader<R>,
    writer: &mut W,
    host: &HostView,
    remote: &str,
    local: &Path,
    depth: u32,
) -> Result<Copied, (Value, i32)>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    if depth > TREE_DEPTH_MAX {
        return Err(failure("INVALID_REQUEST", "directory is too deep"));
    }
    ensure_local_dir(local)?;
    let entries = list_all(reader, writer, host, remote)
        .await
        .map_err(OpError::into_failure)?;
    let mut copied = Copied {
        bytes: 0,
        files: 0,
        dirs: 1,
    };
    for entry in entries {
        let child_remote = join_remote(remote, &entry.name)
            .map_err(|message| failure("INVALID_PATH", &message))?;
        let child_local =
            local_child(local, &entry.name).map_err(|message| failure("INVALID_PATH", &message))?;
        match entry.kind {
            m::FileKind::Dir => {
                let nested = Box::pin(get_tree_counted(
                    reader,
                    writer,
                    host,
                    &child_remote,
                    &child_local,
                    depth + 1,
                ))
                .await?;
                copied.bytes += nested.bytes;
                copied.files += nested.files;
                copied.dirs += nested.dirs;
            }
            m::FileKind::File => {
                let (value, code) =
                    get_file(reader, writer, host, &child_local, &child_remote).await;
                if code != EXIT_OK {
                    return Err((value, code));
                }
                copied.bytes += value.get("bytes").and_then(Value::as_u64).unwrap_or(0);
                copied.files += 1;
            }
            m::FileKind::Symlink | m::FileKind::Other => {
                return Err(failure(
                    "UNSUPPORTED_PATH",
                    &format!("refusing to copy {}", entry.name),
                ))
            }
        }
    }
    Ok(copied)
}

fn ok_copy(bytes: u64, path: &str, direction: &str) -> (Value, i32) {
    (
        json!({
            "ok": true,
            "direction": direction,
            "bytes": bytes,
            "path": path,
            "message": format!("copied {bytes} bytes {direction} {path}"),
        }),
        EXIT_OK,
    )
}

async fn operation<R, W>(
    reader: &mut tokio::io::BufReader<R>,
    writer: &mut W,
    host: &HostView,
    operation: Operation,
) -> Result<OperationResult, OpError>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    let response = exchange(
        reader,
        writer,
        &DaemonRequest::PairedHostOperation {
            request: OperationRequest {
                host_id: host.host_id.clone(),
                generation: host.generation,
                operation,
            },
        },
    )
    .await
    .map_err(OpError::internal)?;
    match response {
        DaemonResponse::PairedHostOperationOk { response } => Ok(response.result),
        DaemonResponse::PairedHostOperationError { error } => {
            let message = error
                .machine_error
                .as_ref()
                .map(|machine| machine.message.clone())
                .filter(|message| !message.is_empty())
                .unwrap_or_else(|| error.code.clone());
            Err(OpError {
                code: error.code,
                message,
            })
        }
        other => {
            let message = format!("unexpected operation response: {other:?}");
            Err(OpError::internal(message))
        }
    }
}

pub(crate) fn map_service(error: &crate::paired_host::service::ServiceError) -> (Value, i32) {
    (
        json!({ "ok": false, "code": error.code, "message": error.message }),
        EXIT_REFUSED,
    )
}

pub(crate) async fn handshake<R, W>(
    reader: &mut tokio::io::BufReader<R>,
    writer: &mut W,
) -> Result<(), String>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    match exchange(
        reader,
        writer,
        &DaemonRequest::Handshake {
            version: DAEMON_PROTOCOL_VERSION,
            token: crate::daemon::client::read_transport_token(),
        },
    )
    .await?
    {
        DaemonResponse::HandshakeOk { .. } => Ok(()),
        DaemonResponse::ProtocolMismatch { .. } => {
            Err("the daemon speaks another protocol version".into())
        }
        other => Err(format!("unexpected handshake response: {other:?}")),
    }
}

pub(crate) async fn exchange<R, W>(
    reader: &mut tokio::io::BufReader<R>,
    writer: &mut W,
    request: &DaemonRequest,
) -> Result<DaemonResponse, String>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let mut line = serde_json::to_string(request).map_err(|error| error.to_string())?;
    line.push('\n');
    writer
        .write_all(line.as_bytes())
        .await
        .map_err(|error| error.to_string())?;
    writer.flush().await.map_err(|error| error.to_string())?;
    let mut response = String::new();
    if reader
        .read_line(&mut response)
        .await
        .map_err(|error| error.to_string())?
        == 0
    {
        return Err("the daemon closed the connection".into());
    }
    serde_json::from_str(response.trim())
        .map_err(|error| format!("unreadable daemon response: {error}"))
}

#[cfg(unix)]
pub(crate) async fn connect_daemon() -> Result<tokio::net::UnixStream, (Value, i32)> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let path = crate::daemon::server::get_socket_path();
    let not_running = || {
        (
            json!({ "ok": false, "code": "NOT_FOUND", "message": format!("no Ferryx daemon is listening at {}", path.display()) }),
            EXIT_NOT_FOUND,
        )
    };
    let metadata = std::fs::symlink_metadata(&path).map_err(|_| not_running())?;
    // SAFETY: getuid takes no arguments, dereferences nothing and cannot fail.
    let uid = unsafe { libc::getuid() };
    if !metadata.file_type().is_socket() || metadata.uid() != uid {
        return Err((
            json!({ "ok": false, "code": "FORBIDDEN", "message": "the daemon socket is not a socket owned by this user" }),
            EXIT_REFUSED,
        ));
    }
    tokio::net::UnixStream::connect(&path)
        .await
        .map_err(|_| not_running())
}

#[cfg(not(unix))]
pub(crate) async fn connect_daemon() -> Result<tokio::net::TcpStream, (Value, i32)> {
    let path = crate::daemon::server::get_socket_path();
    let not_running = || {
        (
            json!({ "ok": false, "code": "NOT_FOUND", "message": "no Ferryx daemon is listening" }),
            EXIT_NOT_FOUND,
        )
    };
    let port: u16 = tokio::fs::read_to_string(&path)
        .await
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .ok_or_else(not_running)?;
    tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .map_err(|_| not_running())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_accepts_put_and_get_and_rejects_two_remotes() {
        let put = parse_file_cp(&[
            "ferryx".into(),
            "file".into(),
            "cp".into(),
            "./note.txt".into(),
            "omarchy:~/note.txt".into(),
        ])
        .unwrap();
        assert!(put.put);
        assert_eq!(put.host, "omarchy");
        assert_eq!(put.remote_path, "~/note.txt");
        let get = parse_file_cp(&[
            "ferryx".into(),
            "file".into(),
            "cp".into(),
            "box:/tmp/a.txt".into(),
            "C:/local/a.txt".into(),
            "--json".into(),
        ])
        .unwrap();
        assert!(!get.put);
        assert!(get.json);
        assert_eq!(get.local_path, PathBuf::from("C:/local/a.txt"));
        assert!(parse_file_cp(&[
            "ferryx".into(),
            "file".into(),
            "cp".into(),
            "a:~/x".into(),
            "b:~/y".into()
        ])
        .is_err());
        assert!(parse_file_cp(&[
            "ferryx".into(),
            "file".into(),
            "cp".into(),
            "note.txt".into(),
            "other.txt".into()
        ])
        .is_err());
    }

    #[test]
    fn join_remote_uses_the_caller_path_and_refuses_a_climb() {
        assert_eq!(join_remote("~/notes", "a.txt").unwrap(), "~/notes/a.txt");
        assert_eq!(join_remote("~", "a.txt").unwrap(), "~/a.txt");
        assert_eq!(
            join_remote("C:\\notes", "a.txt").unwrap(),
            "C:\\notes\\a.txt"
        );
        assert!(join_remote("/tmp", "..").is_err());
        assert!(join_remote("/tmp", "a/b").is_err());
    }

    #[test]
    fn local_child_stays_under_the_root() {
        let root = std::env::temp_dir();
        assert_eq!(local_child(&root, "a.txt").unwrap(), root.join("a.txt"));
        assert!(local_child(&root, "..").is_err());
        assert!(local_child(&root, "a/b").is_err());
        assert!(local_child(&root, "/etc").is_err());
        #[cfg(windows)]
        {
            assert!(local_child(&root, "C:x").is_err());
            assert!(local_child(&root, "C:\\x").is_err());
        }
    }

    fn host() -> HostView {
        HostView {
            host_id: "h".into(),
            relay_origin: "https://relay.ferryx.dev".into(),
            machine_id: "m".into(),
            display_label: "box".into(),
            grant_scope: crate::paired_host::inventory::GrantScope::Machine,
            generation: crate::scoped_contracts::Epoch(1),
            auth_status: AuthStatus::Paired,
            online: true,
            ssh_host_id: None,
            device_id: None,
            unavailable_reason: None,
            published_origins: Vec::new(),
        }
    }

    /// The host's real refusal, carried through the client's error projection and the daemon
    /// wire, exactly as a live copy sees it.
    fn host_refusal(code: &str) -> DaemonResponse {
        let body = serde_json::to_vec(&m::ErrorEnvelope {
            error: m::MachineError {
                code: code.into(),
                message: code.into(),
                retryable: false,
                request_id: "3941b9de-b16d-4d9a-ae0a-118f90fd91f4".into(),
                details: serde_json::Map::new(),
            },
        })
        .unwrap();
        DaemonResponse::PairedHostOperationError {
            error: crate::paired_host::client::map_operation_http_error(
                reqwest::StatusCode::BAD_REQUEST,
                None,
                None,
                &body,
            ),
        }
    }

    fn ok(result: OperationResult) -> DaemonResponse {
        DaemonResponse::PairedHostOperationOk {
            response: crate::paired_host::client::OperationResponse {
                host_id: "h".into(),
                generation: crate::scoped_contracts::Epoch(1),
                result,
            },
        }
    }

    type Reader = tokio::io::BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>;
    type Writer = tokio::io::WriteHalf<tokio::io::DuplexStream>;

    /// Answers every operation the copy sends with answer, as the daemon would.
    fn fake_daemon<F>(answer: F) -> (Reader, Writer, tokio::task::JoinHandle<()>)
    where
        F: Fn(Operation) -> DaemonResponse + Send + 'static,
    {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let (client, server) = tokio::io::duplex(256 * 1024);
        let daemon = tokio::spawn(async move {
            let (read_half, mut write_half) = tokio::io::split(server);
            let mut lines = tokio::io::BufReader::new(read_half).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let response = match serde_json::from_str::<DaemonRequest>(&line).unwrap() {
                    DaemonRequest::PairedHostOperation { request } => answer(request.operation),
                    other => panic!("unexpected request {other:?}"),
                };
                let mut text = serde_json::to_string(&response).unwrap();
                text.push('\n');
                write_half.write_all(text.as_bytes()).await.unwrap();
            }
        });
        let (read_half, write_half) = tokio::io::split(client);
        (tokio::io::BufReader::new(read_half), write_half, daemon)
    }

    #[tokio::test]
    async fn get_of_a_plain_file_falls_back_from_the_host_not_directory_refusal() {
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("a.txt");
        let (mut reader, mut writer, daemon) = fake_daemon(|operation| match operation {
            Operation::FileList { .. } => host_refusal("NOT_DIRECTORY"),
            Operation::FileRead { request } => {
                assert!(
                    request.copy,
                    "a copy read must refuse symlinks and skip the viewer cap"
                );
                ok(OperationResult::FileRead(m::FileReadResult {
                    resolved_path: "/h/a.txt".into(),
                    total_bytes: 5,
                    offset: 0,
                    data: base64::engine::general_purpose::STANDARD.encode(b"hello"),
                    eof: true,
                    version: "v1".into(),
                }))
            }
            other => panic!("unexpected operation {other:?}"),
        });
        let (value, code) = get_any(&mut reader, &mut writer, &host(), &local, "~/a.txt").await;
        daemon.abort();
        assert_eq!(code, EXIT_OK, "{value}");
        assert_eq!(std::fs::read(&local).unwrap(), b"hello");
    }

    #[tokio::test]
    async fn get_into_an_existing_directory_keeps_the_remote_name() {
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path();
        let (mut reader, mut writer, daemon) = fake_daemon(|operation| match operation {
            Operation::FileList { .. } => host_refusal("NOT_DIRECTORY"),
            Operation::FileRead { .. } => ok(OperationResult::FileRead(m::FileReadResult {
                resolved_path: "/h/a.txt".into(),
                total_bytes: 5,
                offset: 0,
                data: base64::engine::general_purpose::STANDARD.encode(b"hello"),
                eof: true,
                version: "v1".into(),
            })),
            other => panic!("unexpected operation {other:?}"),
        });
        let (value, code) = get_any(&mut reader, &mut writer, &host(), local, "~/a.txt").await;
        daemon.abort();
        assert_eq!(code, EXIT_OK, "{value}");
        assert_eq!(std::fs::read(local.join("a.txt")).unwrap(), b"hello");
    }

    #[tokio::test]
    async fn a_host_refusal_keeps_its_documented_exit_code() {
        let cases = [
            ("NOT_FOUND", EXIT_NOT_FOUND),
            ("PERMISSION_DENIED", EXIT_REFUSED),
        ];
        for (refusal, expected) in cases {
            let dir = tempfile::tempdir().unwrap();
            let local = dir.path().join("a.txt");
            let (mut reader, mut writer, daemon) = fake_daemon(move |_| host_refusal(refusal));
            let (value, code) = get_any(&mut reader, &mut writer, &host(), &local, "~/a.txt").await;
            daemon.abort();
            assert_eq!(code, expected, "{value}");
            assert_eq!(value["code"], refusal);
        }
    }

    #[tokio::test]
    async fn put_restarts_once_when_the_host_reports_staging_lost() {
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("a.txt");
        std::fs::write(&local, b"hello").unwrap();
        let uploads = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = uploads.clone();
        let (mut reader, mut writer, daemon) = fake_daemon(move |operation| match operation {
            Operation::FileWrite { request } => {
                let mut seen = seen.lock().unwrap();
                seen.push(request.upload_id.clone());
                if seen.len() == 1 {
                    host_refusal("STAGING_LOST")
                } else {
                    ok(OperationResult::FileWrite(m::FileWriteResult {
                        path: "/h/a.txt".into(),
                        offset: 0,
                        complete: true,
                    }))
                }
            }
            other => panic!("unexpected operation {other:?}"),
        });
        let (value, code) = put_file(&mut reader, &mut writer, &host(), &local, "~/a.txt").await;
        daemon.abort();
        assert_eq!(code, EXIT_OK, "{value}");
        let uploads = uploads.lock().unwrap();
        assert_eq!(uploads.len(), 2);
        assert_ne!(uploads[0], uploads[1], "the restart uses a fresh upload id");
    }

    #[tokio::test]
    async fn put_file_pipelined_waits_for_all_non_final_chunks_before_completing() {
        use std::sync::{Arc, Mutex};
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("multi.bin");
        let chunk_len = m::FILE_WRITE_CHUNK_MAX_BYTES as usize;
        let payload: Vec<u8> = (0..(chunk_len * 4)).map(|i| (i % 251) as u8).collect();
        std::fs::write(&local, &payload).unwrap();

        let received = Arc::new(Mutex::new(vec![0u8; payload.len()]));
        let seen_offsets = Arc::new(Mutex::new(Vec::<u64>::new()));
        let make_handler = {
            let received = Arc::clone(&received);
            let seen_offsets = Arc::clone(&seen_offsets);
            move || {
                let received = Arc::clone(&received);
                let seen_offsets = Arc::clone(&seen_offsets);
                move |operation: Operation| match operation {
                    Operation::FileWrite { request } => {
                        let bytes = base64::engine::general_purpose::STANDARD
                            .decode(&request.data)
                            .unwrap();
                        let start = request.offset as usize;
                        received.lock().unwrap()[start..start + bytes.len()]
                            .copy_from_slice(&bytes);
                        seen_offsets.lock().unwrap().push(request.offset);
                        let complete = request.offset + bytes.len() as u64 == request.total_bytes;
                        ok(OperationResult::FileWrite(m::FileWriteResult {
                            path: "/h/multi.bin".into(),
                            offset: request.offset,
                            complete,
                        }))
                    }
                    other => panic!("unexpected operation {other:?}"),
                }
            }
        };

        let (mut reader, mut writer, daemon) = fake_daemon(make_handler());
        let bg_tasks = Arc::new(Mutex::new(Vec::new()));
        let bg_tasks_clone = Arc::clone(&bg_tasks);
        let connect = move || {
            let (r, w, handle) = fake_daemon(make_handler());
            bg_tasks_clone.lock().unwrap().push(handle);
            async move { Ok::<_, String>((r, w)) }
        };

        let (value, code) = put_file_pipelined(
            &mut reader,
            &mut writer,
            &host(),
            &local,
            "~/multi.bin",
            Some(connect),
        )
        .await;
        daemon.abort();
        for task in bg_tasks.lock().unwrap().drain(..) {
            task.abort();
        }

        assert_eq!(code, EXIT_OK, "{value}");
        assert_eq!(*received.lock().unwrap(), payload);
        let offsets = seen_offsets.lock().unwrap();
        assert_eq!(offsets.len(), 4);
        assert_eq!(
            *offsets.last().unwrap(),
            (chunk_len * 3) as u64,
            "final completing chunk must arrive strictly after all non-final chunks: {offsets:?}"
        );
    }

    #[tokio::test]
    async fn get_file_pipelined_fetches_multi_chunk_file_and_publishes_atomically() {
        use std::sync::{Arc, Mutex};
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("download.bin");
        let chunk_len = m::FILE_READ_CHUNK_MAX_BYTES as usize;
        let payload = Arc::new(
            (0..(chunk_len * 3 + 1234))
                .map(|i| (i % 239) as u8)
                .collect::<Vec<u8>>(),
        );

        let make_handler = {
            let payload = Arc::clone(&payload);
            move || {
                let payload = Arc::clone(&payload);
                move |operation: Operation| match operation {
                    Operation::FileRead { request } => {
                        let start = request.offset as usize;
                        let end = (start + request.length as usize).min(payload.len());
                        ok(OperationResult::FileRead(m::FileReadResult {
                            resolved_path: "/h/download.bin".into(),
                            total_bytes: payload.len() as u64,
                            offset: request.offset,
                            data: base64::engine::general_purpose::STANDARD
                                .encode(&payload[start..end]),
                            eof: end == payload.len(),
                            version: "v-pipe-1".into(),
                        }))
                    }
                    other => panic!("unexpected operation {other:?}"),
                }
            }
        };

        let (mut reader, mut writer, daemon) = fake_daemon(make_handler());
        let bg_tasks = Arc::new(Mutex::new(Vec::new()));
        let bg_tasks_clone = Arc::clone(&bg_tasks);
        let connect = move || {
            let (r, w, handle) = fake_daemon(make_handler());
            bg_tasks_clone.lock().unwrap().push(handle);
            async move { Ok::<_, String>((r, w)) }
        };

        let (value, code) = get_file_pipelined(
            &mut reader,
            &mut writer,
            &host(),
            &local,
            "~/download.bin",
            Some(connect),
        )
        .await;
        daemon.abort();
        for task in bg_tasks.lock().unwrap().drain(..) {
            task.abort();
        }

        assert_eq!(code, EXIT_OK, "{value}");
        assert_eq!(std::fs::read(&local).unwrap(), *payload);
        let entries: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["download.bin".to_owned()]);
    }
}
