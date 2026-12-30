//! Machine-only project routes. Blocking transactions share the daemon admission gate.
pub mod layout;
pub mod ssh_worktrees;
pub mod view;
pub mod worktrees;
use super::{
    auth::{DeviceAccessScope, DevicePermission},
    machine_operation_journal::{Begin, Record},
    machine_protocol::*,
    server::Refusal,
    state::RemoteGatewayState,
};
use axum::{
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use sha2::{Digest, Sha256};
use std::{path::PathBuf, sync::Arc};
use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

#[derive(Clone)]
struct RequestContext {
    cancelled: Arc<AtomicBool>,
    cancellation: Arc<tokio::sync::Notify>,
    deadline: Instant,
    revoked: tokio::sync::watch::Receiver<bool>,
}
pub struct CancelWork(pub Arc<AtomicBool>, pub Arc<tokio::sync::Notify>);
impl Drop for CancelWork {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
        self.1.notify_one();
    }
}
impl RequestContext {
    fn check(&self) -> Result<(), String> {
        if *self.revoked.borrow() {
            return Err("UNAUTHORIZED".into());
        }
        if self.cancelled.load(Ordering::Acquire) || Instant::now() >= self.deadline {
            return Err("TIMEOUT".into());
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdmissionClass {
    ProjectRead,
    ProjectMutation,
    SessionRead,
}

pub struct Admission {
    pub deadline: Instant,
    pub revoked: tokio::sync::watch::Receiver<bool>,
    pub device: super::auth::DeviceInfo,
    _permit: tokio::sync::OwnedSemaphorePermit,
}
tokio::task_local! { pub static ADMISSION: Arc<Admission>; }
pub static AUTH_SLOTS: std::sync::LazyLock<Arc<tokio::sync::Semaphore>> =
    std::sync::LazyLock::new(|| Arc::new(tokio::sync::Semaphore::new(16)));

/// How long a read waits for a busy read slot before it is refused as
/// `CAPACITY_EXCEEDED` (which callers retry). Well below the 30 s a phone's tunnel request waits.
const READ_SLOT_WAIT: Duration = Duration::from_secs(10);

pub async fn admit(
    state: Arc<RemoteGatewayState>,
    headers: HeaderMap,
    mutation: bool,
    id: &str,
) -> Result<Arc<Admission>, Refusal> {
    let class = if mutation {
        AdmissionClass::ProjectMutation
    } else {
        AdmissionClass::ProjectRead
    };
    admit_class(state, headers, class, id).await
}

pub async fn admit_class(
    state: Arc<RemoteGatewayState>,
    headers: HeaderMap,
    class: AdmissionClass,
    id: &str,
) -> Result<Arc<Admission>, Refusal> {
    let deadline = Instant::now()
        + Duration::from_secs(if class == AdmissionClass::ProjectMutation {
            40
        } else {
            35
        });
    admit_until_class(state, headers, class, id, deadline).await
}

pub async fn admit_until(
    state: Arc<RemoteGatewayState>,
    headers: HeaderMap,
    mutation: bool,
    id: &str,
    deadline: Instant,
) -> Result<Arc<Admission>, Refusal> {
    let class = if mutation {
        AdmissionClass::ProjectMutation
    } else {
        AdmissionClass::ProjectRead
    };
    admit_until_class(state, headers, class, id, deadline).await
}

pub async fn admit_until_class(
    state: Arc<RemoteGatewayState>,
    headers: HeaderMap,
    class: AdmissionClass,
    id: &str,
    deadline: Instant,
) -> Result<Arc<Admission>, Refusal> {
    let auth_permit = match tokio::time::timeout_at(
        tokio::time::Instant::from_std(deadline),
        AUTH_SLOTS.clone().acquire_owned(),
    )
    .await
    {
        Ok(Ok(p)) => p,
        _ => return Err(failure("TIMEOUT", id).into()),
    };
    let auth_state = state.clone();
    let auth_headers = headers.clone();
    let authenticated = ferryx_foundation::blocking::run_blocking(move || {
        let _permit = auth_permit;
        #[cfg(any(test, feature = "test-support"))]
        if auth_state.machine_services.is_some() {
            probe(&auth_state, "authEntry");
        }
        Ok(
            authorize_device(&auth_state, &auth_headers).and_then(|device| {
                let revoked = auth_state
                    .auth_manager
                    .device_revocation(&device.id)
                    .map_err(|_| "UNAUTHORIZED".to_string())?;
                Ok((device, revoked))
            }),
        )
    });
    let (device, revoked) = match tokio::time::timeout_at(
        tokio::time::Instant::from_std(deadline),
        authenticated,
    )
    .await
    {
        Ok(Ok(Ok(pair))) => pair,
        Ok(Ok(Err(e))) => return Err(failure(&e, id).into()),
        Ok(Err(_)) => return Err(failure("MACHINE_SERVICE_UNAVAILABLE", id).into()),
        Err(_) => return Err(failure("TIMEOUT", id).into()),
    };
    let Some(services) = &state.machine_services else {
        return Err(failure("MACHINE_SERVICE_UNAVAILABLE", id).into());
    };
    // Mutations fail fast when saturated. Session reads use their own dedicated 32-slot pool so
    // heavy Git inventory scans on `project_reads(8)` can never starve pane attach / session reads.
    let permit = match class {
        AdmissionClass::ProjectMutation => services
            .workspaces
            .project_mutations
            .clone()
            .try_acquire_owned()
            .map_err(|_| failure("CAPACITY_EXCEEDED", id))?,
        AdmissionClass::ProjectRead => {
            let wait_until = deadline.min(Instant::now() + READ_SLOT_WAIT);
            match tokio::time::timeout_at(
                tokio::time::Instant::from_std(wait_until),
                services.workspaces.project_reads.clone().acquire_owned(),
            )
            .await
            {
                Ok(Ok(permit)) => permit,
                Ok(Err(_)) => return Err(failure("MACHINE_SERVICE_UNAVAILABLE", id).into()),
                Err(_) => return Err(failure("CAPACITY_EXCEEDED", id).into()),
            }
        }
        AdmissionClass::SessionRead => {
            let wait_until = deadline.min(Instant::now() + READ_SLOT_WAIT);
            match tokio::time::timeout_at(
                tokio::time::Instant::from_std(wait_until),
                services.workspaces.session_reads.clone().acquire_owned(),
            )
            .await
            {
                Ok(Ok(permit)) => permit,
                Ok(Err(_)) => return Err(failure("MACHINE_SERVICE_UNAVAILABLE", id).into()),
                Err(_) => return Err(failure("CAPACITY_EXCEEDED", id).into()),
            }
        }
    };
    Ok(Arc::new(Admission {
        deadline,
        revoked,
        device,
        _permit: permit,
    }))
}

async fn execute<F>(
    state: Arc<RemoteGatewayState>,
    headers: HeaderMap,
    mutation: bool,
    id: String,
    work: F,
) -> Response
where
    F: FnOnce(&RemoteGatewayState, &HeaderMap, &RequestContext) -> Response + Send + 'static,
{
    let admission = match ADMISSION.try_with(Arc::clone) {
        Ok(admission) => admission,
        Err(_) => match admit(state.clone(), headers.clone(), mutation, &id).await {
            Ok(a) => a,
            Err(e) => return e.into(),
        },
    };
    let deadline = admission.deadline;
    let cancel = CancelWork(
        Arc::new(AtomicBool::new(false)),
        Arc::new(tokio::sync::Notify::new()),
    );
    let cancelled = cancel.0.clone();
    let cancellation = cancel.1.clone();
    let request = id.clone();
    let (auth_tx, auth_rx) = tokio::sync::oneshot::channel();
    let task = ferryx_foundation::blocking::run_blocking(move || {
        Ok((|| {
            let revoked = admission.revoked.clone();
            let _admission = admission;
            if auth_tx.send(revoked.clone()).is_err() {
                return failure("TIMEOUT", &request);
            }
            let context = RequestContext {
                cancelled,
                cancellation,
                deadline,
                revoked,
            };
            if let Err(e) = context.check() {
                return failure(&e, &request);
            }
            let response = work(&state, &headers, &context);
            #[cfg(any(test, feature = "test-support"))]
            probe(&state, "beforeResponse");
            if let Err(e) = context
                .check()
                .and_then(|_| authorize(&state, &headers).map(|_| ()))
            {
                return failure(&e, &request);
            }
            response
        })())
    });
    // run_blocking is lazy: spawn its async wrapper so authentication readiness
    // and the worker are polled concurrently, retaining the shared IO boundary.
    let task = ferryx_foundation::task::spawn(task);
    let waiting = async {
        if let Ok(mut revoked) = auth_rx.await {
            tokio::select! {
                biased;
                _ = revoked.wait_for(|v| *v) => Ok(failure("UNAUTHORIZED", &id)),
                result = task => result.map_err(|_| ()).and_then(|r| r.map_err(|_| ())),
            }
        } else {
            task.await.map_err(|_| ()).and_then(|r| r.map_err(|_| ()))
        }
    };
    match tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), waiting).await {
        Ok(Ok(response)) => response,
        Ok(Err(_)) => failure("MACHINE_SERVICE_UNAVAILABLE", &id),
        Err(_) => failure("TIMEOUT", &id),
    }
}

#[cfg(any(test, feature = "test-support"))]
fn probe(state: &RemoteGatewayState, phase: &str) {
    let hook = state
        .machine_services
        .as_ref()
        .expect("services")
        .workspaces
        .transaction_probe
        .read()
        .clone();
    if let Some(hook) = hook {
        hook(phase);
    }
}

fn error(code: &str, request: &str) -> MachineError {
    MachineError {
        code: code.into(),
        message: code.into(),
        retryable: matches!(
            code,
            "MACHINE_SERVICE_UNAVAILABLE"
                | "CAPABILITY_UNAVAILABLE"
                | "HOST_UNAVAILABLE"
                | "TIMEOUT"
                | "CAPACITY_EXCEEDED"
                | "RATE_LIMITED"
        ),
        request_id: request.into(),
        details: Default::default(),
    }
}
fn status(code: &str) -> u16 {
    match code {
        "UNAUTHORIZED" => 401,
        "MACHINE_ACCESS_REQUIRED" => 403,
        "DIRECTORY_NOT_FOUND"
        | "PROJECT_NOT_FOUND"
        | "WORKTREE_NOT_FOUND"
        | "OPERATION_NOT_FOUND" => 404,
        "REQUEST_CONFLICT"
        | "PROJECT_BUSY"
        | "WORKTREE_BUSY"
        | "WORKTREE_SUPERVISOR_WORK"
        | "DIRTY_WORKTREE"
        | "WORKTREE_LOCKED"
        | "WORKTREE_PANES_UNKNOWN"
        | "WORKTREE_PANES_CHANGED"
        | "WORKTREE_PANE_CLOSE_FAILED"
        | "WORKTREE_PANES_CLOSING"
        | "UNMERGED_BRANCH"
        | "WORKTREE_EXISTS"
        | "WORKTREE_REMOVED_BRANCH_RETAINED"
        | "STALE_REVISION"
        | "OPERATION_OUTCOME_UNKNOWN"
        | "OPERATION_RESULT_EXPIRED" => 409,
        "UNSUPPORTED_PATH" | "NOT_A_GIT_REPOSITORY" | "BASE_REF_UNAVAILABLE" => 422,
        "CAPACITY_EXCEEDED" => 429,
        // A host that cannot serve the route at all answers the same 503 as one whose service is
        // momentarily absent: the caller's next move is identical, retry elsewhere or later.
        "MACHINE_SERVICE_UNAVAILABLE" | "CAPABILITY_UNAVAILABLE" => 503,
        "TIMEOUT" => 504,
        "PAYLOAD_TOO_LARGE" => 413,
        "PERMISSION_DENIED" => 403,
        _ => 400,
    }
}
pub fn response(s: u16, value: impl serde::Serialize) -> Response {
    (
        StatusCode::from_u16(s).expect("HTTP status"),
        [("cache-control", "no-store")],
        Json(value),
    )
        .into_response()
}
pub fn failure(code: &str, id: &str) -> Response {
    response(
        status(code),
        ErrorEnvelope {
            error: error(code, id),
        },
    )
}
pub fn authorize_device(
    state: &RemoteGatewayState,
    headers: &HeaderMap,
) -> Result<super::auth::DeviceInfo, String> {
    let token = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .ok_or("UNAUTHORIZED")?;
    let device = state
        .auth_manager
        .validate_token(token)
        .map_err(|_| "UNAUTHORIZED")?;
    if device.access_scope != DeviceAccessScope::Machine
        || device.permission != DevicePermission::Control
    {
        return Err("MACHINE_ACCESS_REQUIRED".into());
    }
    if state.machine_services.is_none() {
        return Err("MACHINE_SERVICE_UNAVAILABLE".into());
    }
    Ok(device)
}

pub fn authorize(state: &RemoteGatewayState, headers: &HeaderMap) -> Result<String, String> {
    authorize_device(state, headers).map(|device| device.id)
}
pub async fn authorize_async(
    state: &RemoteGatewayState,
    headers: &HeaderMap,
) -> Result<String, String> {
    let token = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .ok_or("UNAUTHORIZED")?;
    let device = state
        .auth_manager
        .validate_token_async(token)
        .await
        .map_err(|_| "UNAUTHORIZED")?;
    if device.access_scope != DeviceAccessScope::Machine
        || device.permission != DevicePermission::Control
    {
        return Err("MACHINE_ACCESS_REQUIRED".into());
    }
    if state.machine_services.is_none() {
        return Err("MACHINE_SERVICE_UNAVAILABLE".into());
    }
    Ok(device.id)
}
fn replay(r: Record) -> Response {
    match r.operation {
        Operation::Completed {
            request_id,
            outcome,
        } => match *outcome {
            OperationOutcome::Project { project } => response(r.status, project),
            OperationOutcome::Worktree { worktree } => response(r.status, worktree),
            OperationOutcome::NoContent => {
                (StatusCode::NO_CONTENT, [("cache-control", "no-store")]).into_response()
            }
            OperationOutcome::Error { error } => response(r.status, ErrorEnvelope { error }),
            outcome => response(
                r.status,
                Operation::Completed {
                    request_id,
                    outcome: Box::new(outcome),
                },
            ),
        },
        Operation::OutcomeUnknown { request_id } => {
            failure("OPERATION_OUTCOME_UNKNOWN", &request_id)
        }
        Operation::ResultExpired { request_id } => failure("OPERATION_RESULT_EXPIRED", &request_id),
        operation => response(r.status, operation),
    }
}
fn path(input: &str) -> Result<PathBuf, String> {
    // JSON paths are already decoded. Share browsing's native resolver, not its
    // query decoder; registration alone refuses filesystem roots.
    let home = if input == "~" || input.starts_with("~/") || input.is_empty() {
        PathBuf::from(
            std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
                .ok_or("UNSUPPORTED_PATH")?,
        )
    } else {
        PathBuf::new()
    };
    let p = super::filesystem::resolve_directory(input, &home).map_err(|e| match e {
        super::filesystem::FsError::Invalid => "INVALID_PATH",
        super::filesystem::FsError::Missing => "DIRECTORY_NOT_FOUND",
        super::filesystem::FsError::Denied => "PERMISSION_DENIED",
        super::filesystem::FsError::Unsupported => "UNSUPPORTED_PATH",
        super::filesystem::FsError::Timeout => "TIMEOUT",
        super::filesystem::FsError::Unavailable => "MACHINE_SERVICE_UNAVAILABLE",
    })?;
    if p.parent().is_none() {
        return Err("INVALID_PATH".into());
    }
    std::fs::canonicalize(p).map_err(|_| "INVALID_PATH".into())
}
fn git(
    root: &std::path::Path,
    args: &[&str],
    context: &RequestContext,
) -> Result<Option<String>, String> {
    let mut command = crate::util::no_window_tokio_command("git");
    command
        .arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0");
    run_child(command, context)
}

#[cfg(all(any(test, feature = "test-support"), unix))]
thread_local! { static CHILD_STARTED: std::cell::RefCell<Option<tokio::sync::oneshot::Sender<u32>>> = const { std::cell::RefCell::new(None) }; }

fn workspace_child_runtime() -> Result<&'static tokio::runtime::Runtime, String> {
    static RUNTIME: std::sync::OnceLock<Result<tokio::runtime::Runtime, ()>> =
        std::sync::OnceLock::new();
    RUNTIME
        .get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("workspace-child-rt")
                .enable_all()
                .build()
                .map_err(|_| ())
        })
        .as_ref()
        .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())
}

/// Synchronous domain callers may themselves be inside either Tokio runtime
/// flavor. Never nest block_on or depend on that runtime making progress: drive
/// the child supervisor on a single shared background Tokio runtime and block
/// on a `sync_channel` instead of spawning an OS thread + runtime per call.
/// Async transports must still put the enclosing transaction in run_blocking.
fn run_child(
    command: tokio::process::Command,
    context: &RequestContext,
) -> Result<Option<String>, String> {
    context.check()?;
    #[cfg(all(any(test, feature = "test-support"), unix))]
    let started = CHILD_STARTED.with(|slot| slot.borrow_mut().take());
    let runtime = workspace_child_runtime()?;
    let context = context.clone();
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    runtime.spawn(async move {
        let result = run_child_async(
            command,
            context,
            #[cfg(all(any(test, feature = "test-support"), unix))]
            started,
        )
        .await;
        let _ = tx.send(result);
    });
    rx.recv()
        .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?
}

async fn run_child_async(
    mut command: tokio::process::Command,
    context: RequestContext,
    #[cfg(all(any(test, feature = "test-support"), unix))] started: Option<
        tokio::sync::oneshot::Sender<u32>,
    >,
) -> Result<Option<String>, String> {
    context.check()?;
    use tokio::io::AsyncReadExt;
    command
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut child = command.spawn().map_err(|_| "MACHINE_SERVICE_UNAVAILABLE")?;
    #[cfg(all(any(test, feature = "test-support"), unix))]
    if let Some(started) = started {
        started
            .send(child.id().expect("active child"))
            .expect("child observer");
    }
    let _stdin = child.stdin.take();
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    async fn bounded<R: tokio::io::AsyncRead + Unpin>(reader: R) -> Result<Vec<u8>, String> {
        let mut bytes = Vec::new();
        reader
            .take(65537)
            .read_to_end(&mut bytes)
            .await
            .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE")?;
        if bytes.len() > 65536 {
            return Err("OUTPUT_LIMIT_EXCEEDED".into());
        }
        Ok(bytes)
    }
    let mut revoked = context.revoked.clone();
    let deadline = context
        .deadline
        .min(Instant::now() + Duration::from_secs(5));
    let result = tokio::select! {
        biased;
        _ = revoked.wait_for(|v| *v) => Err("UNAUTHORIZED".into()),
        _ = context.cancellation.notified() => Err("TIMEOUT".into()),
        result = tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), async {
            let (out, _, status) = tokio::try_join!(bounded(stdout), bounded(stderr), async {child.wait().await.map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())})?;
            Ok::<_, String>((out, status))
        }) => result.map_err(|_| "TIMEOUT".to_string()).and_then(|r| r),
    };
    let (stdout, status) = match result {
        Ok(output) => output,
        Err(error) => {
            if child
                .try_wait()
                .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE")?
                .is_none()
            {
                child
                    .start_kill()
                    .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE")?;
            }
            child
                .wait()
                .await
                .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE")?;
            return Err(error);
        }
    };
    context.check()?;
    if !status.success() {
        return Ok(None);
    }
    let text = String::from_utf8(stdout).map_err(|_| "INVALID_PATH")?;
    Ok(Some(text.trim().to_owned()).filter(|s| !s.is_empty()))
}
#[cfg(all(test, unix))]
mod child_tests {
    use super::*;

    fn child_fixture() -> (tokio::sync::watch::Sender<bool>, RequestContext) {
        let (grant, revoked) = tokio::sync::watch::channel(false);
        (
            grant,
            RequestContext {
                cancelled: Arc::new(AtomicBool::new(false)),
                cancellation: Arc::new(tokio::sync::Notify::new()),
                deadline: Instant::now() + Duration::from_secs(10),
                revoked,
            },
        )
    }

    fn assert_sync_child() {
        let (_grant, context) = child_fixture();
        let mut command = tokio::process::Command::new("/bin/echo");
        command.arg("runtime-independent");
        assert_eq!(
            run_child(command, &context).unwrap().as_deref(),
            Some("runtime-independent")
        );
    }

    #[test]
    fn child_without_runtime() {
        assert_sync_child();
    }

    #[tokio::test]
    async fn child_from_current_thread_runtime() {
        assert_sync_child();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn child_from_multi_thread_runtime_and_blocking_worker() {
        assert_sync_child();
        ferryx_foundation::blocking::run_blocking(|| {
            assert_sync_child();
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn async_child_cancellation_and_revocation_reap_active_process() {
        for revoke in [false, true] {
            let (grant, context) = child_fixture();
            let guard = CancelWork(context.cancelled.clone(), context.cancellation.clone());
            let (started, observed) = tokio::sync::oneshot::channel();
            let worker = tokio::task::spawn_blocking(move || {
                CHILD_STARTED.with(|slot| *slot.borrow_mut() = Some(started));
                let mut command = tokio::process::Command::new("/bin/cat");
                command.stdin(std::process::Stdio::piped());
                run_child(command, &context)
            });
            let pid = tokio::time::timeout(Duration::from_secs(5), observed)
                .await
                .unwrap()
                .unwrap();
            if revoke {
                grant.send(true).unwrap();
            } else {
                drop(guard);
            }
            let result = tokio::time::timeout(Duration::from_secs(5), worker)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                result.unwrap_err(),
                if revoke { "UNAUTHORIZED" } else { "TIMEOUT" }
            );
            let mut status = 0;
            assert_eq!(
                unsafe { libc::waitpid(pid as libc::pid_t, &mut status, libc::WNOHANG) },
                -1
            );
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::ECHILD)
            );
        }
    }

    #[tokio::test]
    async fn request_drop_interrupts_active_worktree_git() {
        let root = tokio::task::spawn_blocking(|| {
            let root = tempfile::tempdir().unwrap();
            let fifo =
                std::ffi::CString::new(root.path().join("blocked").to_str().unwrap()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
            root
        })
        .await
        .unwrap();
        let cwd = root.path().to_owned();
        let guard = CancelWork(
            Arc::new(AtomicBool::new(false)),
            Arc::new(tokio::sync::Notify::new()),
        );
        let (_grant, revoked) = tokio::sync::watch::channel(false);
        let budget = crate::worktree::git::GitBudget {
            deadline: Instant::now() + Duration::from_secs(30),
            revoked,
            cancelled: guard.0.clone(),
            cancellation: Some(guard.1.clone()),
        };
        let (started, observed) = tokio::sync::oneshot::channel();
        let mut worker = tokio::task::spawn_blocking(move || {
            crate::worktree::git::CHILD_STARTED.with(|slot| *slot.borrow_mut() = Some(started));
            crate::worktree::git::with_git_budget(budget, || {
                crate::worktree::git::run_git(cwd, &["hash-object", "blocked"])
            })
        });
        let observed = tokio::time::timeout(Duration::from_secs(5), observed).await;
        drop(guard);
        // Join even when the start observation failed; the runner's own deadline
        // bounds cleanup, and failure is asserted only after removing the root.
        let completed = tokio::time::timeout(Duration::from_secs(5), &mut worker).await;
        let prompt = completed.is_ok();
        let joined = match completed {
            Ok(result) => result,
            Err(_) => worker.await,
        };
        tokio::task::spawn_blocking(move || root.close().unwrap())
            .await
            .unwrap();
        assert!(
            prompt,
            "request drop must interrupt Git before its 30-second deadline"
        );
        let pid = observed.unwrap().unwrap();
        let result = joined.unwrap();
        assert!(
            matches!(result, Err(crate::worktree::WorktreeError::ParseError(ref code)) if code == "TIMEOUT")
        );
        let mut status = 0;
        assert_eq!(
            unsafe { libc::waitpid(pid as libc::pid_t, &mut status, libc::WNOHANG) },
            -1
        );
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
        assert_eq!(unsafe { libc::kill(pid as libc::pid_t, 0) }, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
        eprintln!("A08 request_drop pid={pid} active_child_reaped=true worker_joined=true private_root_removed=true");
    }
    #[test]
    fn r12_child_output_and_deadline() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _enter = runtime.enter();
        let (_tx, revoked) = tokio::sync::watch::channel(false);
        let mut context = RequestContext {
            cancelled: Arc::new(AtomicBool::new(false)),
            cancellation: Arc::new(tokio::sync::Notify::new()),
            deadline: Instant::now() + Duration::from_secs(10),
            revoked,
        };
        let mut flood = tokio::process::Command::new("/usr/bin/yes");
        flood.arg("bounded-fixture");
        assert_eq!(
            run_child(flood, &context).unwrap_err(),
            "OUTPUT_LIMIT_EXCEEDED"
        );
        context.deadline = Instant::now() + Duration::from_millis(50);
        let mut blocked = tokio::process::Command::new("/bin/cat");
        blocked.stdin(std::process::Stdio::piped());
        assert_eq!(run_child(blocked, &context).unwrap_err(), "TIMEOUT");
        eprintln!("R12 child output_limit=65536 timeout=TIMEOUT both_children_waited=true");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_child_50_concurrent_calls_reuse_shared_runtime_and_respect_cancellation() {
        // Verify the shared runtime singleton is reused across calls.
        let rt_a = workspace_child_runtime().unwrap() as *const tokio::runtime::Runtime;
        let rt_b = workspace_child_runtime().unwrap() as *const tokio::runtime::Runtime;
        assert_eq!(
            rt_a, rt_b,
            "workspace_child_runtime must return one singleton"
        );

        // Run 25 concurrent calls from plain OS threads and 25 from Tokio blocking workers.
        let mut os_handles = Vec::with_capacity(25);
        for i in 0..25usize {
            os_handles.push(std::thread::spawn(move || {
                let (_grant, ctx) = child_fixture();
                let mut cmd = tokio::process::Command::new("/bin/echo");
                cmd.arg(format!("os-{i}"));
                run_child(cmd, &ctx)
            }));
        }
        let mut tokio_handles = Vec::with_capacity(25);
        for i in 0..25usize {
            tokio_handles.push(tokio::task::spawn_blocking(move || {
                let (_grant, ctx) = child_fixture();
                let mut cmd = tokio::process::Command::new("/bin/echo");
                cmd.arg(format!("tokio-{i}"));
                run_child(cmd, &ctx)
            }));
        }
        for (i, handle) in os_handles.into_iter().enumerate() {
            assert_eq!(
                handle.join().unwrap().unwrap().as_deref(),
                Some(format!("os-{i}").as_str())
            );
        }
        for (i, handle) in tokio_handles.into_iter().enumerate() {
            assert_eq!(
                handle.await.unwrap().unwrap().as_deref(),
                Some(format!("tokio-{i}").as_str())
            );
        }

        // Verify cancellation still interrupts an active child on the shared runtime.
        let (_grant, mut ctx) = child_fixture();
        ctx.deadline = Instant::now() + Duration::from_millis(50);
        let mut blocked = tokio::process::Command::new("/bin/cat");
        blocked.stdin(std::process::Stdio::piped());
        assert_eq!(run_child(blocked, &ctx).unwrap_err(), "TIMEOUT");
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_10wh_run_child_100_calls() {
        let (_grant, ctx) = child_fixture();
        // Warm up the shared runtime singleton once.
        let mut warmup = tokio::process::Command::new("/bin/echo");
        warmup.arg("warmup");
        assert_eq!(run_child(warmup, &ctx).unwrap().as_deref(), Some("warmup"));

        let start = Instant::now();
        for _ in 0..100 {
            let mut cmd = tokio::process::Command::new("/bin/echo");
            cmd.arg("ok");
            assert_eq!(run_child(cmd, &ctx).unwrap().as_deref(), Some("ok"));
        }
        let elapsed = start.elapsed();
        eprintln!(
            "10WH_BENCH run_child_100_calls elapsed_ms={:.3} per_call_ms={:.3}",
            elapsed.as_secs_f64() * 1000.0,
            elapsed.as_secs_f64() * 10.0
        );
    }
}

fn resolve_git_path(root: &std::path::Path, raw: &str) -> PathBuf {
    let path = PathBuf::from(raw);
    let resolved = if path.is_absolute() {
        path
    } else {
        root.join(path)
    };
    std::fs::canonicalize(&resolved).unwrap_or(resolved)
}

pub fn resolve_rev_parse_paths(
    root: &std::path::Path,
    output: &str,
) -> Option<(PathBuf, PathBuf, String)> {
    let mut lines = output.lines();
    let top = lines.next()?;
    let git_dir = lines.next()?;
    let common_dir = lines.next()?;
    if lines.next().is_some() || top.is_empty() || git_dir.is_empty() || common_dir.is_empty() {
        return None;
    }
    let top = resolve_git_path(root, top);
    let git_dir = resolve_git_path(root, git_dir);
    let common_dir = resolve_git_path(root, common_dir)
        .to_string_lossy()
        .into_owned();
    Some((top, git_dir, common_dir))
}

fn is_git_oid(value: &str) -> bool {
    matches!(value.len(), 40 | 64)
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn read_small_text(path: &std::path::Path, max_bytes: u64) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > max_bytes {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

/// Resolves `(git_branch, git_head)` directly from `<git_dir>/HEAD` and `<common_dir>`
/// ref files for the standard files backend. Returns `None` for reftable repos, non-branch
/// symbolic refs, chained symrefs, or unreadable metadata so the caller falls back to git.
fn read_git_head_files(
    git_dir: &std::path::Path,
    common_dir: &std::path::Path,
) -> Option<(Option<String>, Option<String>)> {
    if common_dir.join("reftable").exists() {
        return None;
    }
    let head_raw = read_small_text(&git_dir.join("HEAD"), 4096)?;
    let head_line = head_raw.trim();
    if head_line.is_empty() {
        return None;
    }
    if let Some(target) = head_line.strip_prefix("ref:") {
        let ref_name = target.trim();
        let branch = ref_name.strip_prefix("refs/heads/")?;
        if branch.is_empty()
            || branch == ".invalid"
            || branch.chars().any(char::is_control)
            || ref_name.contains('\\')
            || ref_name
                .split('/')
                .any(|part| part.is_empty() || part == "." || part == "..")
        {
            return None;
        }
        let loose_path = common_dir.join(ref_name);
        if loose_path.exists() {
            let loose = read_small_text(&loose_path, 4096)?;
            let oid = loose.trim();
            return is_git_oid(oid).then(|| (Some(branch.to_owned()), Some(oid.to_owned())));
        }
        let packed_path = common_dir.join("packed-refs");
        if packed_path.exists() {
            let packed = read_small_text(&packed_path, 16 * 1024 * 1024)?;
            for line in packed.lines() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') || line.starts_with('^') {
                    continue;
                }
                if let Some((oid, name)) = line.split_once(' ') {
                    if name == ref_name && is_git_oid(oid) {
                        return Some((Some(branch.to_owned()), Some(oid.to_owned())));
                    }
                }
            }
        }
        // Unborn branch: symbolic ref points to a branch with no commits yet.
        return Some((Some(branch.to_owned()), None));
    }
    if is_git_oid(head_line) {
        return Some((None, Some(head_line.to_owned())));
    }
    None
}

/// Fast-path parser for `remote.origin.url` from `<common_dir>/config`.
/// Returns `Some(url_opt)` when unambiguous, or `None` to fall back to `git config`.
pub fn parse_remote_origin_url(config: &str) -> Option<Option<String>> {
    let mut in_remote_origin = false;
    let mut found: Option<String> = None;
    for raw_line in config.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') {
            let end = line.find(']')?;
            let trailing = line[end + 1..].trim();
            if !trailing.is_empty() && !trailing.starts_with('#') && !trailing.starts_with(';') {
                return None;
            }
            let header = line[1..end].trim();
            let lower = header.to_ascii_lowercase();
            if lower == "include"
                || lower.starts_with("include ")
                || lower.starts_with("include\t")
                || lower.starts_with("includeif")
                || lower == "remote.origin"
            {
                return None;
            }
            in_remote_origin =
                if let Some((sec, rest)) = header.split_once(|c: char| c.is_ascii_whitespace()) {
                    sec.eq_ignore_ascii_case("remote") && rest.trim() == "\"origin\""
                } else {
                    false
                };
            continue;
        }
        if line.ends_with('\\') {
            return None;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key.eq_ignore_ascii_case("worktreeconfig") {
            return None;
        }
        if !in_remote_origin || !key.eq_ignore_ascii_case("url") {
            continue;
        }
        let value = value.trim();
        if value.is_empty()
            || value.contains('"')
            || value.contains('\\')
            || value.contains('#')
            || value.contains(';')
        {
            return None;
        }
        if found.is_some() {
            return None;
        }
        found = Some(value.to_owned());
    }
    Some(found)
}

fn strip_single_trailing_newline(raw: &str) -> Option<&str> {
    let s = raw.strip_suffix('\n').unwrap_or(raw);
    let s = s.strip_suffix('\r').unwrap_or(s);
    (!s.contains('\n') && !s.contains('\r')).then_some(s)
}

fn resolve_git_path_canonical(base: &std::path::Path, raw: &str) -> Option<PathBuf> {
    let path = PathBuf::from(raw);
    let resolved = if path.is_absolute() {
        path
    } else {
        crate::worktree::git::normalize_path_for_git(base).join(path)
    };
    std::fs::canonicalize(&resolved).ok()
}

#[cfg(unix)]
fn has_matching_owner_uid(path: &std::path::Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(path)
        .map(|meta| meta.uid() == unsafe { libc::geteuid() })
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn has_matching_owner_uid(_path: &std::path::Path) -> bool {
    true
}

fn is_valid_git_head_file(head_path: &std::path::Path) -> bool {
    match std::fs::symlink_metadata(head_path) {
        Ok(meta) if meta.is_file() => {}
        _ => return false,
    }
    let Some(raw) = read_small_text(head_path, 4096) else {
        return false;
    };
    let Some(line) = strip_single_trailing_newline(&raw) else {
        return false;
    };
    if is_git_oid(line) {
        return true;
    }
    let Some(target) = line.strip_prefix("ref:") else {
        return false;
    };
    let ref_name = target.trim_start_matches([' ', '\t']);
    !ref_name.is_empty()
        && ref_name.starts_with("refs/")
        && !ref_name
            .chars()
            .any(|c| c.is_control() || c.is_whitespace())
        && !ref_name.contains('\\')
        && !ref_name
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
}

fn is_valid_git_dir_layout(git_dir: &std::path::Path, common_dir: &std::path::Path) -> bool {
    is_valid_git_head_file(&git_dir.join("HEAD"))
        && common_dir.join("objects").is_dir()
        && common_dir.join("refs").is_dir()
        && !common_dir.join("reftable").exists()
}

fn config_requires_git_fallback(dir: &std::path::Path) -> bool {
    if dir.join("config.worktree").exists() {
        return true;
    }
    let config_path = dir.join("config");
    let config = match std::fs::symlink_metadata(&config_path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return false,
        Ok(meta) if meta.is_file() => match read_small_text(&config_path, 256 * 1024) {
            Some(text) => text,
            None => return true,
        },
        _ => return true,
    };
    if config.starts_with('\u{feff}') {
        return true;
    }
    let mut in_core = false;
    for raw_line in config.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') {
            let Some(end) = line.find(']') else {
                return true;
            };
            let trailing = line[end + 1..].trim();
            if !trailing.is_empty() && !trailing.starts_with('#') && !trailing.starts_with(';') {
                return true;
            }
            let raw_header = &line[1..end];
            if raw_header.is_empty() || raw_header != raw_header.trim() {
                return true;
            }
            let header = raw_header.to_ascii_lowercase();
            if header == "include"
                || header.starts_with("include ")
                || header.starts_with("include\t")
                || header.starts_with("include.")
                || header.starts_with("includeif")
                || header == "extensions"
            {
                return true;
            }
            in_core = header == "core";
            continue;
        }
        if line.ends_with('\\') {
            return true;
        }
        // Implicit booleans (e.g. `bare`, `worktreeConfig`) and syntax errors must fall back to git.
        let Some((key, value)) = line.split_once('=') else {
            return true;
        };
        let key = key.trim();
        if key.eq_ignore_ascii_case("worktreeconfig") {
            return true;
        }
        if in_core {
            if key.eq_ignore_ascii_case("worktree") {
                return true;
            }
            if key.eq_ignore_ascii_case("bare") && !value.trim().eq_ignore_ascii_case("false") {
                return true;
            }
            if key.eq_ignore_ascii_case("repositoryformatversion") && value.trim() != "0" {
                return true;
            }
        }
    }
    false
}

fn resolve_common_dir_fast(git_dir: &std::path::Path) -> Option<PathBuf> {
    let commondir_file = git_dir.join("commondir");
    match std::fs::symlink_metadata(&commondir_file) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(git_dir.to_path_buf()),
        Ok(meta) if meta.is_file() => {
            let raw = read_small_text(&commondir_file, 4096)?;
            let target = strip_single_trailing_newline(&raw)?;
            if target.is_empty() || target.trim() != target {
                return None;
            }
            let resolved = resolve_git_path_canonical(git_dir, target)?;
            resolved.is_dir().then_some(resolved)
        }
        _ => None,
    }
}

/// Fast-path Git discovery without spawning `git rev-parse`.
/// Returns:
/// - `Some(Some((top, git_dir, common_dir)))` when `root` is unambiguously a valid Git repo or
///   linked worktree root;
/// - `Some(None)` when neither `root` nor any ancestor contains `.git` (plain directory);
/// - `None` when Git env overrides, mismatched owner UID, nested `.git` ancestors, custom config,
///   or corrupt/unusual `.git` metadata require falling back to `git rev-parse`.
fn resolve_git_dirs_fast(root: &std::path::Path) -> Option<Option<(PathBuf, PathBuf, String)>> {
    for var in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_CEILING_DIRECTORIES",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_CONFIG_PARAMETERS",
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_GLOBAL",
        "GIT_CONFIG_SYSTEM",
    ] {
        if std::env::var_os(var).is_some() {
            return None;
        }
    }
    resolve_git_dirs_fast_inner(root)
}

fn resolve_git_dirs_fast_inner(
    root: &std::path::Path,
) -> Option<Option<(PathBuf, PathBuf, String)>> {
    let dot_git = root.join(".git");
    match std::fs::symlink_metadata(&dot_git) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let mut cursor = root.parent();
            while let Some(ancestor) = cursor {
                match std::fs::symlink_metadata(ancestor.join(".git")) {
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        cursor = ancestor.parent();
                    }
                    _ => return None,
                }
            }
            Some(None)
        }
        Ok(meta) if meta.is_dir() => {
            if !has_matching_owner_uid(root) || !has_matching_owner_uid(&dot_git) {
                return None;
            }
            let git_dir = std::fs::canonicalize(&dot_git).ok()?;
            let common_dir = resolve_common_dir_fast(&git_dir)?;
            if !has_matching_owner_uid(&common_dir)
                || !is_valid_git_dir_layout(&git_dir, &common_dir)
                || config_requires_git_fallback(&common_dir)
                || (git_dir != common_dir && config_requires_git_fallback(&git_dir))
            {
                return None;
            }
            Some(Some((
                root.to_path_buf(),
                git_dir,
                common_dir.to_string_lossy().into_owned(),
            )))
        }
        Ok(meta) if meta.is_file() => {
            if !has_matching_owner_uid(root) || !has_matching_owner_uid(&dot_git) {
                return None;
            }
            let raw = read_small_text(&dot_git, 4096)?;
            let line = strip_single_trailing_newline(&raw)?;
            let target = line.strip_prefix("gitdir: ")?;
            if target.is_empty() || target.trim() != target {
                return None;
            }
            let git_dir = resolve_git_path_canonical(root, target)?;
            if !git_dir.is_dir() || !has_matching_owner_uid(&git_dir) {
                return None;
            }
            let common_dir = resolve_common_dir_fast(&git_dir)?;
            if !has_matching_owner_uid(&common_dir)
                || !is_valid_git_dir_layout(&git_dir, &common_dir)
                || config_requires_git_fallback(&common_dir)
                || (git_dir != common_dir && config_requires_git_fallback(&git_dir))
            {
                return None;
            }
            Some(Some((
                root.to_path_buf(),
                git_dir,
                common_dir.to_string_lossy().into_owned(),
            )))
        }
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorktreeAdminEntry {
    name: String,
    gitdir: Option<String>,
    head_raw: Option<String>,
    head_resolved: Option<(Option<String>, Option<String>)>,
    locked: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorktreeAdminFingerprint {
    repos: Vec<(String, Vec<WorktreeAdminEntry>)>,
}

/// Subprocess-free fingerprint of linked worktree admin metadata (`<common_dir>/worktrees`)
/// across every ready Git project. Returns `None` when a repo's worktrees directory cannot be
/// read so callers conservatively emit an inventory invalidation rather than suppressing it.
pub(crate) fn worktree_admin_fingerprint(projects: &Projects) -> Option<WorktreeAdminFingerprint> {
    let mut common_dirs: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
    for project in &projects.projects {
        if project.availability == Availability::Ready {
            if let Some(common_dir) = project.git_common_dir.as_deref() {
                common_dirs.insert(common_dir);
            }
        }
    }
    let mut repos = Vec::with_capacity(common_dirs.len());
    for common_dir in common_dirs {
        let common_path = std::path::Path::new(common_dir);
        if common_path.join("reftable").exists() {
            return None;
        }
        let worktrees_dir = common_path.join("worktrees");
        let mut entries = Vec::new();
        match std::fs::read_dir(&worktrees_dir) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
            Ok(read_dir) => {
                for item in read_dir {
                    let item = item.ok()?;
                    let entry_path = item.path();
                    let Ok(meta) = std::fs::symlink_metadata(&entry_path) else {
                        return None;
                    };
                    if !meta.is_dir() {
                        continue;
                    }
                    let name = item.file_name().to_string_lossy().into_owned();
                    let gitdir = read_small_text(&entry_path.join("gitdir"), 4096);
                    let head_raw = read_small_text(&entry_path.join("HEAD"), 4096);
                    let head_resolved = read_git_head_files(&entry_path, common_path);
                    let locked_path = entry_path.join("locked");
                    let locked = match std::fs::symlink_metadata(&locked_path) {
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
                        Ok(_) => Some(read_small_text(&locked_path, 4096).unwrap_or_default()),
                        Err(_) => return None,
                    };
                    entries.push(WorktreeAdminEntry {
                        name,
                        gitdir,
                        head_raw,
                        head_resolved,
                        locked,
                    });
                }
            }
        }
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        repos.push((common_dir.to_owned(), entries));
    }
    Some(WorktreeAdminFingerprint { repos })
}

fn read_remote_origin_url(common_dir: &std::path::Path) -> Option<Option<String>> {
    if std::env::var_os("GIT_CONFIG_PARAMETERS").is_some()
        || std::env::var_os("GIT_CONFIG_COUNT").is_some()
    {
        return None;
    }
    let config = read_small_text(&common_dir.join("config"), 256 * 1024)?;
    parse_remote_origin_url(&config)
}

fn sanitize_git_remote(s: String) -> Option<String> {
    if let Ok(mut url) = url::Url::parse(&s) {
        let _ = url.set_username("");
        let _ = url.set_password(None);
        url.set_query(None);
        url.set_fragment(None);
        Some(url.to_string())
    } else if s.contains('@') {
        s.split_once('@').map(|(_, host)| host.to_owned())
    } else {
        Some(s)
    }
}

/// Computes a cheap stat fingerprint of `root`, its Git metadata files, and (when `root/.git`
/// is absent) the nearest ancestor `.git` so unchanged repositories, non-git directories, nested
/// invalid subdirectories, and missing roots skip spawning `git rev-parse`.
fn probe_fingerprint(
    root: &std::path::Path,
) -> crate::daemon::workspace_service::ProjectProbeFingerprint {
    use crate::daemon::workspace_service::{FsStamp, ProjectProbeFingerprint};
    let root_stamp = FsStamp::of(root);
    let Some(ref r) = root_stamp else {
        return ProjectProbeFingerprint {
            root: None,
            dot_git: None,
            ancestor_dot_git_path: None,
            ancestor_dot_git: None,
            head: None,
            resolved_ref_path: None,
            resolved_ref: None,
            packed_refs: None,
            config: None,
        };
    };
    if !r.is_dir {
        return ProjectProbeFingerprint {
            root: root_stamp,
            dot_git: None,
            ancestor_dot_git_path: None,
            ancestor_dot_git: None,
            head: None,
            resolved_ref_path: None,
            resolved_ref: None,
            packed_refs: None,
            config: None,
        };
    }
    let dot_git_path = root.join(".git");
    let dot_git = FsStamp::of(&dot_git_path);
    let (ancestor_dot_git_path, ancestor_dot_git) = if dot_git.is_none() {
        let mut found = (None, None);
        let mut cursor = root.parent();
        while let Some(ancestor) = cursor {
            let candidate = ancestor.join(".git");
            match std::fs::symlink_metadata(&candidate) {
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    cursor = ancestor.parent();
                }
                _ => {
                    found = (Some(candidate.clone()), FsStamp::of(&candidate));
                    break;
                }
            }
        }
        found
    } else {
        (None, None)
    };
    let (git_dir, common_dir) = match &dot_git {
        Some(dg) if dg.is_dir => (Some(dot_git_path.clone()), Some(dot_git_path.clone())),
        Some(_) => {
            let resolved = read_small_text(&dot_git_path, 4096)
                .and_then(|raw| {
                    raw.lines()
                        .next()
                        .and_then(|l| l.trim().strip_prefix("gitdir:"))
                        .map(|s| s.trim().to_owned())
                })
                .filter(|s| !s.is_empty())
                .map(|target| {
                    let p = PathBuf::from(target);
                    if p.is_absolute() {
                        p
                    } else {
                        root.join(p)
                    }
                });
            let common = resolved.as_ref().map(|gd| {
                read_small_text(&gd.join("commondir"), 4096)
                    .and_then(|raw| raw.lines().next().map(|l| l.trim().to_owned()))
                    .filter(|s| !s.is_empty())
                    .map(|rel| {
                        let p = PathBuf::from(rel);
                        if p.is_absolute() {
                            p
                        } else {
                            gd.join(p)
                        }
                    })
                    .unwrap_or_else(|| gd.clone())
            });
            (resolved, common)
        }
        None => (None, None),
    };
    let head_path = git_dir.as_ref().map(|gd| gd.join("HEAD"));
    let head = head_path.as_deref().and_then(FsStamp::of);
    let resolved_ref_path = head_path
        .as_deref()
        .and_then(|hp| read_small_text(hp, 4096))
        .and_then(|raw| {
            raw.lines()
                .next()
                .and_then(|l| l.trim().strip_prefix("ref:"))
                .map(|s| s.trim().to_owned())
        })
        .filter(|ref_name| !ref_name.is_empty())
        .and_then(|ref_name| common_dir.as_ref().map(|cd| cd.join(ref_name)));
    let resolved_ref = resolved_ref_path.as_deref().and_then(FsStamp::of);
    let packed_refs = common_dir
        .as_ref()
        .and_then(|cd| FsStamp::of(&cd.join("packed-refs")));
    let config = common_dir
        .as_ref()
        .and_then(|cd| FsStamp::of(&cd.join("config")));
    ProjectProbeFingerprint {
        root: root_stamp,
        dot_git,
        ancestor_dot_git_path,
        ancestor_dot_git,
        head,
        resolved_ref_path,
        resolved_ref,
        packed_refs,
        config,
    }
}

fn project(
    id: &str,
    root: &std::path::Path,
    revision: crate::scoped_contracts::Epoch,
    context: &RequestContext,
) -> Result<Project, String> {
    context.check()?;
    let availability = match std::fs::metadata(root) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Availability::Missing,
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            Availability::PermissionDenied
        }
        Err(_) => Availability::Invalid,
        Ok(m) if !m.is_dir() => Availability::Invalid,
        _ => match std::fs::read_dir(root) {
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                Availability::PermissionDenied
            }
            Err(_) => Availability::Invalid,
            Ok(_) => {
                if std::fs::canonicalize(root).ok().as_deref() == Some(root) {
                    Availability::Ready
                } else {
                    Availability::Invalid
                }
            }
        },
    };
    let mut p = Project {
        workspace_id: id.into(),
        repo_root: root.to_string_lossy().into(),
        git_root: None,
        git_common_dir: None,
        git_remote: None,
        git_branch: None,
        git_head: None,
        availability,
        revision,
    };
    if p.availability == Availability::Ready {
        let probe = (|| {
            let (top, git_dir, common_dir) = match resolve_git_dirs_fast(root) {
                Some(Some(values)) => values,
                Some(None) => return Ok(()),
                None => {
                    let Some(rev_out) = git(
                        root,
                        &[
                            "rev-parse",
                            "--show-toplevel",
                            "--git-dir",
                            "--git-common-dir",
                        ],
                        context,
                    )?
                    else {
                        if root.join(".git").exists() {
                            p.availability = Availability::Invalid;
                        }
                        return Ok(());
                    };
                    match resolve_rev_parse_paths(root, &rev_out) {
                        Some(values) => values,
                        None => {
                            let Some(top) = git(root, &["rev-parse", "--show-toplevel"], context)?
                            else {
                                if root.join(".git").exists() {
                                    p.availability = Availability::Invalid;
                                }
                                return Ok(());
                            };
                            let common = git(root, &["rev-parse", "--git-common-dir"], context)?
                                .filter(|raw| !raw.is_empty())
                                .map(|raw| {
                                    resolve_git_path(root, &raw).to_string_lossy().into_owned()
                                })
                                .unwrap_or_default();
                            (resolve_git_path(root, &top), PathBuf::new(), common)
                        }
                    }
                }
            };
            if std::fs::canonicalize(&top).ok().as_deref() != Some(root) {
                p.availability = Availability::Invalid;
                return Ok(());
            }
            p.git_root = Some(p.repo_root.clone());
            p.git_common_dir = (!common_dir.is_empty()).then_some(common_dir);
            let common_path = p.git_common_dir.as_deref().map(std::path::Path::new);
            let head_resolved = (!git_dir.as_os_str().is_empty())
                .then_some(git_dir.as_path())
                .zip(common_path)
                .and_then(|(gd, cd)| read_git_head_files(gd, cd));
            if let Some((branch, head)) = head_resolved {
                p.git_branch = branch;
                p.git_head = head;
            } else {
                p.git_branch = git(
                    root,
                    &["symbolic-ref", "--quiet", "--short", "HEAD"],
                    context,
                )?;
                p.git_head = git(root, &["rev-parse", "--verify", "HEAD"], context)?;
            }
            let raw_remote = match common_path.and_then(read_remote_origin_url) {
                Some(remote) => remote,
                None => git(root, &["config", "--get", "remote.origin.url"], context)?,
            };
            p.git_remote = raw_remote.and_then(sanitize_git_remote);
            Ok::<_, String>(())
        })();
        probe?;
    }
    context.check()?;
    Ok(p)
}

fn project_cached(
    service: &crate::daemon::workspace_service::DaemonWorkspaceService,
    id: &str,
    root: &std::path::Path,
    revision: crate::scoped_contracts::Epoch,
    context: &RequestContext,
) -> Result<Project, String> {
    context.check()?;
    let fp = probe_fingerprint(root);
    if let Some(mut cached) = service.project_inventory_cache.get(root, &fp) {
        cached.workspace_id = id.into();
        cached.revision = revision;
        return Ok(cached);
    }
    let probed = project(id, root, revision, context)?;
    // Cache all deterministic outcomes (Ready with or without git_root, Invalid, and Missing)
    // keyed by the root + git + ancestor-.git stat fingerprint. PermissionDenied is omitted
    // because OS permission grants (e.g. macOS TCC) can change without updating directory mtime.
    if matches!(
        probed.availability,
        Availability::Ready | Availability::Invalid | Availability::Missing
    ) {
        service
            .project_inventory_cache
            .insert(root.to_path_buf(), fp, probed.clone());
    }
    Ok(probed)
}
/// Reuse the same rich projection and child budget before the durable commit.
/// The subprocess adapter supports synchronous callers with or without Tokio.
pub fn registration_project(id: &str, root: &std::path::Path) -> Result<Project, String> {
    let (_grant, revoked) = tokio::sync::watch::channel(false);
    let context = RequestContext {
        cancelled: Arc::new(AtomicBool::new(false)),
        cancellation: Arc::new(tokio::sync::Notify::new()),
        deadline: Instant::now() + Duration::from_secs(10),
        revoked,
    };
    project(id, root, crate::scoped_contracts::Epoch(0), &context)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProjectListScope {
    All,
    DesktopLocal,
    Auto,
}

pub async fn event_projects(
    service: Arc<crate::daemon::workspace_service::DaemonWorkspaceService>,
) -> Result<Projects, String> {
    let revision = service.catalog()?.revision.0;
    match service
        .project_inventory_cache
        .enter_singleflight(revision, 0)
    {
        crate::daemon::workspace_service::SingleflightSlot::Wait(mut rx) => {
            let waited =
                tokio::time::timeout(Duration::from_secs(10), rx.wait_for(|done| done.is_some()))
                    .await
                    .map_err(|_| "TIMEOUT".to_owned())?
                    .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_owned())?;
            waited
                .clone()
                .unwrap_or_else(|| Err("MACHINE_SERVICE_UNAVAILABLE".to_owned()))
        }
        crate::daemon::workspace_service::SingleflightSlot::Lead(leader) => {
            let permit = match service.project_reads.clone().try_acquire_owned() {
                Ok(permit) => permit,
                Err(_) => {
                    leader.finish(Err("CAPACITY_EXCEEDED".to_owned()));
                    return Err("CAPACITY_EXCEEDED".to_owned());
                }
            };
            let cancel = CancelWork(
                Arc::new(AtomicBool::new(false)),
                Arc::new(tokio::sync::Notify::new()),
            );
            let (grant, revoked) = tokio::sync::watch::channel(false);
            let context = RequestContext {
                cancelled: cancel.0.clone(),
                cancellation: cancel.1.clone(),
                deadline: Instant::now() + Duration::from_secs(10),
                revoked,
            };
            let result = ferryx_foundation::blocking::run_blocking(move || {
                let (_permit, _grant) = (permit, grant);
                Ok(project_inventory(&service, &context, ProjectListScope::All))
            })
            .await
            .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_owned())
            .and_then(|inner| inner);
            leader.finish(result.clone());
            result
        }
    }
}

pub(crate) async fn event_projects_with_worktree_fingerprint(
    service: Arc<crate::daemon::workspace_service::DaemonWorkspaceService>,
) -> Result<(Projects, Option<WorktreeAdminFingerprint>), String> {
    let projects = event_projects(service).await?;
    let projects_for_fp = projects.clone();
    let fingerprint = ferryx_foundation::blocking::run_blocking(move || {
        Ok(worktree_admin_fingerprint(&projects_for_fp))
    })
    .await
    .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_owned())?;
    Ok((projects, fingerprint))
}

fn project_inventory(
    service: &crate::daemon::workspace_service::DaemonWorkspaceService,
    context: &RequestContext,
    scope: ProjectListScope,
) -> Result<Projects, String> {
    let c = service.catalog()?;
    let desktop_local = match scope {
        ProjectListScope::All => false,
        ProjectListScope::DesktopLocal => true,
        ProjectListScope::Auto => c.desktop_local_projects.is_some(),
    };
    let mut projects = Vec::new();
    let mut completeness = if desktop_local && c.desktop_local_projects.is_none() {
        Completeness::Partial
    } else {
        Completeness::Complete
    };
    let mut failed = std::collections::BTreeSet::new();
    let mut probed =
        std::collections::HashMap::<std::path::PathBuf, Result<Project, String>>::new();
    let scoped_rows: std::collections::BTreeMap<_, _> = c
        .desktop_local_projects
        .iter()
        .flatten()
        .map(|member| {
            (
                member.workspace_id.clone(),
                super::workspace_catalog::CatalogRow {
                    repo_root: member.repo_root.clone(),
                    mirror_exposed: true,
                    availability: Availability::Invalid,
                    internal: false,
                },
            )
        })
        .collect();
    let rows = if desktop_local {
        &scoped_rows
    } else {
        &c.workspaces
    };
    // Distinct roots are probed in parallel (up to 6 workers); deterministic output order
    // is preserved by iterating `rows` (a `BTreeMap`) after probing completes. Daemon-internal
    // supervisor workspaces (`row.internal`) stay out of every user-facing project listing.
    let mut roots: Vec<(&String, &std::path::PathBuf)> = Vec::new();
    for (id, row) in rows {
        if row.internal || crate::worktree::is_internal_workspace_id(id) {
            continue;
        }
        if !roots.iter().any(|(_, root)| *root == &row.repo_root) {
            roots.push((id, &row.repo_root));
        }
    }
    if roots.len() <= 1 {
        if let Some((id, root)) = roots.first() {
            probed.insert(
                (*root).clone(),
                project_cached(service, id, root, c.revision, context),
            );
        }
    } else {
        let next = std::sync::atomic::AtomicUsize::new(0);
        let results = std::sync::Mutex::new(Vec::with_capacity(roots.len()));
        std::thread::scope(|scope| {
            for _ in 0..roots.len().min(6) {
                scope.spawn(|| loop {
                    let index = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some((id, root)) = roots.get(index) else {
                        break;
                    };
                    let res = project_cached(service, id, root, c.revision, context);
                    results
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(((*root).clone(), res));
                });
            }
        });
        probed.extend(results.into_inner().unwrap_or_else(|e| e.into_inner()));
    }
    for (id, row) in rows {
        if row.internal || crate::worktree::is_internal_workspace_id(id) {
            continue;
        }
        let probe = match probed.get(&row.repo_root) {
            Some(cached) => cached.clone(),
            None => {
                let res = project_cached(service, id, &row.repo_root, c.revision, context);
                probed.insert(row.repo_root.clone(), res.clone());
                res
            }
        };
        match probe {
            Ok(mut p) => {
                p.workspace_id = id.clone();
                projects.push(p);
            }
            Err(error) => {
                context.check()?;
                tracing::warn!(%error, "Project inventory probe incomplete");
                completeness = Completeness::Partial;
                failed.insert(id.clone());
                projects.push(Project {
                    workspace_id: id.clone(),
                    repo_root: row.repo_root.to_str().ok_or("INVALID_PATH")?.into(),
                    git_root: None,
                    git_common_dir: None,
                    git_remote: None,
                    git_branch: None,
                    git_head: None,
                    availability: if desktop_local {
                        Availability::Invalid
                    } else {
                        row.availability.clone()
                    },
                    revision: c.revision,
                });
            }
        }
    }
    #[cfg(any(test, feature = "test-support"))]
    if let Some(probe) = service.transaction_probe.read().clone() {
        probe("eventInventoryObserved");
    }
    // Fast path: when no workspace changed availability and catalog revision is unchanged, avoid
    // contending on the global `mutation_gate`.
    let mut current = service.catalog()?;
    if current.revision != c.revision {
        return Err("STALE_REVISION".into());
    }
    let has_availability_change = projects.iter().any(|p| {
        current
            .workspaces
            .get(&p.workspace_id)
            .is_some_and(|row| row.availability != p.availability)
    });
    if has_availability_change {
        let _gate = service
            .mutation_gate
            .try_lock_until(context.deadline)
            .ok_or("TIMEOUT")?;
        context.check()?;
        current = service.catalog()?;
        // Never apply observations to a registration that changed while probing.
        if current.revision != c.revision {
            return Err("STALE_REVISION".into());
        }
        let changed: Vec<_> = projects
            .iter()
            .filter(|p| {
                current
                    .workspaces
                    .get(&p.workspace_id)
                    .is_some_and(|row| row.availability != p.availability)
            })
            .cloned()
            .collect();
        if !changed.is_empty() {
            current.revision.0 = current
                .revision
                .0
                .checked_add(1)
                .ok_or("CAPACITY_EXCEEDED")?;
            for p in &changed {
                current
                    .workspaces
                    .get_mut(&p.workspace_id)
                    .expect("observed registration")
                    .availability = p.availability.clone();
            }
            if super::workspace_catalog::persist(&service.catalog_path, &current).is_err() {
                *service.catalog.lock() = Err("MACHINE_SERVICE_UNAVAILABLE".into());
                return Err("OPERATION_OUTCOME_UNKNOWN".into());
            }
            *service.catalog.lock() = Ok(current.clone());
            for mut p in changed {
                p.revision = current.revision;
                service.machine_events.publish_revision(
                    current.revision.0,
                    "projectAvailabilityChanged",
                    Some(&p.workspace_id),
                    None,
                    serde_json::json!(p),
                );
            }
            for p in &mut projects {
                p.revision = current.revision;
            }
        }
    }
    let unavailable_workspace_ids = projects
        .iter()
        .filter(|p| p.availability != Availability::Ready || failed.contains(&p.workspace_id))
        .map(|p| p.workspace_id.clone())
        .collect();
    let inventory = Projects {
        revision: current.revision,
        completeness,
        desktop_local_snapshot_exists: current.desktop_local_projects.is_some(),
        projects,
        unavailable_workspace_ids,
    };
    if serde_json::to_vec(&inventory)
        .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE")?
        .len()
        > 1024 * 1024
    {
        return Err("OUTPUT_LIMIT_EXCEEDED".into());
    }
    Ok(inventory)
}

#[derive(Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectQuery {
    scope: Option<String>,
}

pub async fn list_scoped(
    state: State<Arc<RemoteGatewayState>>,
    axum::extract::Query(query): axum::extract::Query<ProjectQuery>,
    headers: HeaderMap,
) -> Response {
    let scope = match query.scope.as_deref() {
        None => ProjectListScope::All,
        Some("desktopLocal") => ProjectListScope::DesktopLocal,
        Some("auto") => ProjectListScope::Auto,
        Some(_) => return failure("INVALID_REQUEST", &uuid::Uuid::new_v4().to_string()),
    };
    list_inventory(state, headers, scope).await
}

pub async fn list(state: State<Arc<RemoteGatewayState>>, headers: HeaderMap) -> Response {
    list_inventory(state, headers, ProjectListScope::All).await
}

/// The machine each SSH project of this host lives on, keyed by the project's workspace id: the
/// paired host whose saved SSH host is the one the project uses (linked explicitly, or adopted
/// once an SSH forward's attach handshake proved it reaches that machine). Never a hostname match.
async fn ssh_project_owners(
    state: &RemoteGatewayState,
) -> std::collections::HashMap<String, String> {
    let Some(hosts) = state.paired_hosts() else {
        return Default::default();
    };
    let by_ssh_host: std::collections::HashMap<String, String> = match hosts.list().await {
        Ok(views) => {
            let aliases = hosts.ssh_aliases().await.unwrap_or_else(|error| {
                tracing::debug!(?error, "sidebar SSH owners: linked SSH hosts unreadable");
                Default::default()
            });
            views
                .into_iter()
                .flat_map(|view| {
                    let further = aliases.get(&view.host_id).cloned().unwrap_or_default();
                    let machine = view.machine_id;
                    view.ssh_host_id
                        .into_iter()
                        .chain(further)
                        .map(move |ssh| (ssh, machine.clone()))
                })
                .collect()
        }
        Err(error) => {
            tracing::debug!(?error, "sidebar SSH owners: paired hosts unreadable");
            return Default::default();
        }
    };
    if by_ssh_host.is_empty() {
        return Default::default();
    }
    match super::ssh::projects(state).await {
        Ok(projects) => projects
            .into_iter()
            .filter_map(|project| {
                let owner = by_ssh_host.get(&project.host_id)?.clone();
                Some((project.workspace_id, owner))
            })
            .collect(),
        Err(error) => {
            tracing::debug!(?error, "sidebar SSH owners: SSH projects unreadable");
            Default::default()
        }
    }
}

/// Names the owning machine (`ownerMachineId`) on each SSH member of the published model whose
/// machine is a known paired machine, so a phone can open that checkout on the machine itself.
/// Every other member, and a member that already carries a value, is left as published.
pub fn annotate_ssh_owners(
    model: &mut serde_json::Value,
    owners: &std::collections::HashMap<String, String>,
) {
    let Some(projects) = model
        .get_mut("projects")
        .and_then(serde_json::Value::as_array_mut)
    else {
        return;
    };
    for member in projects
        .iter_mut()
        .filter_map(|project| project.get_mut("members"))
        .filter_map(serde_json::Value::as_array_mut)
        .flatten()
    {
        if member.get("kind").and_then(serde_json::Value::as_str) != Some("ssh") {
            continue;
        }
        let Some(owner) = member
            .get("workspaceId")
            .and_then(serde_json::Value::as_str)
            .and_then(|workspace_id| owners.get(workspace_id))
        else {
            continue;
        };
        if let Some(fields) = member.as_object_mut() {
            fields
                .entry("ownerMachineId")
                .or_insert_with(|| serde_json::Value::String(owner.clone()));
        }
    }
}

/// GET /api/v1/workspace/sidebar: the desktop model plus the owner's durable lifecycle read.
/// Lifecycle state cannot depend on a desktop being connected to republish its cached snapshot.
pub async fn sidebar(State(state): State<Arc<RemoteGatewayState>>, headers: HeaderMap) -> Response {
    let ssh_owners = ssh_project_owners(&state).await;
    // The same owner permission as `panel.lanes`; other sidebar readers retain the old shape.
    let lifecycle =
        if super::server::agent_control_service::http_device_async(&state, &headers, true)
            .await
            .is_ok()
        {
            match crate::supervisor_bridge::supervisor_gateway_bridge()
                .lane_lifecycle_read()
                .await
            {
                Ok((200, model)) => Some(model),
                Ok((status, error)) => {
                    tracing::warn!(status, %error, "sidebar lifecycle read failed");
                    None
                }
                Err(error) => {
                    tracing::debug!(
                        ?error,
                        "sidebar lifecycle unavailable without a serving hub"
                    );
                    None
                }
            }
        } else {
            None
        };
    let id = uuid::Uuid::new_v4().to_string();
    execute(
        state,
        headers,
        false,
        id.clone(),
        move |state, headers, _context| match authorize(state, headers) {
            Ok(_) => {
                let services = state
                    .machine_services
                    .as_ref()
                    .expect("authorized services");
                // `lifecycle` is additive: absent (not null) when unreadable, keeping the legacy shape.
                let model = services.workspaces.sidebar.model().map(|model| {
                    let mut model = model.as_ref().clone();
                    annotate_ssh_owners(&mut model, &ssh_owners);
                    model
                });
                let mut body = serde_json::json!({ "model": model });
                // The saved rows stay; the reader overlays what the owner daemon holds now.
                if !services.workspaces.sidebar.desktop_connected() {
                    body["live"] = false.into();
                    // Their registry rows remain, so the reader must not add them back.
                    match services.workspaces.removed_desktop_projects() {
                        Ok(removed) => body["removedProjects"] = removed.into(),
                        Err(error) => tracing::warn!(%error, "Removed projects unreadable"),
                    }
                }
                if let Some(lifecycle) = lifecycle {
                    body["lifecycle"] = lifecycle;
                }
                response(200, body)
            }
            Err(e) => failure(&e, &id),
        },
    )
    .await
}

const PROJECT_INVENTORY_MAX_ATTEMPTS: usize = 3;

async fn list_inventory(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    scope: ProjectListScope,
) -> Response {
    let id = uuid::Uuid::new_v4().to_string();
    execute(
        state,
        headers,
        false,
        id.clone(),
        move |state, headers, context| {
            let services = state
                .machine_services
                .as_ref()
                .expect("authorized services");
            let result = (|| {
                authorize(state, headers)?;
                #[cfg(any(test, feature = "test-support"))]
                probe(state, "listProbe");
                for attempt in 0..PROJECT_INVENTORY_MAX_ATTEMPTS {
                    match project_inventory(&services.workspaces, context, scope) {
                        Ok(inventory) => return Ok(inventory),
                        Err(code)
                            if code == "STALE_REVISION"
                                && attempt + 1 < PROJECT_INVENTORY_MAX_ATTEMPTS =>
                        {
                            context.check()?;
                            authorize(state, headers)?;
                            continue;
                        }
                        Err(code) => return Err(code),
                    }
                }
                Err("STALE_REVISION".into())
            })();
            match result {
                Ok(p) => response(200, p),
                Err(e) => failure(&e, &id),
            }
        },
    )
    .await
}
pub async fn register(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    mutate(state, headers, body, None).await
}
pub async fn unregister(
    State(state): State<Arc<RemoteGatewayState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    mutate(state, headers, body, Some(id)).await
}
async fn mutate(
    state: Arc<RemoteGatewayState>,
    headers: HeaderMap,
    body: Bytes,
    workspace: Option<String>,
) -> Response {
    let fallback = uuid::Uuid::new_v4().to_string();
    let decoded = if workspace.is_some() {
        decode_json::<UnregisterRequest>(&body, MACHINE_JSON_MAX_BYTES)
            .map(|r| (r.request_id, None, Some(r.expected_revision)))
    } else {
        decode_json::<RegisterRequest>(&body, MACHINE_JSON_MAX_BYTES)
            .map(|r| (r.request_id, Some(r.repo_path), None))
    };
    let operation_id = decoded
        .as_ref()
        .map(|r| r.0.clone())
        .unwrap_or_else(|_| fallback.clone());
    execute(
        state,
        headers,
        true,
        operation_id,
        move |state, headers, context| {
            let (id, repo, revision) = match decoded {
                Ok(r) => r,
                Err(DecodeError::PayloadTooLarge) => {
                    return failure("PAYLOAD_TOO_LARGE", &fallback)
                }
                Err(_) => return failure("INVALID_REQUEST", &fallback),
            };
            let request = id.clone();
            let runtime = tokio::runtime::Handle::current();
            let services = state
                .machine_services
                .as_ref()
                .expect("authorized services");
            let service = &services.workspaces;
            let result = (|| {
                context.check()?;
                let device = authorize(state, headers)?;
                let kind = if workspace.is_some() {
                    "unregisterProject"
                } else {
                    "registerProject"
                };
                let digest = format!(
                    "{:x}",
                    Sha256::digest(
                        serde_json::to_vec(&(kind, &workspace, &repo, revision))
                            .expect("request tuple")
                    )
                );
                let resource = workspace
                    .clone()
                    .unwrap_or_else(|| format!("project-{}", uuid::Uuid::new_v4().simple()));
                // Replay before probes, then prepare without holding the daemon-wide
                // publication gate. Other roots remain independently readable.
                if let Some(record) = service.journal.reconcile(&device, &request)? {
                    if record.digest != digest || record.kind != kind {
                        return Err("REQUEST_CONFLICT".into());
                    }
                    return Ok(record);
                }
                let prepared = if let Some(repo) = &repo {
                    #[cfg(any(test, feature = "test-support"))]
                    probe(state, "prepare");
                    let root = path(repo)?;
                    let root = match git(&root, &["rev-parse", "--show-toplevel"], context)? {
                        Some(top) => path(&top)?,
                        None => root,
                    };
                    let p = project(&resource, &root, crate::scoped_contracts::Epoch(0), context)?;
                    if p.availability == Availability::PermissionDenied {
                        return Err("PERMISSION_DENIED".into());
                    }
                    if p.availability != Availability::Ready {
                        return Err("INVALID_PATH".into());
                    }
                    Some((root, p))
                } else {
                    None
                };
                // At most eight admitted workers may wait; no unbounded pool queue.
                #[cfg(any(test, feature = "test-support"))]
                probe(state, "beforeGate");
                let workspace_gate = workspace.as_ref().map(|id| service.worktree_gate(id));
                let _workspace_gate = match &workspace_gate {
                    Some(gate) => Some(gate.try_write_until(context.deadline).ok_or("TIMEOUT")?),
                    None => None,
                };
                // Fast path for already machine-owned `registerProject` calls: return 200 OK
                // directly without locking `mutation_gate` or writing throwaway records into the
                // operation journal.
                if workspace.is_none() {
                    if let Some((root, prepared_project)) = &prepared {
                        if let Ok(c) = service.catalog() {
                            if let Some((existing, row)) =
                                c.workspaces.iter().find(|(_, r)| &r.repo_root == root)
                            {
                                if c.ownership.get(existing).is_some_and(|owner| owner.machine) {
                                    context.check()?;
                                    authorize(state, headers)?;
                                    let mut p = prepared_project.clone();
                                    p.workspace_id = existing.clone();
                                    p.repo_root =
                                        row.repo_root.to_str().ok_or("INVALID_PATH")?.into();
                                    p.revision = c.revision;
                                    return Ok(super::machine_operation_journal::Record {
                                        device_id: device.clone(),
                                        request_id: request.clone(),
                                        kind: kind.into(),
                                        digest: digest.clone(),
                                        resource: existing.clone(),
                                        created_at: 0,
                                        completed_at: None,
                                        status: 200,
                                        outcome_summary: Some("project".into()),
                                        operation: Operation::Completed {
                                            request_id: request.clone(),
                                            outcome: Box::new(OperationOutcome::Project {
                                                project: p,
                                            }),
                                        },
                                    });
                                }
                            }
                        }
                    }
                }
                let _gate = service
                    .mutation_gate
                    .try_lock_until(context.deadline)
                    .ok_or("TIMEOUT")?;
                context.check()?;
                authorize(state, headers)?;
                if let Begin::Existing(r) = service
                    .journal
                    .begin(&device, &request, kind, &digest, &resource)?
                {
                    return Ok(*r);
                }
                let outcome = (|| {
                    let mut c = service
                        .catalog()
                        .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE")?;
                    let (code, outcome, removed_wt_rev) = if let Some(workspace) = workspace {
                        if revision != Some(c.revision) {
                            return Err("STALE_REVISION".into());
                        }
                        if !c.workspaces.contains_key(&workspace) {
                            return Err("PROJECT_NOT_FOUND".into());
                        }
                        runtime.block_on(async {
                            for session in services.sessions.list_sessions().await {
                                let d = services
                                    .sessions
                                    .describe_session(&session)
                                    .await
                                    .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE")?;
                                if d.running && d.workspace_id.as_deref() == Some(&workspace) {
                                    return Err("PROJECT_BUSY");
                                }
                            }
                            Ok(())
                        })?;
                        authorize(state, headers)?;
                        c.workspaces.remove(&workspace);
                        if let Some(projects) = &mut c.desktop_local_projects {
                            projects.retain(|project| project.workspace_id != workspace);
                        }
                        c.ownership.remove(&workspace);
                        let removed_wt_rev = c
                            .worktree_observations
                            .remove(&workspace)
                            .and_then(|raw| {
                                super::workspace_catalog::parse_worktree_observation(&raw).0
                            });
                        (204, OperationOutcome::NoContent, removed_wt_rev)
                    } else {
                        let (root, prepared_project) = prepared.expect("register projection");
                        if path(&crate::worktree::strip_verbatim_prefix(
                            root.to_str().ok_or("INVALID_PATH")?,
                        ))? != root
                        {
                            return Err("INVALID_PATH".into());
                        }
                        // A stable native pathname is not a stable Git identity.
                        // Refresh under admission using the original request budget;
                        // project rejects a root now nested in another repository.
                        let mut p =
                            project(&prepared_project.workspace_id, &root, c.revision, context)?;
                        if p.availability == Availability::PermissionDenied {
                            return Err("PERMISSION_DENIED".into());
                        }
                        if p.availability != Availability::Ready {
                            return Err("INVALID_PATH".into());
                        }
                        let root = root.as_path();
                        if root.parent().is_none() {
                            return Err("INVALID_PATH".into());
                        }
                        if let Some((existing, row)) = c.workspaces.iter().find(|(id, r)| {
                            r.repo_root == root && !crate::worktree::is_internal_workspace_id(id)
                        }) {
                            p.workspace_id = existing.clone();
                            p.repo_root = row.repo_root.to_str().ok_or("INVALID_PATH")?.into();
                            let was_internal = row.internal;
                            p.revision = c.revision;
                            if !was_internal
                                && c.ownership
                                    .get(&p.workspace_id)
                                    .is_some_and(|owner| owner.machine)
                            {
                                return Ok((200, OperationOutcome::Project { project: p }));
                            }
                            if let Some(row) = c.workspaces.get_mut(&p.workspace_id) {
                                row.internal = false;
                            }
                            c.ownership
                                .entry(p.workspace_id.clone())
                                .or_default()
                                .machine = true;
                            if super::workspace_catalog::persist(&service.catalog_path, &c).is_err()
                            {
                                *service.catalog.lock() = Err("MACHINE_SERVICE_UNAVAILABLE".into());
                                return Err("OPERATION_OUTCOME_UNKNOWN".into());
                            }
                            *service.catalog.lock() = Ok(c.clone());
                            return Ok((200, OperationOutcome::Project { project: p }));
                        } else {
                            c.ownership.entry(resource.clone()).or_default().machine = true;
                            authorize(state, headers)?;
                            c.workspaces.insert(
                                resource.clone(),
                                super::workspace_catalog::CatalogRow {
                                    repo_root: root.to_owned(),
                                    mirror_exposed: false,
                                    availability: Availability::Ready,
                                    internal: false,
                                },
                            );
                            p.revision = crate::scoped_contracts::Epoch(
                                c.revision.0.checked_add(1).ok_or("CAPACITY_EXCEEDED")?,
                            );
                            (201, OperationOutcome::Project { project: p }, None)
                        }
                    };
                    let next_rev = c.revision.0.checked_add(1).ok_or("CAPACITY_EXCEEDED")?;
                    c.revision.0 = removed_wt_rev.map_or(next_rev, |rev| next_rev.max(rev.0));
                    c.transaction = Some(service.journal.catalog_receipt(
                        &device,
                        &request,
                        code,
                        outcome.clone(),
                    )?);
                    #[cfg(any(test, feature = "test-support"))]
                    probe(state, "beforeCommit");
                    context.check()?;
                    authorize(state, headers)?;
                    if super::workspace_catalog::persist(&service.catalog_path, &c).is_err() {
                        *service.catalog.lock() = Err("MACHINE_SERVICE_UNAVAILABLE".into());
                        return Err("OPERATION_OUTCOME_UNKNOWN".into());
                    }
                    let revision = c.revision.0;
                    *service.catalog.lock() = Ok(c);
                    match &outcome {
                        OperationOutcome::Project { project } => {
                            service.machine_events.publish_revision(
                                revision,
                                "projectRegistered",
                                Some(&project.workspace_id),
                                None,
                                serde_json::json!(project),
                            )
                        }
                        OperationOutcome::NoContent => service.machine_events.publish_revision(
                            revision,
                            "projectRemoved",
                            Some(&resource),
                            None,
                            serde_json::json!({}),
                        ),
                        _ => {}
                    }
                    #[cfg(any(test, feature = "test-support"))]
                    probe(state, "afterCatalog");
                    if code == 204 {
                        service.registry.unregister(&resource);
                    }
                    Ok::<_, String>((code, outcome))
                })();
                let (code, outcome) = match outcome {
                    Ok(v) => v,
                    Err(e) if e == "OPERATION_OUTCOME_UNKNOWN" => return Err(e),
                    Err(e) => (
                        status(&e),
                        OperationOutcome::Error {
                            error: error(&e, &request),
                        },
                    ),
                };
                let completed = service.journal.complete(&device, &request, code, outcome);
                if completed.is_err() {
                    *service.catalog.lock() = Err("MACHINE_SERVICE_UNAVAILABLE".into());
                }
                #[cfg(any(test, feature = "test-support"))]
                probe(state, "afterJournal");
                completed
            })();
            match result {
                Ok(r) => replay(r),
                Err(e) => failure(&e, &id),
            }
        },
    )
    .await
}
pub async fn operation(
    State(state): State<Arc<RemoteGatewayState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    execute(
        state,
        headers,
        false,
        id.clone(),
        move |state, headers, _context| {
            let device = match authorize(state, headers) {
                Ok(d) => d,
                Err(e) => return failure(&e, &uuid::Uuid::new_v4().to_string()),
            };
            if uuid::Uuid::parse_str(&id).is_err() {
                return failure("INVALID_REQUEST", &uuid::Uuid::new_v4().to_string());
            }
            match state
                .machine_services
                .as_ref()
                .expect("services")
                .workspaces
                .journal
                .reconcile(&device, &id)
            {
                Ok(Some(r)) => match r.operation {
                    Operation::Pending { .. } => response(202, r.operation),
                    Operation::OutcomeUnknown { .. } => failure("OPERATION_OUTCOME_UNKNOWN", &id),
                    Operation::ResultExpired { .. } => failure("OPERATION_RESULT_EXPIRED", &id),
                    operation => response(200, operation),
                },
                Ok(None) => failure("OPERATION_NOT_FOUND", &id),
                Err(e) => failure(&e, &id),
            }
        },
    )
    .await
}

#[cfg(test)]
mod fast_git_probe_tests {
    use super::*;

    fn create_valid_git_dir(git_dir: &std::path::Path) {
        std::fs::create_dir_all(git_dir.join("objects")).unwrap();
        std::fs::create_dir_all(git_dir.join("refs")).unwrap();
        std::fs::write(git_dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    }

    #[test]
    fn resolve_git_dirs_fast_covers_plain_standard_worktree_and_fallbacks() {
        let tmp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(tmp.path()).unwrap();

        // Plain directory without any ancestor `.git` resolves directly without spawning git.
        let plain = base.join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        assert_eq!(resolve_git_dirs_fast_inner(&plain), Some(None));

        // Standard repo with a branch whose name contains "worktree" still hits the fast path.
        let repo = base.join("repo");
        let git_dir = repo.join(".git");
        create_valid_git_dir(&git_dir);
        std::fs::write(
            git_dir.join("config"),
            "[core]\n\tbare = false\n[branch \"feat/worktree-fix\"]\n\tremote = origin\n",
        )
        .unwrap();
        let expected_common = git_dir.to_string_lossy().into_owned();
        assert_eq!(
            resolve_git_dirs_fast_inner(&repo),
            Some(Some((
                repo.clone(),
                git_dir.clone(),
                expected_common.clone()
            )))
        );

        // Nested subdirectory falls back to git rev-parse so Invalid detection matches Git.
        let nested = repo.join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        assert_eq!(resolve_git_dirs_fast_inner(&nested), None);

        // Linked worktree (.git file + relative commondir, including CRLF) resolves directly.
        let wt_git_dir = git_dir.join("worktrees").join("wt1");
        let wt = base.join("wt1");
        std::fs::create_dir_all(&wt_git_dir).unwrap();
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(wt_git_dir.join("HEAD"), "ref: refs/heads/feat\r\n").unwrap();
        std::fs::write(wt_git_dir.join("commondir"), "../..\r\n").unwrap();
        std::fs::write(wt.join(".git"), "gitdir: ../repo/.git/worktrees/wt1\r\n").unwrap();
        assert_eq!(
            resolve_git_dirs_fast_inner(&wt),
            Some(Some((wt.clone(), wt_git_dir, expected_common)))
        );

        // Invalid `.git` file formats must fall back to git rev-parse.
        for bad_gitfile in [
            "gitdir:../repo/.git/worktrees/wt1\n",
            "  gitdir: ../repo/.git/worktrees/wt1\n",
            "\ngitdir: ../repo/.git/worktrees/wt1\n",
            "gitdir: ../repo/.git/worktrees/wt1 \n",
        ] {
            std::fs::write(wt.join(".git"), bad_gitfile).unwrap();
            assert_eq!(
                resolve_git_dirs_fast_inner(&wt),
                None,
                "invalid gitdir file must fall back: {bad_gitfile:?}"
            );
        }

        // Corrupt `.git` missing HEAD, objects/, refs/, or with invalid HEAD falls back.
        let no_head = base.join("no-head");
        std::fs::create_dir_all(no_head.join(".git/objects")).unwrap();
        std::fs::create_dir_all(no_head.join(".git/refs")).unwrap();
        assert_eq!(resolve_git_dirs_fast_inner(&no_head), None);

        let no_objects = base.join("no-objects");
        std::fs::create_dir_all(no_objects.join(".git/refs")).unwrap();
        std::fs::write(no_objects.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        assert_eq!(resolve_git_dirs_fast_inner(&no_objects), None);

        let no_refs = base.join("no-refs");
        std::fs::create_dir_all(no_refs.join(".git/objects")).unwrap();
        std::fs::write(no_refs.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        assert_eq!(resolve_git_dirs_fast_inner(&no_refs), None);

        let bad_head = base.join("bad-head");
        create_valid_git_dir(&bad_head.join(".git"));
        for bad_head_content in [
            "not-a-valid-head\n",
            "\nref: refs/heads/main\n",
            "ref: refs/heads/bad name\n",
        ] {
            std::fs::write(bad_head.join(".git/HEAD"), bad_head_content).unwrap();
            assert_eq!(
                resolve_git_dirs_fast_inner(&bad_head),
                None,
                "invalid HEAD must fall back: {bad_head_content:?}"
            );
        }

        // Config edge cases (implicit booleans, inline directives, extensions, BOM, format v1).
        for cfg in [
            "[core]\n\tbare = true\n",
            "[core]\n\tbare\n",
            "[core] bare = true\n",
            "[core]\n\tworktree = /tmp/other\n",
            "[core] worktree = /tmp/other\n",
            "[core]\n\trepositoryformatversion = 1\n",
            "[ core ]\n\tbare = false\n",
            "[include]\n\tpath = extra.gitconfig\n",
            "[include.extra]\n\tpath = extra.gitconfig\n",
            "[includeIf \"gitdir:/tmp/\"]\n\tpath = extra.gitconfig\n",
            "[extensions]\n\tworktreeConfig = true\n",
            "[extensions]\n\tworktreeConfig\n",
            "\u{feff}[core]\n\tbare = true\n",
        ] {
            std::fs::write(git_dir.join("config"), cfg).unwrap();
            assert_eq!(
                resolve_git_dirs_fast_inner(&repo),
                None,
                "config must fall back: {cfg:?}"
            );
        }
    }

    #[test]
    fn worktree_admin_fingerprint_detects_linked_worktree_add_branch_lock_and_remove() {
        let tmp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(tmp.path()).unwrap();
        let repo = base.join("repo");
        let git_dir = repo.join(".git");
        create_valid_git_dir(&git_dir);

        let projects = Projects {
            revision: crate::scoped_contracts::Epoch(1),
            completeness: Completeness::Complete,
            desktop_local_snapshot_exists: false,
            projects: vec![Project {
                workspace_id: "repo".into(),
                repo_root: repo.to_string_lossy().into(),
                git_root: Some(repo.to_string_lossy().into()),
                git_common_dir: Some(git_dir.to_string_lossy().into()),
                git_remote: None,
                git_branch: Some("main".into()),
                git_head: None,
                availability: Availability::Ready,
                revision: crate::scoped_contracts::Epoch(1),
            }],
            unavailable_workspace_ids: Vec::new(),
        };

        let fp0 = worktree_admin_fingerprint(&projects).unwrap();
        let wt_admin = git_dir.join("worktrees").join("feat");
        std::fs::create_dir_all(&wt_admin).unwrap();
        std::fs::write(wt_admin.join("gitdir"), "/tmp/wt/.git\n").unwrap();
        std::fs::write(wt_admin.join("HEAD"), "ref: refs/heads/feat\n").unwrap();
        let fp1 = worktree_admin_fingerprint(&projects).unwrap();
        assert_ne!(fp0, fp1, "adding linked worktree must change fingerprint");

        std::fs::write(wt_admin.join("HEAD"), "ref: refs/heads/feat-2\n").unwrap();
        let fp2 = worktree_admin_fingerprint(&projects).unwrap();
        assert_ne!(
            fp1, fp2,
            "switching linked worktree branch must change fingerprint"
        );

        std::fs::write(wt_admin.join("locked"), "busy\n").unwrap();
        let fp3 = worktree_admin_fingerprint(&projects).unwrap();
        assert_ne!(fp2, fp3, "locking linked worktree must change fingerprint");

        std::fs::remove_dir_all(&wt_admin).unwrap();
        let fp4 = worktree_admin_fingerprint(&projects).unwrap();
        assert_eq!(
            fp4, fp0,
            "removing linked worktree restores baseline fingerprint"
        );

        std::fs::create_dir_all(git_dir.join("reftable")).unwrap();
        assert_eq!(
            worktree_admin_fingerprint(&projects),
            None,
            "reftable repo conservatively disables fingerprint suppression"
        );
    }

    fn test_request_context() -> (tokio::sync::watch::Sender<bool>, RequestContext) {
        let (grant, revoked) = tokio::sync::watch::channel(false);
        (
            grant,
            RequestContext {
                cancelled: Arc::new(AtomicBool::new(false)),
                cancellation: Arc::new(tokio::sync::Notify::new()),
                deadline: Instant::now() + Duration::from_secs(30),
                revoked,
            },
        )
    }

    #[test]
    fn project_cached_caches_invalid_and_nongit_dirs_and_invalidates_on_git_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(tmp.path()).unwrap();
        let service = crate::daemon::workspace_service::DaemonWorkspaceService::new(
            crate::worktree::WorkspaceRegistry::new(),
            base.join("catalog.json"),
        );
        let (_grant, ctx) = test_request_context();
        let rev = crate::scoped_contracts::Epoch(1);

        // 1. Plain non-git directory is Ready with git_root: None and MUST be cached.
        let plain = base.join("plain-dir");
        std::fs::create_dir_all(&plain).unwrap();
        let p1 = project_cached(&service, "plain", &plain, rev, &ctx).unwrap();
        assert_eq!(p1.availability, Availability::Ready);
        assert!(p1.git_root.is_none());
        let fp_plain = probe_fingerprint(&plain);
        assert!(fp_plain.dot_git.is_none());
        assert!(fp_plain.ancestor_dot_git_path.is_none());
        assert!(
            service
                .project_inventory_cache
                .get(&plain, &fp_plain)
                .is_some(),
            "non-git Ready directory must be cached"
        );

        // 2. Creating `root/.git` inside the plain directory invalidates the cache immediately.
        create_valid_git_dir(&plain.join(".git"));
        let fp_after_init = probe_fingerprint(&plain);
        assert_ne!(fp_plain, fp_after_init);
        assert!(service
            .project_inventory_cache
            .get(&plain, &fp_after_init)
            .is_none());
        let p2 = project_cached(&service, "plain", &plain, rev, &ctx).unwrap();
        assert_eq!(p2.availability, Availability::Ready);
        assert_eq!(
            p2.git_root.as_deref(),
            Some(plain.to_string_lossy().as_ref())
        );

        // 3. Removing `root/.git` invalidates the cache and returns to non-git Ready.
        std::fs::remove_dir_all(plain.join(".git")).unwrap();
        let fp_after_remove = probe_fingerprint(&plain);
        assert_ne!(fp_after_init, fp_after_remove);
        let p3 = project_cached(&service, "plain", &plain, rev, &ctx).unwrap();
        assert_eq!(p3.availability, Availability::Ready);
        assert!(p3.git_root.is_none());

        // 4. Nested subdirectory inside a Git repo is Invalid and MUST be cached.
        let parent_repo = base.join("parent-repo");
        let nested = parent_repo.join("sub").join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        // First probe while parent_repo has no `.git` -> Ready (non-git).
        let n1 = project_cached(&service, "nested", &nested, rev, &ctx).unwrap();
        assert_eq!(n1.availability, Availability::Ready);
        assert!(n1.git_root.is_none());
        let fp_n1 = probe_fingerprint(&nested);
        assert!(fp_n1.ancestor_dot_git_path.is_none());

        // Now create ancestor `.git` -> fingerprint changes -> cache invalidates -> Invalid!
        create_valid_git_dir(&parent_repo.join(".git"));
        let fp_n2 = probe_fingerprint(&nested);
        assert_ne!(fp_n1, fp_n2);
        assert_eq!(
            fp_n2.ancestor_dot_git_path.as_deref(),
            Some(parent_repo.join(".git").as_path())
        );
        assert!(fp_n2.ancestor_dot_git.is_some());
        let n2 = project_cached(&service, "nested", &nested, rev, &ctx).unwrap();
        assert_eq!(n2.availability, Availability::Invalid);
        assert!(
            service
                .project_inventory_cache
                .get(&nested, &fp_n2)
                .is_some(),
            "Invalid nested git directory must be cached"
        );

        // Removing ancestor `.git` invalidates the Invalid cache entry -> Ready again!
        std::fs::remove_dir_all(parent_repo.join(".git")).unwrap();
        let fp_n3 = probe_fingerprint(&nested);
        assert_ne!(fp_n2, fp_n3);
        assert!(fp_n3.ancestor_dot_git_path.is_none());
        let n3 = project_cached(&service, "nested", &nested, rev, &ctx).unwrap();
        assert_eq!(n3.availability, Availability::Ready);
        assert!(n3.git_root.is_none());
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_10wh_project_cached_20_nested_and_nongit_polls() {
        let tmp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(tmp.path()).unwrap();
        let service = crate::daemon::workspace_service::DaemonWorkspaceService::new(
            crate::worktree::WorkspaceRegistry::new(),
            base.join("catalog.json"),
        );
        let (_grant, ctx) = test_request_context();
        let rev = crate::scoped_contracts::Epoch(1);

        let repo = base.join("monorepo");
        create_valid_git_dir(&repo.join(".git"));
        let mut roots = Vec::with_capacity(20);
        for i in 0..10usize {
            let nested = repo.join(format!("nested-{i}"));
            std::fs::create_dir_all(&nested).unwrap();
            roots.push((format!("nested-{i}"), nested));
        }
        for i in 0..10usize {
            let plain = base.join(format!("plain-{i}"));
            std::fs::create_dir_all(&plain).unwrap();
            roots.push((format!("plain-{i}"), plain));
        }

        // Prime cache (initial cold probe).
        let cold_start = Instant::now();
        for (id, root) in &roots {
            let _ = project_cached(&service, id, root, rev, &ctx).unwrap();
        }
        let cold_ms = cold_start.elapsed().as_secs_f64() * 1000.0;

        // Measure 20 steady-state poll sweeps across all 20 nested/non-git workspaces.
        let warm_start = Instant::now();
        for _ in 0..20 {
            for (id, root) in &roots {
                let _ = project_cached(&service, id, root, rev, &ctx).unwrap();
            }
        }
        let warm_ms = warm_start.elapsed().as_secs_f64() * 1000.0;
        eprintln!(
            "10WH_BENCH project_cached_20_nested_nongit cold_ms={cold_ms:.3} warm_20_sweeps_ms={warm_ms:.3} per_sweep_ms={:.3}",
            warm_ms / 20.0
        );
    }
}
