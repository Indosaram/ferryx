//! Machine-only project routes. Blocking transactions share the daemon admission gate.
pub(crate) mod layout;
pub(crate) mod worktrees;
use super::{
    auth::{DeviceAccessScope, DevicePermission},
    backend::RemoteSessionBackend,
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

struct RequestContext {
    cancelled: Arc<AtomicBool>,
    cancellation: Arc<tokio::sync::Notify>,
    deadline: Instant,
    revoked: tokio::sync::watch::Receiver<bool>,
}
pub(super) struct CancelWork(
    pub(super) Arc<AtomicBool>,
    pub(super) Arc<tokio::sync::Notify>,
);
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

pub(super) struct Admission {
    pub(super) deadline: Instant,
    pub(super) revoked: tokio::sync::watch::Receiver<bool>,
    _permit: tokio::sync::OwnedSemaphorePermit,
}
tokio::task_local! { pub(super) static ADMISSION: Arc<Admission>; }
pub(super) static AUTH_SLOTS: std::sync::LazyLock<Arc<tokio::sync::Semaphore>> =
    std::sync::LazyLock::new(|| Arc::new(tokio::sync::Semaphore::new(16)));

/// How long a read waits for a busy project-read slot before it is refused as
/// `CAPACITY_EXCEEDED` (which callers retry). Well below the 30 s a phone's tunnel request waits.
const READ_SLOT_WAIT: Duration = Duration::from_secs(10);

pub(super) async fn admit(
    state: Arc<RemoteGatewayState>,
    headers: HeaderMap,
    mutation: bool,
    id: &str,
) -> Result<Arc<Admission>, Refusal> {
    let deadline = Instant::now() + Duration::from_secs(if mutation { 40 } else { 35 });
    admit_until(state, headers, mutation, id, deadline).await
}

pub(super) async fn admit_until(
    state: Arc<RemoteGatewayState>,
    headers: HeaderMap,
    mutation: bool,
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
        #[cfg(test)]
        if auth_state.machine_services.is_some() {
            probe(&auth_state, "authEntry");
        }
        Ok(authorize(&auth_state, &auth_headers).and_then(|device| {
            auth_state
                .auth_manager
                .device_revocation(&device)
                .map_err(|_| "UNAUTHORIZED".into())
        }))
    });
    let revoked = match tokio::time::timeout_at(
        tokio::time::Instant::from_std(deadline),
        authenticated,
    )
    .await
    {
        Ok(Ok(Ok(revoked))) => revoked,
        Ok(Ok(Err(e))) => return Err(failure(&e, id).into()),
        Ok(Err(_)) => return Err(failure("MACHINE_SERVICE_UNAVAILABLE", id).into()),
        Err(_) => return Err(failure("TIMEOUT", id).into()),
    };
    let Some(services) = &state.machine_services else {
        return Err(failure("MACHINE_SERVICE_UNAVAILABLE", id).into());
    };
    // A mutation is refused at once when its slots are full (a caller must not queue writes it
    // cannot see). A read waits a short while for a slot instead: one phone opening its worktree
    // list sends the project, worktree and session reads together, and refusing the ones that
    // found every slot busy failed that whole first load. The wait stays well inside a client's
    // own request timeout, so a read that still finds no slot gets the retryable refusal rather
    // than no answer at all.
    let permit = if mutation {
        services
            .workspaces
            .project_mutations
            .clone()
            .try_acquire_owned()
            .map_err(|_| failure("CAPACITY_EXCEEDED", id))?
    } else {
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
    };
    Ok(Arc::new(Admission {
        deadline,
        revoked,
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
            #[cfg(test)]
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

#[cfg(test)]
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
        | "DIRTY_WORKTREE"
        | "WORKTREE_LOCKED"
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
pub(super) fn response(s: u16, value: impl serde::Serialize) -> Response {
    (
        StatusCode::from_u16(s).expect("HTTP status"),
        [("cache-control", "no-store")],
        Json(value),
    )
        .into_response()
}
pub(super) fn failure(code: &str, id: &str) -> Response {
    response(
        status(code),
        ErrorEnvelope {
            error: error(code, id),
        },
    )
}
pub(super) fn authorize(state: &RemoteGatewayState, headers: &HeaderMap) -> Result<String, String> {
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
    Ok(device.id)
}
pub(super) async fn authorize_async(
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

#[cfg(all(test, unix))]
thread_local! { static CHILD_STARTED: std::cell::RefCell<Option<tokio::sync::oneshot::Sender<u32>>> = const { std::cell::RefCell::new(None) }; }

/// Synchronous domain callers may themselves be inside either Tokio runtime
/// flavor. Never nest block_on or depend on that runtime making progress: drive
/// the child supervisor on a scoped worker with its own IO/time driver instead.
/// Async transports must still put the enclosing transaction in run_blocking.
fn run_child(
    command: tokio::process::Command,
    context: &RequestContext,
) -> Result<Option<String>, String> {
    context.check()?;
    #[cfg(all(test, unix))]
    let started = CHILD_STARTED.with(|slot| slot.borrow_mut().take());
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("workspace-child".into())
            .spawn_scoped(scope, move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?;
                #[cfg(all(test, unix))]
                CHILD_STARTED.with(|slot| *slot.borrow_mut() = started);
                runtime.block_on(run_child_async(command, context))
            })
            .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })
}

async fn run_child_async(
    mut command: tokio::process::Command,
    context: &RequestContext,
) -> Result<Option<String>, String> {
    context.check()?;
    use tokio::io::AsyncReadExt;
    command
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut child = command.spawn().map_err(|_| "MACHINE_SERVICE_UNAVAILABLE")?;
    #[cfg(all(test, unix))]
    CHILD_STARTED.with(|slot| {
        if let Some(started) = slot.borrow_mut().take() {
            started
                .send(child.id().expect("active child"))
                .expect("child observer");
        }
    });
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

fn resolve_rev_parse_paths(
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
fn parse_remote_origin_url(config: &str) -> Option<Option<String>> {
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
    if let Ok(mut url) = reqwest::Url::parse(&s) {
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
            let (top, git_dir, common_dir) = match resolve_rev_parse_paths(root, &rev_out) {
                Some(values) => values,
                None => {
                    let Some(top) = git(root, &["rev-parse", "--show-toplevel"], context)? else {
                        if root.join(".git").exists() {
                            p.availability = Availability::Invalid;
                        }
                        return Ok(());
                    };
                    let common = git(root, &["rev-parse", "--git-common-dir"], context)?
                        .filter(|raw| !raw.is_empty())
                        .map(|raw| resolve_git_path(root, &raw).to_string_lossy().into_owned())
                        .unwrap_or_default();
                    (resolve_git_path(root, &top), PathBuf::new(), common)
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
/// Reuse the same rich projection and child budget before the durable commit.
/// The subprocess adapter supports synchronous callers with or without Tokio.
pub(crate) fn registration_project(id: &str, root: &std::path::Path) -> Result<Project, String> {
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

pub(crate) async fn event_projects(
    service: Arc<crate::daemon::workspace_service::DaemonWorkspaceService>,
) -> Result<Projects, String> {
    let permit = service
        .project_reads
        .clone()
        .try_acquire_owned()
        .map_err(|_| "CAPACITY_EXCEEDED")?;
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
    ferryx_foundation::blocking::run_blocking(move || {
        let (_permit, _grant) = (permit, grant);
        Ok(project_inventory(&service, &context, ProjectListScope::All))
    })
    .await
    .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_owned())?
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
    // is preserved by iterating `rows` (a `BTreeMap`) after probing completes.
    let mut roots: Vec<(&String, &std::path::PathBuf)> = Vec::new();
    for (id, row) in rows {
        if !roots.iter().any(|(_, root)| *root == &row.repo_root) {
            roots.push((id, &row.repo_root));
        }
    }
    if roots.len() <= 1 {
        if let Some((id, root)) = roots.first() {
            probed.insert((*root).clone(), project(id, root, c.revision, context));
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
                    let res = project(id, root, c.revision, context);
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
        let probe = match probed.get(&row.repo_root) {
            Some(cached) => cached.clone(),
            None => {
                let res = project(id, &row.repo_root, c.revision, context);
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
    #[cfg(test)]
    if let Some(probe) = service.transaction_probe.read().clone() {
        probe("eventInventoryObserved");
    }
    let _gate = service
        .mutation_gate
        .try_lock_until(context.deadline)
        .ok_or("TIMEOUT")?;
    context.check()?;
    let mut current = service.catalog()?;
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
        Ok(views) => views
            .into_iter()
            .filter_map(|view| Some((view.ssh_host_id?, view.machine_id)))
            .collect(),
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
pub(super) fn annotate_ssh_owners(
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
            match crate::hub_runtime::lane_lifecycle_local("read", serde_json::Value::Null).await {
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
                #[cfg(test)]
                probe(state, "listProbe");
                project_inventory(&services.workspaces, context, scope)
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
                    #[cfg(test)]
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
                #[cfg(test)]
                probe(state, "beforeGate");
                let workspace_gate = workspace.as_ref().map(|id| service.worktree_gate(id));
                let _workspace_gate = match &workspace_gate {
                    Some(gate) => Some(gate.try_lock_until(context.deadline).ok_or("TIMEOUT")?),
                    None => None,
                };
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
                    let (code, outcome) = if let Some(workspace) = workspace {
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
                        (204, OperationOutcome::NoContent)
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
                        if let Some((existing, row)) =
                            c.workspaces.iter().find(|(_, r)| r.repo_root == root)
                        {
                            p.workspace_id = existing.clone();
                            p.repo_root = row.repo_root.to_str().ok_or("INVALID_PATH")?.into();
                            p.revision = c.revision;
                            if c.ownership
                                .get(&p.workspace_id)
                                .is_some_and(|owner| owner.machine)
                            {
                                return Ok((200, OperationOutcome::Project { project: p }));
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
                                },
                            );
                            p.revision = crate::scoped_contracts::Epoch(
                                c.revision.0.checked_add(1).ok_or("CAPACITY_EXCEEDED")?,
                            );
                            (201, OperationOutcome::Project { project: p })
                        }
                    };
                    c.revision.0 = c.revision.0.checked_add(1).ok_or("CAPACITY_EXCEEDED")?;
                    c.transaction = Some(service.journal.catalog_receipt(
                        &device,
                        &request,
                        code,
                        outcome.clone(),
                    )?);
                    #[cfg(test)]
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
                    #[cfg(test)]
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
                #[cfg(test)]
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
mod project_probe_tests {
    use super::*;

    fn run_git_test(dir: &std::path::Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    #[test]
    fn resolve_rev_parse_paths_resolves_relative_and_absolute_outputs() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let git_dir = repo.join(".git");
        let wt_git_dir = git_dir.join("worktrees").join("wt-feature");
        let nested = repo.join("nested");
        let wt = tmp.path().join("wt-feature");
        std::fs::create_dir_all(&wt_git_dir).unwrap();
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir_all(&wt).unwrap();

        let repo_canon = std::fs::canonicalize(&repo).unwrap();
        let git_dir_canon = std::fs::canonicalize(&git_dir).unwrap();
        let wt_git_dir_canon = std::fs::canonicalize(&wt_git_dir).unwrap();
        let nested_canon = std::fs::canonicalize(&nested).unwrap();
        let wt_canon = std::fs::canonicalize(&wt).unwrap();
        let expected_common = git_dir_canon.to_string_lossy().into_owned();

        // Main repo: git < 2.31 emits relative `.git` for --git-dir and --git-common-dir.
        let main_out = format!("{}\n.git\n.git", repo_canon.display());
        assert_eq!(
            resolve_rev_parse_paths(&repo_canon, &main_out),
            Some((
                repo_canon.clone(),
                git_dir_canon.clone(),
                expected_common.clone(),
            ))
        );

        // Subdirectory: relative `../.git` resolves back to the repo's canonical `.git`.
        let nested_out = format!("{}\n../.git\n../.git", repo_canon.display());
        let (top, resolved_gd, resolved_cd) =
            resolve_rev_parse_paths(&nested_canon, &nested_out).unwrap();
        assert_eq!(top, repo_canon);
        assert_ne!(top, nested_canon);
        assert_eq!(resolved_gd, git_dir_canon);
        assert_eq!(resolved_cd, expected_common);

        // Linked worktree: relative and absolute paths resolve identically.
        let wt_rel = format!(
            "{}\n../repo/.git/worktrees/wt-feature\n../repo/.git",
            wt_canon.display()
        );
        let wt_abs = format!(
            "{}\n{}\n{}",
            wt_canon.display(),
            wt_git_dir_canon.display(),
            git_dir_canon.display()
        );
        let expected_wt = Some((wt_canon.clone(), wt_git_dir_canon, expected_common));
        assert_eq!(resolve_rev_parse_paths(&wt_canon, &wt_rel), expected_wt);
        assert_eq!(resolve_rev_parse_paths(&wt_canon, &wt_abs), expected_wt);

        // Malformed or incomplete outputs return None so the fallback path handles them.
        assert_eq!(resolve_rev_parse_paths(&repo_canon, "only-one-line"), None);
        assert_eq!(resolve_rev_parse_paths(&repo_canon, "a\nb\nc\nd"), None);
        assert_eq!(resolve_rev_parse_paths(&repo_canon, "a\n\nc"), None);
    }

    #[test]
    fn parse_remote_origin_url_handles_common_and_fallback_configs() {
        assert_eq!(
            parse_remote_origin_url(
                "[core]\n\trepositoryformatversion = 0\n[remote \"origin\"]\n\turl = https://github.com/org/repo.git\n\tfetch = +refs/heads/*:refs/remotes/origin/*\n"
            ),
            Some(Some("https://github.com/org/repo.git".to_owned()))
        );
        assert_eq!(
            parse_remote_origin_url("[core]\n\tbare = false\n[remote \"upstream\"]\n\turl = https://example.com/u.git\n"),
            Some(None)
        );
        assert_eq!(
            parse_remote_origin_url("[include]\n\tpath = extra.gitconfig\n[remote \"origin\"]\n\turl = https://example.com/r.git\n"),
            None
        );
        assert_eq!(
            parse_remote_origin_url("[extensions]\n\tworktreeConfig = true\n[remote \"origin\"]\n\turl = https://example.com/r.git\n"),
            None
        );
        assert_eq!(
            parse_remote_origin_url("[remote \"origin\"]\n\turl = \"https://example.com/r.git\"\n"),
            None
        );
        assert_eq!(
            parse_remote_origin_url(
                "[remote \"origin\"]\n\turl = https://a.test/1.git\n\turl = https://a.test/2.git\n"
            ),
            None
        );
        assert_eq!(
            parse_remote_origin_url("[remote.origin]\n\turl = https://example.com/r.git\n"),
            None
        );
    }

    #[test]
    fn registration_project_handles_unborn_committed_detached_worktree_and_plain() {
        let tmp = tempfile::tempdir().unwrap();
        let plain = tmp.path().join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        let plain_canon = std::fs::canonicalize(&plain).unwrap();
        let plain_proj = registration_project("plain", &plain_canon).unwrap();
        assert_eq!(plain_proj.availability, Availability::Ready);
        assert!(plain_proj.git_root.is_none());
        assert!(plain_proj.git_common_dir.is_none());

        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let repo_canon = std::fs::canonicalize(&repo).unwrap();
        run_git_test(&repo_canon, &["init", "-b", "main"]);

        // Unborn repo: branch is known, head is None.
        let unborn = registration_project("repo", &repo_canon).unwrap();
        assert_eq!(unborn.availability, Availability::Ready);
        assert_eq!(unborn.git_branch.as_deref(), Some("main"));
        assert!(unborn.git_head.is_none());
        assert!(unborn.git_common_dir.is_some());
        assert!(unborn.git_remote.is_none());

        // Commit + origin remote with credentials to strip.
        std::fs::write(repo_canon.join("README.md"), "hello\n").unwrap();
        run_git_test(&repo_canon, &["add", "README.md"]);
        run_git_test(
            &repo_canon,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-m",
                "init",
            ],
        );
        let head_sha = run_git_test(&repo_canon, &["rev-parse", "HEAD"]);
        run_git_test(
            &repo_canon,
            &[
                "remote",
                "add",
                "origin",
                "https://user:secret@example.com/org/repo.git?token=1#frag",
            ],
        );

        let committed = registration_project("repo", &repo_canon).unwrap();
        assert_eq!(committed.availability, Availability::Ready);
        assert_eq!(committed.git_branch.as_deref(), Some("main"));
        assert_eq!(committed.git_head.as_deref(), Some(head_sha.as_str()));
        assert_eq!(
            committed.git_remote.as_deref(),
            Some("https://example.com/org/repo.git")
        );

        // Subdirectory of git repo is Invalid.
        let subdir = repo_canon.join("nested");
        std::fs::create_dir_all(&subdir).unwrap();
        let subdir_canon = std::fs::canonicalize(&subdir).unwrap();
        let nested = registration_project("nested", &subdir_canon).unwrap();
        assert_eq!(nested.availability, Availability::Invalid);

        // Linked worktree shares git_common_dir and remote, tracks its own branch.
        let wt = tmp.path().join("wt-feature");
        run_git_test(
            &repo_canon,
            &["worktree", "add", "-b", "feat/probe", wt.to_str().unwrap()],
        );
        let wt_canon = std::fs::canonicalize(&wt).unwrap();
        let wt_proj = registration_project("wt", &wt_canon).unwrap();
        assert_eq!(wt_proj.availability, Availability::Ready);
        assert_eq!(wt_proj.git_common_dir, committed.git_common_dir);
        assert_eq!(wt_proj.git_branch.as_deref(), Some("feat/probe"));
        assert_eq!(wt_proj.git_head.as_deref(), Some(head_sha.as_str()));
        assert_eq!(
            wt_proj.git_remote.as_deref(),
            Some("https://example.com/org/repo.git")
        );

        // Detached HEAD: branch is None, head is still the commit OID.
        run_git_test(&wt_canon, &["checkout", "--detach", "HEAD"]);
        let detached = registration_project("wt", &wt_canon).unwrap();
        assert_eq!(detached.availability, Availability::Ready);
        assert!(detached.git_branch.is_none());
        assert_eq!(detached.git_head.as_deref(), Some(head_sha.as_str()));
    }

    #[tokio::test]
    async fn list_scoped_auto_prefers_desktop_local_snapshot_when_present() {
        let root = tempfile::tempdir().unwrap();
        let all_dir = root.path().join("all-project");
        let desktop_dir = root.path().join("desktop-project");
        std::fs::create_dir_all(&all_dir).unwrap();
        std::fs::create_dir_all(&desktop_dir).unwrap();
        let desktop_canon = std::fs::canonicalize(&desktop_dir).unwrap();

        let server = crate::daemon::server::DaemonServer::new_with_paths(
            Some(root.path().join("data/config")),
            Some(root.path().join("data/auth")),
        );
        let state = server.remote_state().clone();
        let pin = state
            .auth_manager
            .create_scoped_pairing_code(DevicePermission::Control, DeviceAccessScope::Machine)
            .unwrap();
        let (token, _) = state
            .auth_manager
            .exchange_pairing_code(&pin, "auto scope")
            .unwrap();
        let service = state.machine_services.as_ref().unwrap().workspaces.clone();
        service
            .register("all-ws", all_dir.to_str().unwrap())
            .unwrap();

        let mut headers = HeaderMap::new();
        headers.insert("authorization", format!("Bearer {token}").parse().unwrap());
        let auto_query = || {
            axum::extract::Query(
                serde_json::from_value::<ProjectQuery>(serde_json::json!({"scope": "auto"}))
                    .unwrap(),
            )
        };

        // Without a desktop-local snapshot, scope=auto returns all projects with snapshot flag false.
        let resp = list_scoped(State(state.clone()), auto_query(), headers.clone()).await;
        assert_eq!(resp.status().as_u16(), 200);
        let without_snapshot: Projects =
            serde_json::from_slice(&axum::body::to_bytes(resp.into_body(), 65536).await.unwrap())
                .unwrap();
        assert!(!without_snapshot.desktop_local_snapshot_exists);
        assert_eq!(without_snapshot.completeness, Completeness::Complete);
        assert_eq!(
            without_snapshot
                .projects
                .iter()
                .map(|p| p.workspace_id.as_str())
                .collect::<Vec<_>>(),
            vec!["all-ws"]
        );

        // Once a desktop-local snapshot exists, scope=auto returns desktopLocal directly.
        service
            .sync_desktop_local_projects(vec![
                super::super::workspace_catalog::DesktopLocalProject {
                    workspace_id: "desk-ws".into(),
                    repo_root: desktop_canon,
                },
            ])
            .unwrap();
        let resp = list_scoped(State(state.clone()), auto_query(), headers.clone()).await;
        assert_eq!(resp.status().as_u16(), 200);
        let with_snapshot: Projects =
            serde_json::from_slice(&axum::body::to_bytes(resp.into_body(), 65536).await.unwrap())
                .unwrap();
        assert!(with_snapshot.desktop_local_snapshot_exists);
        assert_eq!(with_snapshot.completeness, Completeness::Complete);
        assert_eq!(
            with_snapshot
                .projects
                .iter()
                .map(|p| p.workspace_id.as_str())
                .collect::<Vec<_>>(),
            vec!["desk-ws"]
        );

        // Unknown scope values remain rejected with 400.
        let bad_query = axum::extract::Query(
            serde_json::from_value::<ProjectQuery>(serde_json::json!({"scope": "bogus"})).unwrap(),
        );
        let resp = list_scoped(State(state.clone()), bad_query, headers).await;
        assert_eq!(resp.status().as_u16(), 400);
    }
}
