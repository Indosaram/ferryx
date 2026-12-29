//! Server-managed detached async remote command jobs (`execJobsV1`).
//!
//! Unlike `GET /api/v1/exec/stream`, which ties the child process tree to one WebSocket
//! connection, `/api/v1/exec/jobs*` spawns detached process trees owned by
//! [`ExecJobRegistry`] on [`RemoteGatewayState`]. Jobs survive HTTP/WebSocket disconnects
//! and long silent pauses, retain bounded stdout/stderr output in an incremental ring
//! buffer, enforce `Machine` + `Control` authorization and live device revocation, and
//! guarantee full process-tree teardown on `DELETE`, device revocation, or daemon shutdown.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::extract::rejection::JsonRejection;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use base64::Engine as _;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;

pub use ferryx_daemon_client::remote::exec_api::{
    valid_exec_job_id, ExecJobDeleteResponse, ExecJobOutputChunk, ExecJobOutputResponse,
    ExecJobOutputStream, ExecJobSignalRequest, ExecJobSignalResponse, ExecJobStartRequest,
    ExecJobStatus, ExecJobSummary, EXEC_JOBS_CAPABILITY, EXEC_JOB_DEFAULT_MAX_OUTPUT_BYTES,
    EXEC_JOB_DEFAULT_OUTPUT_LIMIT, EXEC_JOB_MAX_OUTPUT_LIMIT,
};

use super::exec_api::{
    exit_signal, resolve_exec_cwd, ExecSignal, EXEC_CHUNK_MAX_BYTES, EXEC_OUTPUT_DRAIN_TIMEOUT,
};
use super::server::{machine_control_device, machine_error, machine_error_with_details};
use super::state::RemoteGatewayState;

/// Default maximum number of jobs retained concurrently in the registry.
pub const EXEC_JOB_DEFAULT_MAX_JOBS: usize = 64;
/// Default TTL for completed/failed/signaled/cancelled jobs before automatic GC.
pub const EXEC_JOB_DEFAULT_COMPLETED_TTL: Duration = Duration::from_secs(15 * 60);

#[cfg(windows)]
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Registry limits and retention parameters.
#[derive(Debug, Clone, Copy)]
pub struct ExecJobConfig {
    pub max_jobs: usize,
    pub max_output_bytes: usize,
    pub completed_ttl: Duration,
    pub drain_timeout: Duration,
}

impl Default for ExecJobConfig {
    fn default() -> Self {
        Self {
            max_jobs: EXEC_JOB_DEFAULT_MAX_JOBS,
            max_output_bytes: EXEC_JOB_DEFAULT_MAX_OUTPUT_BYTES,
            completed_ttl: EXEC_JOB_DEFAULT_COMPLETED_TTL,
            drain_timeout: EXEC_OUTPUT_DRAIN_TIMEOUT,
        }
    }
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Cross-platform detached process-tree guard
// ---------------------------------------------------------------------------

#[cfg(unix)]
fn unix_pid_valid(pid: u32) -> Option<libc::pid_t> {
    if pid == 0 || pid > i32::MAX as u32 {
        None
    } else {
        Some(pid as libc::pid_t)
    }
}

#[cfg(unix)]
fn unix_signal_process_tree(pid: u32, sig: libc::c_int) -> bool {
    let Some(pgid) = unix_pid_valid(pid) else {
        return false;
    };
    // SAFETY: killpg(2) / kill(2) take plain integers; pgid is validated > 0 and <= i32::MAX.
    unsafe {
        if libc::killpg(pgid, sig) == 0 {
            return true;
        }
        libc::kill(pgid, sig) == 0
    }
}

#[cfg(windows)]
struct WindowsJobObject(windows_sys::Win32::Foundation::HANDLE);

// SAFETY: Windows kernel Job Object handles are process-global and thread-safe to
// assign, terminate, and close from any thread.
#[cfg(windows)]
unsafe impl Send for WindowsJobObject {}
#[cfg(windows)]
unsafe impl Sync for WindowsJobObject {}

#[cfg(windows)]
impl WindowsJobObject {
    fn create_kill_on_close() -> Option<Self> {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::JobObjects::{
            CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };
        // SAFETY: Passing null security attributes and null name creates an anonymous job object.
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() {
            return None;
        }
        // SAFETY: Plain C struct initialized to zero before setting LimitFlags.
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok = unsafe {
            SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const std::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if ok == 0 {
            unsafe {
                CloseHandle(handle);
            }
            return None;
        }
        Some(Self(handle))
    }

    fn assign_process(&self, process_handle: windows_sys::Win32::Foundation::HANDLE) -> bool {
        use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
        if process_handle.is_null() {
            return false;
        }
        // SAFETY: Both handles are valid kernel handles owned by this process.
        unsafe { AssignProcessToJobObject(self.0, process_handle) != 0 }
    }

    fn terminate(&self) {
        use windows_sys::Win32::System::JobObjects::TerminateJobObject;
        // SAFETY: Valid job handle; exit code 1 terminates every process in the job.
        unsafe {
            TerminateJobObject(self.0, 1);
        }
    }
}

#[cfg(windows)]
impl Drop for WindowsJobObject {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        if !self.0.is_null() {
            // SAFETY: Closing the final handle with JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
            // guarantees every remaining process in the job (including grandchildren) terminates.
            unsafe {
                CloseHandle(self.0);
            }
            self.0 = std::ptr::null_mut();
        }
    }
}

#[cfg(windows)]
fn windows_taskkill_tree(pid: u32) {
    use std::os::windows::process::CommandExt;
    if pid == 0 {
        return;
    }
    let mut cmd = std::process::Command::new("taskkill");
    cmd.args(["/T", "/F", "/PID", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW);
    // Run off the caller's lock/async thread so Drop never stalls.
    std::thread::spawn(move || {
        let _ = cmd.status();
    });
}

/// Owns the OS-level process-tree handle for one detached job.
///
/// Owned by [`ExecJobEntry`] inside [`ExecJobRegistry`], never by an HTTP request or
/// WebSocket handler. Dropping an armed guard terminates the entire process tree
/// (including grandchildren) on Unix (`killpg` on the `setsid` session/group) and
/// Windows (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` + `taskkill /T /F` fallback).
struct DetachedProcessTreeGuard {
    pid: Option<u32>,
    #[cfg(windows)]
    job: Option<WindowsJobObject>,
}

impl DetachedProcessTreeGuard {
    fn attach(child: &tokio::process::Child) -> Self {
        let pid = child.id();
        #[cfg(windows)]
        let job = {
            let job_obj = WindowsJobObject::create_kill_on_close();
            if let (Some(j), Some(raw)) = (job_obj, child.raw_handle()) {
                if j.assign_process(raw as windows_sys::Win32::Foundation::HANDLE) {
                    Some(j)
                } else {
                    // Drop the unused job object; fallback will use taskkill /T /F.
                    None
                }
            } else {
                None
            }
        };
        Self {
            pid,
            #[cfg(windows)]
            job,
        }
    }

    fn signal(&self, sig: ExecSignal) -> bool {
        #[cfg(unix)]
        {
            self.pid
                .is_some_and(|pid| unix_signal_process_tree(pid, sig.raw()))
        }
        #[cfg(windows)]
        {
            let _ = sig;
            if let Some(job) = self.job.as_ref() {
                job.terminate();
                return true;
            }
            if let Some(pid) = self.pid {
                windows_taskkill_tree(pid);
                return true;
            }
            false
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = sig;
            false
        }
    }

    fn kill_now(&mut self) {
        let pid = self.pid.take();
        #[cfg(unix)]
        if let Some(pid) = pid {
            let _ = unix_signal_process_tree(pid, libc::SIGKILL);
        }
        #[cfg(windows)]
        {
            if let Some(job) = self.job.take() {
                job.terminate();
                drop(job);
            } else if let Some(pid) = pid {
                windows_taskkill_tree(pid);
            }
        }
        #[cfg(not(any(unix, windows)))]
        let _ = pid;
    }

    fn disarm(&mut self) {
        self.pid = None;
        #[cfg(windows)]
        {
            // Dropping the job handle closes it; all pipes are already drained.
            let _ = self.job.take();
        }
    }
}

impl Drop for DetachedProcessTreeGuard {
    fn drop(&mut self) {
        self.kill_now();
    }
}

// ---------------------------------------------------------------------------
// Bounded ring-buffer output storage
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct StoredChunk {
    stream: ExecJobOutputStream,
    offset: u64,
    bytes: Vec<u8>,
}

#[derive(Debug)]
struct OutputRingBuffer {
    max_bytes: usize,
    buffered_bytes: usize,
    base_offset: u64,
    total_bytes: u64,
    truncated: bool,
    chunks: VecDeque<StoredChunk>,
}

struct OutputReadSlice {
    offset: u64,
    next_offset: u64,
    total_bytes: u64,
    base_offset: u64,
    truncated: bool,
    dropped_bytes: u64,
    combined: Vec<u8>,
    chunks: Vec<ExecJobOutputChunk>,
}

impl OutputRingBuffer {
    fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            buffered_bytes: 0,
            base_offset: 0,
            total_bytes: 0,
            truncated: false,
            chunks: VecDeque::new(),
        }
    }

    fn push(&mut self, stream: ExecJobOutputStream, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        let start_offset = self.total_bytes;
        self.total_bytes = self.total_bytes.saturating_add(data.len() as u64);

        if self.max_bytes == 0 {
            self.base_offset = self.total_bytes;
            self.truncated = true;
            return;
        }

        if data.len() >= self.max_bytes {
            self.chunks.clear();
            let keep_from = data.len() - self.max_bytes;
            let kept = data[keep_from..].to_vec();
            let kept_offset = start_offset.saturating_add(keep_from as u64);
            self.base_offset = kept_offset;
            self.buffered_bytes = kept.len();
            if kept_offset > 0 {
                self.truncated = true;
            }
            self.chunks.push_back(StoredChunk {
                stream,
                offset: kept_offset,
                bytes: kept,
            });
            return;
        }

        self.chunks.push_back(StoredChunk {
            stream,
            offset: start_offset,
            bytes: data.to_vec(),
        });
        self.buffered_bytes += data.len();

        while self.buffered_bytes > self.max_bytes {
            let overflow = self.buffered_bytes - self.max_bytes;
            let Some(front) = self.chunks.front_mut() else {
                self.buffered_bytes = 0;
                break;
            };
            if front.bytes.len() <= overflow {
                let dropped = front.bytes.len();
                self.chunks.pop_front();
                self.buffered_bytes -= dropped;
                self.base_offset = self.base_offset.saturating_add(dropped as u64);
                self.truncated = true;
            } else {
                front.bytes.drain(..overflow);
                front.offset = front.offset.saturating_add(overflow as u64);
                self.buffered_bytes -= overflow;
                self.base_offset = self.base_offset.saturating_add(overflow as u64);
                self.truncated = true;
            }
        }
    }

    fn read(&self, req_offset: u64, limit: usize) -> OutputReadSlice {
        let effective_limit = limit.min(EXEC_JOB_MAX_OUTPUT_LIMIT);
        let (effective_offset, dropped_bytes, truncated) = if req_offset < self.base_offset {
            (self.base_offset, self.base_offset - req_offset, true)
        } else if req_offset > self.total_bytes {
            (self.total_bytes, 0, false)
        } else {
            (req_offset, 0, false)
        };

        let mut remaining = effective_limit;
        let mut combined = Vec::new();
        let mut out_chunks = Vec::new();
        let mut cursor = effective_offset;

        if remaining > 0 && effective_offset < self.total_bytes {
            for chunk in &self.chunks {
                let chunk_end = chunk.offset.saturating_add(chunk.bytes.len() as u64);
                if chunk_end <= cursor {
                    continue;
                }
                if remaining == 0 {
                    break;
                }
                let start_in_chunk = cursor.saturating_sub(chunk.offset) as usize;
                let avail = chunk.bytes.len().saturating_sub(start_in_chunk);
                let take = avail.min(remaining);
                if take == 0 {
                    continue;
                }
                let slice = &chunk.bytes[start_in_chunk..start_in_chunk + take];
                combined.extend_from_slice(slice);
                out_chunks.push(ExecJobOutputChunk {
                    stream: chunk.stream,
                    offset: cursor,
                    data: String::from_utf8_lossy(slice).into_owned(),
                    data_base64: base64::engine::general_purpose::STANDARD.encode(slice),
                });
                cursor = cursor.saturating_add(take as u64);
                remaining -= take;
            }
        }

        OutputReadSlice {
            offset: effective_offset,
            next_offset: cursor,
            total_bytes: self.total_bytes,
            base_offset: self.base_offset,
            truncated,
            dropped_bytes,
            combined,
            chunks: out_chunks,
        }
    }
}

// ---------------------------------------------------------------------------
// Job entry & registry
// ---------------------------------------------------------------------------

struct ExecJobInner {
    status: ExecJobStatus,
    exit_code: Option<i32>,
    signal: Option<i32>,
    finished_at: Option<Instant>,
    finished_at_ms: Option<u64>,
    output: OutputRingBuffer,
    process_guard: Option<DetachedProcessTreeGuard>,
    tasks: Vec<tokio::task::AbortHandle>,
}

struct ExecJobEntry {
    id: String,
    owner_device_id: String,
    created_at: Instant,
    created_at_ms: u64,
    inner: Mutex<ExecJobInner>,
}

impl ExecJobEntry {
    fn summary(&self) -> ExecJobSummary {
        let inner = self.inner.lock();
        let elapsed_ms = match inner.finished_at {
            Some(done) => done.saturating_duration_since(self.created_at).as_millis(),
            None => self.created_at.elapsed().as_millis(),
        }
        .min(u128::from(u64::MAX)) as u64;
        ExecJobSummary {
            job_id: self.id.clone(),
            status: inner.status,
            exit_code: inner.exit_code,
            signal: inner.signal,
            elapsed_ms,
            output_byte_cursor: inner.output.total_bytes,
            base_offset: inner.output.base_offset,
            truncated: inner.output.truncated,
            created_at_ms: self.created_at_ms,
            finished_at_ms: inner.finished_at_ms,
        }
    }

    fn is_expired(&self, ttl: Duration) -> bool {
        let inner = self.inner.lock();
        inner.status.is_terminal() && inner.finished_at.is_some_and(|t| t.elapsed() >= ttl)
    }

    /// Terminates the process tree if running, aborts background tasks, and marks
    /// the job as `Cancelled` when it was not yet terminal. Returns `true` if the
    /// job was still running before termination.
    fn terminate_and_cancel(&self) -> bool {
        let mut inner = self.inner.lock();
        let was_running = !inner.status.is_terminal();
        if was_running {
            inner.status = ExecJobStatus::Cancelled;
            inner.finished_at = Some(Instant::now());
            inner.finished_at_ms = Some(now_unix_ms());
        }
        if let Some(mut guard) = inner.process_guard.take() {
            guard.kill_now();
        }
        for handle in inner.tasks.drain(..) {
            handle.abort();
        }
        was_running
    }
}

/// Registry owning all detached async remote command jobs for a gateway instance.
pub struct ExecJobRegistry {
    config: Mutex<ExecJobConfig>,
    jobs: Mutex<HashMap<String, Arc<ExecJobEntry>>>,
}

impl Default for ExecJobRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ExecJobRegistry {
    pub fn new() -> Self {
        Self::with_config(ExecJobConfig::default())
    }

    pub fn with_config(config: ExecJobConfig) -> Self {
        Self {
            config: Mutex::new(config),
            jobs: Mutex::new(HashMap::new()),
        }
    }

    pub fn config(&self) -> ExecJobConfig {
        *self.config.lock()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_config_for_test(&self, config: ExecJobConfig) {
        *self.config.lock() = config;
    }

    pub fn job_count(&self) -> usize {
        self.jobs.lock().len()
    }

    /// Evicts terminal jobs whose retention TTL has elapsed.
    pub fn reap_expired(&self) -> usize {
        let ttl = self.config().completed_ttl;
        let mut jobs = self.jobs.lock();
        reap_expired_locked(&mut jobs, ttl)
    }

    /// Immediately terminates and reclaims all jobs owned by a revoked device.
    pub fn revoke_device(&self, device_id: &str) -> usize {
        let owned: Vec<Arc<ExecJobEntry>> = {
            let mut jobs = self.jobs.lock();
            let ids: Vec<String> = jobs
                .iter()
                .filter(|(_, entry)| entry.owner_device_id == device_id)
                .map(|(id, _)| id.clone())
                .collect();
            ids.into_iter().filter_map(|id| jobs.remove(&id)).collect()
        };
        let count = owned.len();
        for entry in owned {
            entry.terminate_and_cancel();
        }
        count
    }

    /// Immediately terminates every active job and reclaims all registry entries.
    /// Called on gateway/daemon shutdown and `Drop`.
    pub fn shutdown_all(&self) {
        let all: Vec<Arc<ExecJobEntry>> = {
            let mut jobs = self.jobs.lock();
            jobs.drain().map(|(_, entry)| entry).collect()
        };
        for entry in all {
            entry.terminate_and_cancel();
        }
    }
}

impl Drop for ExecJobRegistry {
    fn drop(&mut self) {
        self.shutdown_all();
    }
}

fn reap_expired_locked(jobs: &mut HashMap<String, Arc<ExecJobEntry>>, ttl: Duration) -> usize {
    let expired_ids: Vec<String> = jobs
        .iter()
        .filter(|(_, entry)| entry.is_expired(ttl))
        .map(|(id, _)| id.clone())
        .collect();
    let count = expired_ids.len();
    for id in expired_ids {
        if let Some(entry) = jobs.remove(&id) {
            // Ensure any residual tasks/guards are cleaned up.
            let mut inner = entry.inner.lock();
            if let Some(mut guard) = inner.process_guard.take() {
                guard.kill_now();
            }
            for handle in inner.tasks.drain(..) {
                handle.abort();
            }
        }
    }
    count
}

fn resolve_job_cwd(
    machine: Option<&crate::daemon::MachineServices>,
    workspace_id: Option<&str>,
    cwd: Option<&str>,
) -> Result<PathBuf, (&'static str, String)> {
    if let Some(machine) = machine {
        return resolve_exec_cwd(machine, workspace_id, cwd);
    }
    if workspace_id.map(str::trim).is_some_and(|s| !s.is_empty()) {
        return Err((
            "MACHINE_SERVICES_UNAVAILABLE",
            "Machine workspace services are unavailable".into(),
        ));
    }
    let candidate = match cwd.map(str::trim).filter(|s| !s.is_empty()) {
        Some(dir) => {
            if !Path::new(dir).is_absolute() {
                return Err((
                    "INVALID_PATH",
                    "A relative cwd needs a workspace; pass an absolute path".into(),
                ));
            }
            std::fs::canonicalize(dir)
                .map_err(|e| ("INVALID_PATH", format!("Cannot resolve cwd: {e}")))?
        }
        None => default_home_or_tmp(),
    };
    if !candidate.is_dir() {
        return Err(("NOT_DIRECTORY", "Requested cwd is not a directory".into()));
    }
    Ok(candidate)
}

fn default_home_or_tmp() -> PathBuf {
    for key in ["HOME", "USERPROFILE"] {
        if let Some(val) = std::env::var_os(key) {
            let p = PathBuf::from(val);
            if p.is_dir() {
                return p;
            }
        }
    }
    std::env::temp_dir()
}

fn spawn_job_pipe_reader<P>(
    mut pipe: P,
    stream: ExecJobOutputStream,
    entry: Arc<ExecJobEntry>,
    exited: &tokio::sync::watch::Receiver<bool>,
    drain_timeout: Duration,
) -> tokio::task::JoinHandle<bool>
where
    P: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    let mut exited = exited.clone();
    ferryx_foundation::task::spawn(async move {
        let mut buf = vec![0u8; EXEC_CHUNK_MAX_BYTES];
        let mut draining = *exited.borrow();
        loop {
            let read = if draining {
                match tokio::time::timeout(drain_timeout, pipe.read(&mut buf)).await {
                    Ok(read) => read,
                    Err(_) => return false,
                }
            } else {
                tokio::select! {
                    read = pipe.read(&mut buf) => read,
                    _ = exited.changed() => {
                        draining = true;
                        continue;
                    }
                }
            };
            match read {
                Ok(0) | Err(_) => return true,
                Ok(n) => {
                    entry.inner.lock().output.push(stream, &buf[..n]);
                }
            }
        }
    })
}

fn job_json_response<T: Serialize>(status: StatusCode, body: T) -> Response {
    (status, [(header::CACHE_CONTROL, "no-store")], Json(body)).into_response()
}

fn error_response(status: StatusCode, code: &str, message: impl AsRef<str>) -> Response {
    machine_error_with_details(status, code, message.as_ref(), serde_json::Map::new())
}

#[allow(clippy::result_large_err)]
fn lookup_owned_job(
    state: &RemoteGatewayState,
    device_id: &str,
    job_id: &str,
) -> Result<Arc<ExecJobEntry>, Response> {
    if !valid_exec_job_id(job_id) {
        return Err(error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            "Invalid exec job id",
        ));
    }
    let ttl = state.exec_jobs.config().completed_ttl;
    let mut jobs = state.exec_jobs.jobs.lock();
    reap_expired_locked(&mut jobs, ttl);
    let Some(entry) = jobs.get(job_id).cloned() else {
        return Err(error_response(
            StatusCode::NOT_FOUND,
            "JOB_NOT_FOUND",
            format!("Exec job '{job_id}' was not found"),
        ));
    };
    if entry.owner_device_id != device_id {
        return Err(machine_error(StatusCode::FORBIDDEN, "JOB_ACCESS_FORBIDDEN"));
    }
    Ok(entry)
}

// ---------------------------------------------------------------------------
// HTTP Route Handlers
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecJobOutputQuery {
    #[serde(default)]
    pub offset: Option<u64>,
    #[serde(default)]
    pub limit: Option<usize>,
}

/// `POST /api/v1/exec/jobs` — spawn a detached remote command job.
pub async fn create_job_handler(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: Result<Json<ExecJobStartRequest>, JsonRejection>,
) -> Response {
    let device = match machine_control_device(&state, &headers) {
        Ok(device) => device,
        Err(resp) => return *resp,
    };
    let mut revocation = match state.auth_manager.device_revocation(&device.id) {
        Ok(rx) => rx,
        Err(_) => return machine_error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED"),
    };
    if *revocation.borrow() {
        return machine_error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED");
    }

    let req = match body {
        Ok(Json(req)) => req,
        Err(err) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "INVALID_REQUEST",
                format!("Malformed exec job request: {err}"),
            );
        }
    };
    if req.command.trim().is_empty() {
        return error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            "Exec command cannot be empty",
        );
    }

    let config = state.exec_jobs.config();
    {
        let mut jobs = state.exec_jobs.jobs.lock();
        reap_expired_locked(&mut jobs, config.completed_ttl);
        if jobs.len() >= config.max_jobs {
            return error_response(
                StatusCode::TOO_MANY_REQUESTS,
                "JOB_LIMIT_REACHED",
                format!("Maximum concurrent exec jobs ({}) reached", config.max_jobs),
            );
        }
    }

    let cwd_res = {
        let machine = state.machine_services.as_ref().map(Arc::clone);
        let ws = req.workspace_id.clone();
        let cwd = req.cwd.clone();
        ferryx_foundation::blocking::run_blocking(move || {
            Ok(resolve_job_cwd(
                machine.as_deref(),
                ws.as_deref(),
                cwd.as_deref(),
            ))
        })
        .await
    };
    let cwd = match cwd_res {
        Ok(Ok(path)) => path,
        Ok(Err((code, message))) => {
            let status = match code {
                "NOT_FOUND" => StatusCode::NOT_FOUND,
                "MACHINE_SERVICES_UNAVAILABLE" => StatusCode::SERVICE_UNAVAILABLE,
                _ => StatusCode::BAD_REQUEST,
            };
            return error_response(status, code, message);
        }
        Err(err) => {
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "INTERNAL",
                format!("Failed to resolve cwd: {err}"),
            );
        }
    };

    // Re-check revocation after blocking cwd resolution to close any TOCTOU window.
    if *revocation.borrow() {
        return machine_error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED");
    }

    let mut cmd = tokio::process::Command::new(&req.command);
    cmd.args(&req.args)
        .current_dir(&cwd)
        .envs(&req.env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Lifecycle is owned by DetachedProcessTreeGuard inside ExecJobRegistry.
        .kill_on_drop(false);
    #[cfg(unix)]
    {
        // SAFETY: setsid(2) is async-signal-safe and places the child in a new
        // session and process group (pgid == sid == pid), detaching it from any
        // controlling terminal so killpg(-pgid, ...) terminates the whole tree.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "SPAWN_FAILED",
                format!("Failed to spawn '{}': {err}", req.command),
            );
        }
    };

    let mut guard = DetachedProcessTreeGuard::attach(&child);
    let job_id = uuid::Uuid::new_v4().to_string();
    let created_at = Instant::now();
    let created_at_ms = now_unix_ms();

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let entry = Arc::new(ExecJobEntry {
        id: job_id.clone(),
        owner_device_id: device.id.clone(),
        created_at,
        created_at_ms,
        inner: Mutex::new(ExecJobInner {
            status: ExecJobStatus::Running,
            exit_code: None,
            signal: None,
            finished_at: None,
            finished_at_ms: None,
            output: OutputRingBuffer::new(config.max_output_bytes),
            process_guard: None,
            tasks: Vec::new(),
        }),
    });

    // Reserve slot atomically before moving the guard in; if the limit raced or
    // the device was revoked concurrently, kill immediately without leaking.
    {
        let mut jobs = state.exec_jobs.jobs.lock();
        reap_expired_locked(&mut jobs, config.completed_ttl);
        if *revocation.borrow() {
            guard.kill_now();
            return machine_error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED");
        }
        if jobs.len() >= config.max_jobs {
            guard.kill_now();
            return error_response(
                StatusCode::TOO_MANY_REQUESTS,
                "JOB_LIMIT_REACHED",
                format!("Maximum concurrent exec jobs ({}) reached", config.max_jobs),
            );
        }
        entry.inner.lock().process_guard = Some(guard);
        jobs.insert(job_id.clone(), Arc::clone(&entry));
    }

    let (exited_tx, exited_rx) = tokio::sync::watch::channel(false);
    let mut stdout_task = stdout_pipe.map(|pipe| {
        spawn_job_pipe_reader(
            pipe,
            ExecJobOutputStream::Stdout,
            Arc::clone(&entry),
            &exited_rx,
            config.drain_timeout,
        )
    });
    let mut stderr_task = stderr_pipe.map(|pipe| {
        spawn_job_pipe_reader(
            pipe,
            ExecJobOutputStream::Stderr,
            Arc::clone(&entry),
            &exited_rx,
            config.drain_timeout,
        )
    });
    drop(exited_rx);

    let mut abort_handles = Vec::with_capacity(3);
    if let Some(t) = stdout_task.as_ref() {
        abort_handles.push(t.abort_handle());
    }
    if let Some(t) = stderr_task.as_ref() {
        abort_handles.push(t.abort_handle());
    }

    let monitor_entry = Arc::clone(&entry);
    let monitor_registry = Arc::clone(&state.exec_jobs);
    let monitor_job_id = job_id.clone();
    let monitor_task = ferryx_foundation::task::spawn(async move {
        let wait_revoked = async {
            let _ = revocation.wait_for(|revoked| *revoked).await;
        };
        let wait_outcome = tokio::select! {
            biased;
            _ = wait_revoked => {
                // Device was revoked while the job was active: kill tree and reclaim.
                monitor_registry.jobs.lock().remove(&monitor_job_id);
                monitor_entry.terminate_and_cancel();
                let _ = child.kill().await;
                let _ = child.wait().await;
                return;
            }
            status = child.wait() => status,
        };

        // Direct child exited; allow bounded drain of any remaining stdout/stderr bytes.
        exited_tx.send_replace(true);
        let mut drained = true;
        for task in [stdout_task.as_mut(), stderr_task.as_mut()]
            .into_iter()
            .flatten()
        {
            drained &= task.await.unwrap_or(true);
        }

        let mut inner = monitor_entry.inner.lock();
        if inner.status == ExecJobStatus::Cancelled {
            if let Some(mut guard) = inner.process_guard.take() {
                guard.kill_now();
            }
            return;
        }
        if let Some(mut guard) = inner.process_guard.take() {
            if drained && cfg!(unix) {
                guard.disarm();
            } else {
                // Descendant held stdout/stderr open past drain timeout, or Windows Job Object cleanup.
                guard.kill_now();
            }
        }
        match wait_outcome {
            Ok(status) => {
                let code = status.code();
                let sig = exit_signal(&status);
                inner.exit_code = code;
                inner.signal = sig;
                inner.status = if sig.is_some() {
                    ExecJobStatus::Signaled
                } else if code == Some(0) {
                    ExecJobStatus::Completed
                } else {
                    ExecJobStatus::Failed
                };
            }
            Err(_) => {
                inner.status = ExecJobStatus::Failed;
            }
        }
        inner.finished_at = Some(Instant::now());
        inner.finished_at_ms = Some(now_unix_ms());
        inner.tasks.clear();
    });
    abort_handles.push(monitor_task.abort_handle());
    {
        let mut inner = entry.inner.lock();
        if inner.status == ExecJobStatus::Cancelled {
            for handle in abort_handles {
                handle.abort();
            }
        } else {
            inner.tasks = abort_handles;
        }
    }

    job_json_response(StatusCode::CREATED, entry.summary())
}

/// `GET /api/v1/exec/jobs/{id}` — return job status, exit code, elapsed ms, and output cursor.
pub async fn get_job_handler(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    AxumPath(job_id): AxumPath<String>,
) -> Response {
    let device = match machine_control_device(&state, &headers) {
        Ok(device) => device,
        Err(resp) => return *resp,
    };
    let entry = match lookup_owned_job(&state, &device.id, &job_id) {
        Ok(entry) => entry,
        Err(resp) => return resp,
    };
    job_json_response(StatusCode::OK, entry.summary())
}

/// `GET /api/v1/exec/jobs/{id}/output?offset=<n>&limit=<m>` — read bounded incremental output.
pub async fn get_job_output_handler(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    AxumPath(job_id): AxumPath<String>,
    Query(query): Query<ExecJobOutputQuery>,
) -> Response {
    let device = match machine_control_device(&state, &headers) {
        Ok(device) => device,
        Err(resp) => return *resp,
    };
    let entry = match lookup_owned_job(&state, &device.id, &job_id) {
        Ok(entry) => entry,
        Err(resp) => return resp,
    };
    let req_offset = query.offset.unwrap_or(0);
    let limit = query
        .limit
        .unwrap_or(EXEC_JOB_DEFAULT_OUTPUT_LIMIT)
        .min(EXEC_JOB_MAX_OUTPUT_LIMIT);

    let response = {
        let inner = entry.inner.lock();
        let slice = inner.output.read(req_offset, limit);
        let eof = inner.status.is_terminal() && slice.next_offset >= slice.total_bytes;
        let data = String::from_utf8_lossy(&slice.combined).into_owned();
        let data_base64 = base64::engine::general_purpose::STANDARD.encode(&slice.combined);
        ExecJobOutputResponse {
            job_id: entry.id.clone(),
            status: inner.status,
            offset: slice.offset,
            next_offset: slice.next_offset,
            total_bytes: slice.total_bytes,
            base_offset: slice.base_offset,
            truncated: slice.truncated,
            dropped_bytes: slice.dropped_bytes,
            eof,
            data,
            data_base64,
            chunks: slice.chunks,
        }
    };
    job_json_response(StatusCode::OK, response)
}

/// `POST /api/v1/exec/jobs/{id}/signal` — deliver `INT`/`TERM`/`KILL`/`HUP`/`QUIT` to a running job.
pub async fn signal_job_handler(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    AxumPath(job_id): AxumPath<String>,
    body: Result<Json<ExecJobSignalRequest>, JsonRejection>,
) -> Response {
    let device = match machine_control_device(&state, &headers) {
        Ok(device) => device,
        Err(resp) => return *resp,
    };
    let req = match body {
        Ok(Json(req)) => req,
        Err(err) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "INVALID_REQUEST",
                format!("Malformed signal request: {err}"),
            );
        }
    };
    let Some(sig) = ExecSignal::parse(&req.signal) else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_SIGNAL",
            format!("Unsupported signal '{}'", req.signal),
        );
    };
    let entry = match lookup_owned_job(&state, &device.id, &job_id) {
        Ok(entry) => entry,
        Err(resp) => return resp,
    };

    let (delivered, status) = {
        let inner = entry.inner.lock();
        if inner.status.is_terminal() {
            return error_response(
                StatusCode::CONFLICT,
                "JOB_NOT_RUNNING",
                format!("Exec job '{job_id}' is already {}", inner.status.as_str()),
            );
        }
        let delivered = inner
            .process_guard
            .as_ref()
            .is_some_and(|guard| guard.signal(sig));
        (delivered, inner.status)
    };

    job_json_response(
        StatusCode::OK,
        ExecJobSignalResponse {
            job_id,
            signal: sig.canonical_name().to_owned(),
            delivered,
            status,
        },
    )
}

/// `DELETE /api/v1/exec/jobs/{id}` — terminate process tree if running and reclaim entry.
pub async fn delete_job_handler(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    AxumPath(job_id): AxumPath<String>,
) -> Response {
    let device = match machine_control_device(&state, &headers) {
        Ok(device) => device,
        Err(resp) => return *resp,
    };
    if !valid_exec_job_id(&job_id) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            "Invalid exec job id",
        );
    }

    let entry = {
        let ttl = state.exec_jobs.config().completed_ttl;
        let mut jobs = state.exec_jobs.jobs.lock();
        reap_expired_locked(&mut jobs, ttl);
        let Some(existing) = jobs.get(&job_id) else {
            return error_response(
                StatusCode::NOT_FOUND,
                "JOB_NOT_FOUND",
                format!("Exec job '{job_id}' was not found"),
            );
        };
        if existing.owner_device_id != device.id {
            return machine_error(StatusCode::FORBIDDEN, "JOB_ACCESS_FORBIDDEN");
        }
        let Some(entry) = jobs.remove(&job_id) else {
            return error_response(
                StatusCode::NOT_FOUND,
                "JOB_NOT_FOUND",
                format!("Exec job '{job_id}' was not found"),
            );
        };
        entry
    };

    let was_running = entry.terminate_and_cancel();
    job_json_response(
        StatusCode::OK,
        ExecJobDeleteResponse {
            job_id,
            deleted: true,
            was_running,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::auth::{DeviceAccessScope, DevicePermission};
    use crate::remote::server::create_remote_router;
    use std::collections::BTreeMap;
    use tokio::net::TcpListener;

    struct TestGateway {
        base: String,
        token: String,
        device_id: String,
        state: Arc<RemoteGatewayState>,
        server: tokio::task::JoinHandle<()>,
    }

    impl TestGateway {
        async fn start() -> Self {
            Self::start_with_config(ExecJobConfig::default()).await
        }

        async fn start_with_config(config: ExecJobConfig) -> Self {
            let state = Arc::new(RemoteGatewayState::new(
                Arc::new(crate::terminal::TerminalService::default()),
                crate::worktree::WorkspaceRegistry::new(),
            ));
            state.exec_jobs.set_config_for_test(config);
            let pin = state
                .auth_manager
                .issue_test_grant(DevicePermission::Control, DeviceAccessScope::Machine)
                .unwrap();
            let (token, device) = state
                .auth_manager
                .exchange_pairing_code(&pin, "exec-jobs-test")
                .unwrap();
            let app = create_remote_router(Arc::clone(&state));
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            Self {
                base: format!("http://{addr}"),
                token,
                device_id: device.id,
                state,
                server,
            }
        }

        fn client(&self) -> reqwest::Client {
            reqwest::Client::builder().no_proxy().build().unwrap()
        }

        async fn cleanup(self) {
            self.state.exec_jobs.shutdown_all();
            self.server.abort();
            let _ = self.server.await;
        }
    }

    #[test]
    fn exec_jobs_ring_buffer_incremental_and_truncation() {
        let mut ring = OutputRingBuffer::new(10);
        ring.push(ExecJobOutputStream::Stdout, b"hello");
        ring.push(ExecJobOutputStream::Stderr, b"world");
        let s1 = ring.read(0, 6);
        assert_eq!(s1.offset, 0);
        assert_eq!(s1.next_offset, 6);
        assert_eq!(s1.combined, b"hellow");
        assert!(!s1.truncated);
        assert_eq!(s1.chunks.len(), 2);
        assert_eq!(s1.chunks[0].stream, ExecJobOutputStream::Stdout);
        assert_eq!(s1.chunks[0].data, "hello");
        assert_eq!(s1.chunks[1].stream, ExecJobOutputStream::Stderr);
        assert_eq!(s1.chunks[1].data, "w");

        let s2 = ring.read(s1.next_offset, 100);
        assert_eq!(s2.offset, 6);
        assert_eq!(s2.next_offset, 10);
        assert_eq!(s2.combined, b"orld");
        assert!(!s2.truncated);

        // Overflow ring by 4 bytes -> base_offset advances from 0 to 4.
        ring.push(ExecJobOutputStream::Stdout, b"1234");
        let s3 = ring.read(0, 100);
        assert!(s3.truncated);
        assert_eq!(s3.dropped_bytes, 4);
        assert_eq!(s3.offset, 4);
        assert_eq!(s3.next_offset, 14);
        assert_eq!(s3.combined, b"oworld1234");

        // Offset past total_bytes clamps cleanly without underflow.
        let past = ring.read(999, 100);
        assert_eq!(past.offset, 14);
        assert_eq!(past.next_offset, 14);
        assert!(past.combined.is_empty());
        assert!(!past.truncated);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exec_jobs_survives_client_disconnect_and_silent_pause_and_tails_sentinel() {
        let gw = TestGateway::start().await;
        // Client 1 starts a job that stays silent for 2.1s, then prints sentinel, then disconnects.
        let create_resp = {
            let client1 = gw.client();
            client1
                .post(format!("{}/api/v1/exec/jobs", gw.base))
                .bearer_auth(&gw.token)
                .json(&ExecJobStartRequest {
                    command: "/bin/sh".into(),
                    args: vec![
                        "-c".into(),
                        "sleep 2.1; printf 'SENTINEL_STDOUT\\n'; printf 'SENTINEL_STDERR\\n' >&2"
                            .into(),
                    ],
                    cwd: None,
                    workspace_id: None,
                    env: BTreeMap::new(),
                })
                .send()
                .await
                .unwrap()
        };
        assert_eq!(create_resp.status(), StatusCode::CREATED);
        let created: ExecJobSummary = create_resp.json().await.unwrap();
        assert_eq!(created.status, ExecJobStatus::Running);

        // Fresh client 2 polls after client 1 is completely dropped.
        let client2 = gw.client();
        let deadline = Instant::now() + Duration::from_secs(10);
        let final_summary = loop {
            let status_resp = client2
                .get(format!("{}/api/v1/exec/jobs/{}", gw.base, created.job_id))
                .bearer_auth(&gw.token)
                .send()
                .await
                .unwrap();
            assert_eq!(status_resp.status(), StatusCode::OK);
            let summary: ExecJobSummary = status_resp.json().await.unwrap();
            if summary.status.is_terminal() {
                break summary;
            }
            assert!(Instant::now() < deadline, "job did not finish in time");
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        assert_eq!(final_summary.status, ExecJobStatus::Completed);
        assert_eq!(final_summary.exit_code, Some(0));
        assert!(final_summary.elapsed_ms >= 2000);
        assert!(final_summary.output_byte_cursor > 0);

        let out_resp = client2
            .get(format!(
                "{}/api/v1/exec/jobs/{}/output?offset=0",
                gw.base, created.job_id
            ))
            .bearer_auth(&gw.token)
            .send()
            .await
            .unwrap();
        assert_eq!(out_resp.status(), StatusCode::OK);
        let out: ExecJobOutputResponse = out_resp.json().await.unwrap();
        assert!(out.eof);
        assert!(!out.truncated);
        assert!(out.data.contains("SENTINEL_STDOUT\n"));
        assert!(out.data.contains("SENTINEL_STDERR\n"));
        assert_eq!(out.next_offset, final_summary.output_byte_cursor);
        gw.cleanup().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exec_jobs_incremental_offset_tailing_zero_loss_and_ring_cap() {
        let gw = TestGateway::start_with_config(ExecJobConfig {
            max_output_bytes: 128,
            ..ExecJobConfig::default()
        })
        .await;
        let client = gw.client();

        // Job 1: fits within 128 bytes -> incremental paging with limit=7 returns exact bytes.
        let payload = "0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
        let resp = client
            .post(format!("{}/api/v1/exec/jobs", gw.base))
            .bearer_auth(&gw.token)
            .json(&ExecJobStartRequest {
                command: "/bin/sh".into(),
                args: vec!["-c".into(), format!("printf '%s' '{payload}'")],
                cwd: None,
                workspace_id: None,
                env: BTreeMap::new(),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let job: ExecJobSummary = resp.json().await.unwrap();

        let mut offset = 0u64;
        let mut collected = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let out: ExecJobOutputResponse = client
                .get(format!(
                    "{}/api/v1/exec/jobs/{}/output?offset={offset}&limit=7",
                    gw.base, job.job_id
                ))
                .bearer_auth(&gw.token)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            let raw = base64::engine::general_purpose::STANDARD
                .decode(&out.data_base64)
                .unwrap();
            collected.extend_from_slice(&raw);
            offset = out.next_offset;
            if out.eof {
                break;
            }
            assert!(Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(String::from_utf8(collected).unwrap(), payload);

        // Job 2: exceeds 128 byte cap -> reports truncation and retains exact tail.
        let resp2 = client
            .post(format!("{}/api/v1/exec/jobs", gw.base))
            .bearer_auth(&gw.token)
            .json(&ExecJobStartRequest {
                command: "/bin/sh".into(),
                args: vec![
                    "-c".into(),
                    "i=0; while [ $i -lt 30 ]; do printf 'LINE_%02d_PADDING_1234\\n' $i; i=$((i+1)); done".into(),
                ],
                cwd: None,
                workspace_id: None,
                env: BTreeMap::new(),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(resp2.status(), StatusCode::CREATED);
        let job2: ExecJobSummary = resp2.json().await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let s: ExecJobSummary = client
                .get(format!("{}/api/v1/exec/jobs/{}", gw.base, job2.job_id))
                .bearer_auth(&gw.token)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            if s.status.is_terminal() {
                assert!(s.truncated);
                assert!(s.output_byte_cursor - s.base_offset <= 128);
                break;
            }
            assert!(Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let out2: ExecJobOutputResponse = client
            .get(format!(
                "{}/api/v1/exec/jobs/{}/output?offset=0",
                gw.base, job2.job_id
            ))
            .bearer_auth(&gw.token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(out2.truncated);
        assert!(out2.dropped_bytes > 0);
        assert!(out2.data.contains("LINE_29_PADDING_1234"));
        gw.cleanup().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exec_jobs_delete_kills_full_process_tree_including_grandchild() {
        use std::io::Read;
        use std::os::unix::ffi::OsStrExt;

        let gw = TestGateway::start().await;
        let tmp = tempfile::tempdir().unwrap();
        let fifo = tmp.path().join("grandchild.fifo");
        let fifo_c = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) }, 0);

        let reader = tokio::task::spawn_blocking({
            let fifo = fifo.clone();
            move || {
                let mut buf = Vec::new();
                std::fs::File::open(&fifo)
                    .and_then(|mut f| f.read_to_end(&mut buf))
                    .map(|_| buf)
            }
        });

        let client = gw.client();
        let script = r#"exec 3>"$1"; sleep 300 & GPID=$!; echo "CHILD=$$ GRAND=$GPID"; wait"#;
        let create_resp = client
            .post(format!("{}/api/v1/exec/jobs", gw.base))
            .bearer_auth(&gw.token)
            .json(&ExecJobStartRequest {
                command: "/bin/sh".into(),
                args: vec![
                    "-c".into(),
                    script.into(),
                    "sh".into(),
                    fifo.to_str().unwrap().into(),
                ],
                cwd: None,
                workspace_id: None,
                env: BTreeMap::new(),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(create_resp.status(), StatusCode::CREATED);
        let job: ExecJobSummary = create_resp.json().await.unwrap();

        // Wait until child prints both PIDs so we know the grandchild is alive and holding the FIFO.
        let deadline = Instant::now() + Duration::from_secs(10);
        let (child_pid, grand_pid) = loop {
            let out: ExecJobOutputResponse = client
                .get(format!(
                    "{}/api/v1/exec/jobs/{}/output?offset=0",
                    gw.base, job.job_id
                ))
                .bearer_auth(&gw.token)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            if out.data.contains("GRAND=") && out.data.contains('\n') {
                let mut c = 0i32;
                let mut g = 0i32;
                for tok in out.data.split_whitespace() {
                    if let Some(v) = tok.strip_prefix("CHILD=") {
                        c = v.parse().unwrap();
                    }
                    if let Some(v) = tok.strip_prefix("GRAND=") {
                        g = v.parse().unwrap();
                    }
                }
                break (c, g);
            }
            assert!(Instant::now() < deadline, "grandchild did not report PIDs");
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        assert!(child_pid > 0 && grand_pid > 0);

        // DELETE must kill both child and grandchild and reclaim the job entry.
        let del_resp = client
            .delete(format!("{}/api/v1/exec/jobs/{}", gw.base, job.job_id))
            .bearer_auth(&gw.token)
            .send()
            .await
            .unwrap();
        assert_eq!(del_resp.status(), StatusCode::OK);
        let del: ExecJobDeleteResponse = del_resp.json().await.unwrap();
        assert!(del.deleted);
        assert!(del.was_running);

        // FIFO reaches EOF only when BOTH child and grandchild are dead.
        tokio::time::timeout(Duration::from_secs(5), reader)
            .await
            .expect("FIFO must reach EOF proving grandchild was killed")
            .unwrap()
            .unwrap();

        // Subsequent GET returns 404 (reclaimed).
        let after = client
            .get(format!("{}/api/v1/exec/jobs/{}", gw.base, job.job_id))
            .bearer_auth(&gw.token)
            .send()
            .await
            .unwrap();
        assert_eq!(after.status(), StatusCode::NOT_FOUND);
        gw.cleanup().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exec_jobs_signal_term_and_rejects_already_exited() {
        let gw = TestGateway::start().await;
        let client = gw.client();
        let create_resp = client
            .post(format!("{}/api/v1/exec/jobs", gw.base))
            .bearer_auth(&gw.token)
            .json(&ExecJobStartRequest {
                command: "/bin/sh".into(),
                args: vec!["-c".into(), "sleep 60".into()],
                cwd: None,
                workspace_id: None,
                env: BTreeMap::new(),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(create_resp.status(), StatusCode::CREATED);
        let job: ExecJobSummary = create_resp.json().await.unwrap();

        let sig_resp = client
            .post(format!(
                "{}/api/v1/exec/jobs/{}/signal",
                gw.base, job.job_id
            ))
            .bearer_auth(&gw.token)
            .json(&ExecJobSignalRequest {
                signal: "TERM".into(),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(sig_resp.status(), StatusCode::OK);
        let sig: ExecJobSignalResponse = sig_resp.json().await.unwrap();
        assert!(sig.delivered);
        assert_eq!(sig.signal, "TERM");

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let s: ExecJobSummary = client
                .get(format!("{}/api/v1/exec/jobs/{}", gw.base, job.job_id))
                .bearer_auth(&gw.token)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            if s.status.is_terminal() {
                assert_eq!(s.status, ExecJobStatus::Signaled);
                assert_eq!(s.signal, Some(libc::SIGTERM));
                break;
            }
            assert!(Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        // Signaling an already-exited job returns 409 Conflict.
        let again = client
            .post(format!(
                "{}/api/v1/exec/jobs/{}/signal",
                gw.base, job.job_id
            ))
            .bearer_auth(&gw.token)
            .json(&ExecJobSignalRequest {
                signal: "KILL".into(),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(again.status(), StatusCode::CONFLICT);
        gw.cleanup().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exec_jobs_auth_scope_and_device_revocation_cancels_active_jobs() {
        use std::io::Read;
        use std::os::unix::ffi::OsStrExt;

        let gw = TestGateway::start().await;
        let client = gw.client();

        // 1. Missing token -> 401
        let unauth = client
            .post(format!("{}/api/v1/exec/jobs", gw.base))
            .json(&ExecJobStartRequest {
                command: "true".into(),
                args: vec![],
                cwd: None,
                workspace_id: None,
                env: BTreeMap::new(),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // 2. Mirror scope -> 403
        let mirror_pin = gw
            .state
            .auth_manager
            .issue_test_grant(DevicePermission::Control, DeviceAccessScope::Mirror)
            .unwrap();
        let (mirror_token, _) = gw
            .state
            .auth_manager
            .exchange_pairing_code(&mirror_pin, "mirror")
            .unwrap();
        let mirror_resp = client
            .post(format!("{}/api/v1/exec/jobs", gw.base))
            .bearer_auth(&mirror_token)
            .json(&ExecJobStartRequest {
                command: "true".into(),
                args: vec![],
                cwd: None,
                workspace_id: None,
                env: BTreeMap::new(),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(mirror_resp.status(), StatusCode::FORBIDDEN);

        // 3. View-only device (Mirror + View; Machine scope grants require Control) -> 403
        let view_pin = gw
            .state
            .auth_manager
            .issue_mirror_test_grant(DevicePermission::View);
        let (view_token, _) = gw
            .state
            .auth_manager
            .exchange_pairing_code(&view_pin, "viewer")
            .unwrap();
        let view_resp = client
            .post(format!("{}/api/v1/exec/jobs", gw.base))
            .bearer_auth(&view_token)
            .json(&ExecJobStartRequest {
                command: "true".into(),
                args: vec![],
                cwd: None,
                workspace_id: None,
                env: BTreeMap::new(),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(view_resp.status(), StatusCode::FORBIDDEN);

        // 4. Start a long-running job with a grandchild holding a FIFO, then revoke the device.
        let tmp = tempfile::tempdir().unwrap();
        let fifo = tmp.path().join("revoked.fifo");
        let fifo_c = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) }, 0);
        let reader = tokio::task::spawn_blocking({
            let fifo = fifo.clone();
            move || {
                let mut buf = Vec::new();
                std::fs::File::open(&fifo)
                    .and_then(|mut f| f.read_to_end(&mut buf))
                    .map(|_| buf)
            }
        });

        let job: ExecJobSummary = client
            .post(format!("{}/api/v1/exec/jobs", gw.base))
            .bearer_auth(&gw.token)
            .json(&ExecJobStartRequest {
                command: "/bin/sh".into(),
                args: vec![
                    "-c".into(),
                    r#"exec 3>"$1"; sleep 300 & echo READY; wait"#.into(),
                    "sh".into(),
                    fifo.to_str().unwrap().into(),
                ],
                cwd: None,
                workspace_id: None,
                env: BTreeMap::new(),
            })
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let out: ExecJobOutputResponse = client
                .get(format!(
                    "{}/api/v1/exec/jobs/{}/output?offset=0",
                    gw.base, job.job_id
                ))
                .bearer_auth(&gw.token)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            if out.data.contains("READY") {
                break;
            }
            assert!(Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(40)).await;
        }

        // Another Machine+Control device cannot access the first device's job -> 403.
        let other_pin = gw
            .state
            .auth_manager
            .issue_test_grant(DevicePermission::Control, DeviceAccessScope::Machine)
            .unwrap();
        let (other_token, _) = gw
            .state
            .auth_manager
            .exchange_pairing_code(&other_pin, "other-machine")
            .unwrap();
        let cross = client
            .get(format!("{}/api/v1/exec/jobs/{}", gw.base, job.job_id))
            .bearer_auth(&other_token)
            .send()
            .await
            .unwrap();
        assert_eq!(cross.status(), StatusCode::FORBIDDEN);

        // Revoke originating device: active job tree MUST die immediately and polling MUST return 401.
        assert!(gw.state.auth_manager.revoke_device(&gw.device_id).unwrap());

        tokio::time::timeout(Duration::from_secs(5), reader)
            .await
            .expect("revocation must kill active job process tree")
            .unwrap()
            .unwrap();

        assert_eq!(gw.state.exec_jobs.job_count(), 0);

        for resp in [
            client
                .get(format!("{}/api/v1/exec/jobs/{}", gw.base, job.job_id))
                .bearer_auth(&gw.token)
                .send()
                .await
                .unwrap(),
            client
                .get(format!(
                    "{}/api/v1/exec/jobs/{}/output?offset=0",
                    gw.base, job.job_id
                ))
                .bearer_auth(&gw.token)
                .send()
                .await
                .unwrap(),
            client
                .post(format!(
                    "{}/api/v1/exec/jobs/{}/signal",
                    gw.base, job.job_id
                ))
                .bearer_auth(&gw.token)
                .json(&ExecJobSignalRequest {
                    signal: "TERM".into(),
                })
                .send()
                .await
                .unwrap(),
        ] {
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        }

        gw.cleanup().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exec_jobs_bounded_count_and_ttl_gc() {
        let gw = TestGateway::start_with_config(ExecJobConfig {
            max_jobs: 2,
            completed_ttl: Duration::from_millis(120),
            ..ExecJobConfig::default()
        })
        .await;
        let client = gw.client();

        let mut ids = Vec::new();
        for _ in 0..2 {
            let r = client
                .post(format!("{}/api/v1/exec/jobs", gw.base))
                .bearer_auth(&gw.token)
                .json(&ExecJobStartRequest {
                    command: "/bin/sh".into(),
                    args: vec!["-c".into(), "echo done".into()],
                    cwd: None,
                    workspace_id: None,
                    env: BTreeMap::new(),
                })
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::CREATED);
            let s: ExecJobSummary = r.json().await.unwrap();
            ids.push(s.job_id);
        }

        // 3rd job before TTL expiry hits 429 JOB_LIMIT_REACHED.
        let third = client
            .post(format!("{}/api/v1/exec/jobs", gw.base))
            .bearer_auth(&gw.token)
            .json(&ExecJobStartRequest {
                command: "/bin/sh".into(),
                args: vec!["-c".into(), "echo third".into()],
                cwd: None,
                workspace_id: None,
                env: BTreeMap::new(),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(third.status(), StatusCode::TOO_MANY_REQUESTS);

        // Wait for both jobs to complete + expire past 120ms TTL.
        tokio::time::sleep(Duration::from_millis(350)).await;

        // Now creating a new job reaps expired jobs and succeeds.
        let after_gc = client
            .post(format!("{}/api/v1/exec/jobs", gw.base))
            .bearer_auth(&gw.token)
            .json(&ExecJobStartRequest {
                command: "/bin/sh".into(),
                args: vec!["-c".into(), "echo reclaimed".into()],
                cwd: None,
                workspace_id: None,
                env: BTreeMap::new(),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(after_gc.status(), StatusCode::CREATED);

        // Old expired job returns 404.
        let old = client
            .get(format!("{}/api/v1/exec/jobs/{}", gw.base, ids[0]))
            .bearer_auth(&gw.token)
            .send()
            .await
            .unwrap();
        assert_eq!(old.status(), StatusCode::NOT_FOUND);

        gw.cleanup().await;
    }

    #[tokio::test]
    async fn exec_jobs_malformed_input_and_cwd_validation() {
        let gw = TestGateway::start().await;
        let client = gw.client();

        // Empty command -> 400
        let empty_cmd = client
            .post(format!("{}/api/v1/exec/jobs", gw.base))
            .bearer_auth(&gw.token)
            .json(&ExecJobStartRequest {
                command: "   ".into(),
                args: vec![],
                cwd: None,
                workspace_id: None,
                env: BTreeMap::new(),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(empty_cmd.status(), StatusCode::BAD_REQUEST);

        // Relative cwd without workspace -> 400
        let rel_cwd = client
            .post(format!("{}/api/v1/exec/jobs", gw.base))
            .bearer_auth(&gw.token)
            .json(&ExecJobStartRequest {
                command: "true".into(),
                args: vec![],
                cwd: Some("relative/dir".into()),
                workspace_id: None,
                env: BTreeMap::new(),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(rel_cwd.status(), StatusCode::BAD_REQUEST);

        // Malformed JSON -> 400
        let bad_json = client
            .post(format!("{}/api/v1/exec/jobs", gw.base))
            .bearer_auth(&gw.token)
            .header("content-type", "application/json")
            .body("{not-json")
            .send()
            .await
            .unwrap();
        assert_eq!(bad_json.status(), StatusCode::BAD_REQUEST);

        // Invalid job id -> 400
        let bad_id = client
            .get(format!("{}/api/v1/exec/jobs/bad.id!*", gw.base))
            .bearer_auth(&gw.token)
            .send()
            .await
            .unwrap();
        assert_eq!(bad_id.status(), StatusCode::BAD_REQUEST);

        // Unknown signal -> 400
        let bad_sig = client
            .post(format!("{}/api/v1/exec/jobs/valid-id-1/signal", gw.base))
            .bearer_auth(&gw.token)
            .json(&ExecJobSignalRequest {
                signal: "BOGUS".into(),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(bad_sig.status(), StatusCode::BAD_REQUEST);

        gw.cleanup().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exec_jobs_success_responses_include_cache_control_no_store() {
        let gw = TestGateway::start().await;
        let client = gw.client();

        let create_resp = client
            .post(format!("{}/api/v1/exec/jobs", gw.base))
            .bearer_auth(&gw.token)
            .json(&ExecJobStartRequest {
                command: "/bin/sh".into(),
                args: vec![
                    "-c".into(),
                    "trap '' INT; printf 'ready\\n'; sleep 30".into(),
                ],
                cwd: None,
                workspace_id: None,
                env: BTreeMap::new(),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(create_resp.status(), StatusCode::CREATED);
        assert_eq!(
            create_resp
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        let created: ExecJobSummary = create_resp.json().await.unwrap();

        let get_resp = client
            .get(format!("{}/api/v1/exec/jobs/{}", gw.base, created.job_id))
            .bearer_auth(&gw.token)
            .send()
            .await
            .unwrap();
        assert_eq!(get_resp.status(), StatusCode::OK);
        assert_eq!(
            get_resp
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );

        let output_resp = client
            .get(format!(
                "{}/api/v1/exec/jobs/{}/output?offset=0",
                gw.base, created.job_id
            ))
            .bearer_auth(&gw.token)
            .send()
            .await
            .unwrap();
        assert_eq!(output_resp.status(), StatusCode::OK);
        assert_eq!(
            output_resp
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );

        let signal_resp = client
            .post(format!(
                "{}/api/v1/exec/jobs/{}/signal",
                gw.base, created.job_id
            ))
            .bearer_auth(&gw.token)
            .json(&ExecJobSignalRequest {
                signal: "INT".into(),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(signal_resp.status(), StatusCode::OK);
        assert_eq!(
            signal_resp
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );

        let delete_resp = client
            .delete(format!("{}/api/v1/exec/jobs/{}", gw.base, created.job_id))
            .bearer_auth(&gw.token)
            .send()
            .await
            .unwrap();
        assert_eq!(delete_resp.status(), StatusCode::OK);
        assert_eq!(
            delete_resp
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );

        gw.cleanup().await;
    }
}
