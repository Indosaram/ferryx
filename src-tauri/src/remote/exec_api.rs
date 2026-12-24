//! Authenticated non-interactive command execution stream over the remote gateway.
//!
//! `GET /api/v1/exec/stream` upgrades over the paired E2E Noise tunnel (or direct
//! adapter), validates `Machine` + `Control` + active revocation, spawns one child
//! process with piped stdin/stdout/stderr (no PTY), streams binary stdout/stderr
//! chunks back to the caller, and finishes with an `exit` JSON frame carrying the
//! real exit status.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use axum::extract::ws::{Message, WebSocket};
use axum::extract::{Query, State, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

use super::auth::{DeviceAccessScope, DevicePermission};
use super::state::RemoteGatewayState;
pub use ferryx_daemon_client::remote::exec_api::{EXEC_CAPABILITY, EXEC_SOCKET_TARGET};

pub const EXEC_CHUNK_MAX_BYTES: usize = 32 * 1024;
pub const EXEC_FRAME_STDIN: u8 = 0x01;
pub const EXEC_FRAME_STDOUT: u8 = 0x01;
pub const EXEC_FRAME_STDERR: u8 = 0x02;

#[derive(Debug, Deserialize)]
pub(super) struct ExecSocketQuery {
    #[serde(default)]
    ticket: Option<String>,
    #[serde(default)]
    token: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecStartRequest {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub close_stdin: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ExecClientControl {
    StdinEof,
    Signal { signal: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ExecServerControl {
    #[serde(rename_all = "camelCase")]
    Exit {
        exit_code: Option<i32>,
        signal: Option<i32>,
    },
    /// Before the child spawns, an error ends the stream. After it, a rejected control frame
    /// is reported this way while the job keeps running; only `Exit` (or a closed stream)
    /// ends it then.
    #[serde(rename_all = "camelCase")]
    Error { code: String, message: String },
}

pub(super) async fn ws_exec_handler(
    ws: WebSocketUpgrade,
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    Query(query): Query<ExecSocketQuery>,
) -> Result<Response, (StatusCode, String)> {
    let device = super::server::machine_socket_device(
        &state,
        &headers,
        query.ticket.as_deref(),
        query.token.as_deref(),
        EXEC_SOCKET_TARGET,
    )
    .await?;
    if device.access_scope != DeviceAccessScope::Machine
        || device.permission != DevicePermission::Control
    {
        return Err((StatusCode::FORBIDDEN, "MACHINE_ACCESS_REQUIRED".into()));
    }
    let Some(machine) = state.machine_services.as_ref().map(Arc::clone) else {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "MACHINE_SERVICES_UNAVAILABLE".into(),
        ));
    };
    let mut revocation = state
        .auth_manager
        .device_revocation(&device.id)
        .map_err(|_| (StatusCode::UNAUTHORIZED, "Invalid or revoked token".into()))?;

    Ok(ws.on_upgrade(move |socket| async move {
        tokio::select! {
            biased;
            _ = revocation.wait_for(|revoked| *revoked) => {},
            _ = serve_exec(socket, machine) => {},
        }
    }))
}

async fn send_server_control(tx: &mpsc::Sender<Message>, msg: ExecServerControl) {
    if let Ok(json) = serde_json::to_string(&msg) {
        let _ = tx.send(Message::Text(json.into())).await;
    }
}

fn resolve_exec_cwd(
    machine: &crate::daemon::MachineServices,
    workspace_id: Option<&str>,
    cwd: Option<&str>,
) -> Result<PathBuf, (&'static str, String)> {
    let root = if let Some(ws_id) = workspace_id.map(str::trim).filter(|s| !s.is_empty()) {
        match machine.workspaces.worktree_manager(ws_id, false) {
            Ok(manager) => Some(manager.repo_root().to_path_buf()),
            Err(_) => {
                return Err((
                    "NOT_FOUND",
                    format!("Workspace '{ws_id}' is not registered"),
                ))
            }
        }
    } else {
        None
    };

    let candidate = match (root, cwd.map(str::trim).filter(|s| !s.is_empty())) {
        (Some(base), Some(rel_or_abs)) => {
            let p = PathBuf::from(rel_or_abs);
            let joined = if p.is_absolute() { p } else { base.join(p) };
            let canonical_base = std::fs::canonicalize(&base).map_err(|e| {
                (
                    "INVALID_PATH",
                    format!("Cannot resolve workspace root: {e}"),
                )
            })?;
            let canonical = std::fs::canonicalize(&joined)
                .map_err(|e| ("INVALID_PATH", format!("Cannot resolve cwd: {e}")))?;
            if !canonical.starts_with(&canonical_base) {
                return Err((
                    "INVALID_PATH",
                    "CWD escapes registered workspace root".into(),
                ));
            }
            Ok(canonical)
        }
        (Some(base), None) => std::fs::canonicalize(&base).map_err(|e| {
            (
                "INVALID_PATH",
                format!("Cannot resolve workspace root: {e}"),
            )
        }),
        (None, Some(dir)) => {
            // A relative cwd would resolve against the daemon's own working directory.
            if !Path::new(dir).is_absolute() {
                return Err((
                    "INVALID_PATH",
                    "A relative cwd needs a workspace; pass an absolute path".into(),
                ));
            }
            std::fs::canonicalize(dir)
                .map_err(|e| ("INVALID_PATH", format!("Cannot resolve cwd: {e}")))
        }
        (None, None) => Ok(default_home_or_tmp()),
    }?;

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

/// How long the server waits for the client's start frame before giving up on the request.
const EXEC_START_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
/// How long stdout/stderr may stay silent once the direct child has exited. The window restarts
/// with every read, and time spent handing read output to a slow client never counts, so
/// output already read is always delivered. A background descendant that holds the pipes open
/// without writing for this long is tied to this request and dies with it, so it can never
/// hold back the `exit` frame.
const EXEC_OUTPUT_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
/// Stdin chunks queued for the child before the socket reader waits on the stdin writer.
const EXEC_STDIN_QUEUE: usize = 16;

#[cfg(windows)]
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// The signals a client may ask for, by name with or without the `SIG` prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExecSignal {
    Int,
    Term,
    Kill,
    Hup,
    Quit,
}

impl ExecSignal {
    fn parse(name: &str) -> Option<Self> {
        let upper = name.trim().to_ascii_uppercase();
        match upper.strip_prefix("SIG").unwrap_or(&upper) {
            "INT" => Some(Self::Int),
            "TERM" => Some(Self::Term),
            "KILL" => Some(Self::Kill),
            "HUP" => Some(Self::Hup),
            "QUIT" => Some(Self::Quit),
            _ => None,
        }
    }

    #[cfg(unix)]
    fn raw(self) -> libc::c_int {
        match self {
            Self::Int => libc::SIGINT,
            Self::Term => libc::SIGTERM,
            Self::Kill => libc::SIGKILL,
            Self::Hup => libc::SIGHUP,
            Self::Quit => libc::SIGQUIT,
        }
    }
}

/// Sends `signal` to the process group `process_group(0)` gave the exec child.
#[cfg(unix)]
fn signal_process_group(pid: u32, signal: libc::c_int) -> bool {
    // SAFETY: kill(2) takes plain integers.
    unsafe { libc::kill(-(pid as libc::pid_t), signal) == 0 }
}

/// `taskkill /T` walks the tree by parent pid, so it must run while the direct child is
/// still alive.
#[cfg(windows)]
fn taskkill_tree(pid: u32) -> std::process::Command {
    use std::os::windows::process::CommandExt;
    let mut cmd = std::process::Command::new("taskkill");
    cmd.args(["/T", "/F", "/PID", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW);
    cmd
}

/// Kills the exec child's whole process tree when the request ends without the child
/// exiting on its own (socket closed, task dropped), so descendants cannot outlive it.
struct ProcessTreeGuard(Option<u32>);

impl ProcessTreeGuard {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for ProcessTreeGuard {
    fn drop(&mut self) {
        let Some(pid) = self.0.take() else {
            return;
        };
        #[cfg(unix)]
        signal_process_group(pid, libc::SIGKILL);
        #[cfg(windows)]
        {
            // Not awaited: this runs while the request future is dropped. The child is spawned
            // without `kill_on_drop` on Windows, so its tree is still intact when taskkill
            // walks it.
            let mut cmd = taskkill_tree(pid);
            std::thread::spawn(move || {
                let _ = cmd.status();
            });
        }
        #[cfg(not(any(unix, windows)))]
        let _ = pid;
    }
}

/// Kills the child and every descendant it started, then reaps the child.
async fn kill_process_tree(child: &mut tokio::process::Child, pid: Option<u32>) {
    if let Some(pid) = pid {
        #[cfg(unix)]
        signal_process_group(pid, libc::SIGKILL);
        #[cfg(windows)]
        {
            let _ = tokio::process::Command::from(taskkill_tree(pid))
                .status()
                .await;
        }
        #[cfg(not(any(unix, windows)))]
        let _ = pid;
    }
    let _ = child.kill().await;
}

async fn send_child_signal(
    child: &mut tokio::process::Child,
    pid: Option<u32>,
    signal: ExecSignal,
) {
    #[cfg(unix)]
    if let Some(pid) = pid {
        // Target the child's dedicated process group first so grandchildren spawned via
        // `sh -c` or build tools do not survive as orphans holding stdout/stderr pipes.
        if !signal_process_group(pid, signal.raw()) {
            // SAFETY: kill(2) takes plain integers.
            unsafe {
                libc::kill(pid as libc::pid_t, signal.raw());
            }
        }
        return;
    }
    // Without POSIX signals every supported signal ends the whole tree.
    let _ = signal;
    kill_process_tree(child, pid).await;
}

#[cfg(unix)]
fn exit_signal(status: &std::process::ExitStatus) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt;
    status.signal()
}

#[cfg(not(unix))]
fn exit_signal(_status: &std::process::ExitStatus) -> Option<i32> {
    None
}

/// Sends a terminal error frame and closes the socket.
async fn reject(
    out_tx: mpsc::Sender<Message>,
    writer_task: tokio::task::JoinHandle<()>,
    code: &str,
    message: String,
) {
    send_server_control(
        &out_tx,
        ExecServerControl::Error {
            code: code.into(),
            message,
        },
    )
    .await;
    drop(out_tx);
    let _ = writer_task.await;
}

/// Forwards one output pipe as tagged frames. Until `exited` turns true a read may wait as long
/// as it likes; after that each read may wait at most `EXEC_OUTPUT_DRAIN_TIMEOUT`. Returns true
/// when the pipe reached EOF (or the job went away) and false when it stayed silent past that
/// window, meaning a descendant still holds it open.
fn spawn_output_reader<P>(
    mut pipe: P,
    tag: u8,
    tx: &mpsc::Sender<Message>,
    exited: &tokio::sync::watch::Receiver<bool>,
) -> tokio::task::JoinHandle<bool>
where
    P: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    let tx = tx.clone();
    let mut exited = exited.clone();
    ferryx_foundation::task::spawn(async move {
        let mut buf = vec![0u8; EXEC_CHUNK_MAX_BYTES];
        let mut draining = *exited.borrow();
        loop {
            let read = if draining {
                match tokio::time::timeout(EXEC_OUTPUT_DRAIN_TIMEOUT, pipe.read(&mut buf)).await {
                    Ok(read) => read,
                    Err(_) => return false,
                }
            } else {
                tokio::select! {
                    read = pipe.read(&mut buf) => read,
                    // Either way the child is gone: from here on reads are bounded.
                    _ = exited.changed() => {
                        draining = true;
                        continue;
                    }
                }
            };
            match read {
                Ok(0) | Err(_) => return true,
                Ok(n) => {
                    let mut frame = Vec::with_capacity(n + 1);
                    frame.push(tag);
                    frame.extend_from_slice(&buf[..n]);
                    // Unbounded on purpose: this is backpressure from the client, not a silent
                    // pipe, and the bytes are already out of the pipe.
                    if tx.send(Message::Binary(frame.into())).await.is_err() {
                        return true;
                    }
                }
            }
        }
    })
}

/// Writes stdin chunks off the socket loop so a child that stops reading stdin cannot stall
/// signals or exit detection. Dropping every sender closes the child's stdin after the queued
/// chunks, which is how `StdinEof` keeps its order behind the data before it.
fn spawn_stdin_writer(
    mut pipe: tokio::process::ChildStdin,
) -> (mpsc::Sender<Vec<u8>>, tokio::task::JoinHandle<()>) {
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(EXEC_STDIN_QUEUE);
    let task = ferryx_foundation::task::spawn(async move {
        while let Some(chunk) = rx.recv().await {
            if pipe.write_all(&chunk).await.is_err() {
                break;
            }
        }
    });
    (tx, task)
}

async fn serve_exec(socket: WebSocket, machine: Arc<crate::daemon::MachineServices>) {
    let (mut ws_tx, mut ws_rx) = socket.split();
    let (out_tx, mut out_rx) = mpsc::channel::<Message>(64);

    let writer_task = ferryx_foundation::task::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            if ws_tx.send(msg).await.is_err() {
                break;
            }
        }
        let _ = ws_tx.send(Message::Close(None)).await;
    });

    let start_req = match tokio::time::timeout(EXEC_START_TIMEOUT, ws_rx.next()).await {
        Ok(Some(Ok(Message::Text(text)))) => {
            match serde_json::from_str::<ExecStartRequest>(&text) {
                Ok(req) => req,
                Err(err) => {
                    let message = format!("Malformed exec request: {err}");
                    return reject(out_tx, writer_task, "INVALID_REQUEST", message).await;
                }
            }
        }
        Ok(_) => {
            let message = "Expected JSON exec start frame".into();
            return reject(out_tx, writer_task, "INVALID_REQUEST", message).await;
        }
        Err(_) => {
            let message = "Timed out waiting for the exec start frame".into();
            return reject(out_tx, writer_task, "TIMEOUT", message).await;
        }
    };

    if start_req.command.trim().is_empty() {
        let message = "Exec command cannot be empty".into();
        return reject(out_tx, writer_task, "INVALID_REQUEST", message).await;
    }

    let cwd_res = {
        let machine = Arc::clone(&machine);
        let ws = start_req.workspace_id.clone();
        let cwd = start_req.cwd.clone();
        ferryx_foundation::blocking::run_blocking(move || {
            Ok(resolve_exec_cwd(&machine, ws.as_deref(), cwd.as_deref()))
        })
        .await
    };
    let cwd = match cwd_res {
        Ok(Ok(path)) => path,
        Ok(Err((code, message))) => return reject(out_tx, writer_task, code, message).await,
        Err(err) => {
            let message = format!("Failed to resolve cwd: {err}");
            return reject(out_tx, writer_task, "INTERNAL", message).await;
        }
    };

    let mut cmd = tokio::process::Command::new(&start_req.command);
    cmd.args(&start_req.args)
        .current_dir(&cwd)
        .envs(&start_req.env)
        .stdin(if start_req.close_stdin {
            Stdio::null()
        } else {
            Stdio::piped()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // On Windows `ProcessTreeGuard` needs the child alive to find its descendants, so
        // the guard, not `kill_on_drop`, ends it there.
        .kill_on_drop(cfg!(not(windows)));
    #[cfg(unix)]
    cmd.process_group(0);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            let message = format!("Failed to spawn '{}': {err}", start_req.command);
            return reject(out_tx, writer_task, "SPAWN_FAILED", message).await;
        }
    };
    let pid = child.id();
    let mut tree_guard = ProcessTreeGuard(pid);

    let (mut stdin_tx, stdin_task) = match child.stdin.take() {
        Some(pipe) => {
            let (tx, task) = spawn_stdin_writer(pipe);
            (Some(tx), Some(task))
        }
        None => (None, None),
    };
    let (exited_tx, exited_rx) = tokio::sync::watch::channel(false);
    let mut stdout_task = child
        .stdout
        .take()
        .map(|pipe| spawn_output_reader(pipe, EXEC_FRAME_STDOUT, &out_tx, &exited_rx));
    let mut stderr_task = child
        .stderr
        .take()
        .map(|pipe| spawn_output_reader(pipe, EXEC_FRAME_STDERR, &out_tx, &exited_rx));
    drop(exited_rx);

    let exit_status = loop {
        tokio::select! {
            status = child.wait() => break status,
            incoming = ws_rx.next() => match incoming {
                Some(Ok(Message::Binary(bytes))) => {
                    let Some((&tag, body)) = bytes.split_first() else {
                        continue;
                    };
                    if tag != EXEC_FRAME_STDIN {
                        let error = ExecServerControl::Error {
                            code: "INVALID_REQUEST".into(),
                            message: format!("Unknown exec frame tag {tag:#04x}"),
                        };
                        send_server_control(&out_tx, error).await;
                        continue;
                    }
                    let Some(tx) = stdin_tx.as_ref().filter(|_| !body.is_empty()) else {
                        continue;
                    };
                    let chunk = body.to_vec();
                    let stdin_closed = tokio::select! {
                        sent = tx.send(chunk) => sent.is_err(),
                        status = child.wait() => break status,
                    };
                    if stdin_closed {
                        stdin_tx = None;
                    }
                }
                Some(Ok(Message::Text(text))) => {
                    match serde_json::from_str::<ExecClientControl>(&text) {
                        Ok(ExecClientControl::StdinEof) => stdin_tx = None,
                        Ok(ExecClientControl::Signal { signal }) => {
                            match ExecSignal::parse(&signal) {
                                Some(sig) => send_child_signal(&mut child, pid, sig).await,
                                None => {
                                    let error = ExecServerControl::Error {
                                        code: "INVALID_SIGNAL".into(),
                                        message: format!("Unsupported signal '{signal}'"),
                                    };
                                    send_server_control(&out_tx, error).await;
                                }
                            }
                        }
                        Err(err) => {
                            let error = ExecServerControl::Error {
                                code: "INVALID_REQUEST".into(),
                                message: format!("Malformed exec control frame: {err}"),
                            };
                            send_server_control(&out_tx, error).await;
                        }
                    }
                }
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => {
                    kill_process_tree(&mut child, pid).await;
                    tree_guard.disarm();
                    for task in [stdout_task, stderr_task].iter().flatten() {
                        task.abort();
                    }
                    if let Some(task) = stdin_task {
                        task.abort();
                    }
                    drop(out_tx);
                    let _ = writer_task.await;
                    return;
                }
                Some(Ok(_)) => {}
            },
        }
    };

    drop(stdin_tx);
    // The readers now end once their pipe is closed or silent for the drain window; neither
    // the exit nor a slow client cuts off output a reader has already taken from its pipe.
    exited_tx.send_replace(true);
    let mut drained = true;
    for task in [stdout_task.as_mut(), stderr_task.as_mut()]
        .into_iter()
        .flatten()
    {
        drained &= task.await.unwrap_or(true);
    }
    // Once the pipes are closed, whatever the command left running was detached on purpose
    // (`nohup x >/dev/null &`) and survives. A descendant still holding them belongs to this
    // request and dies with it; only a unix process group outlives its leader, so elsewhere
    // the exited child's pid is never reused as a kill target.
    if drained || cfg!(not(unix)) {
        tree_guard.disarm();
    }
    drop(tree_guard);
    if let Some(task) = stdin_task {
        task.abort();
    }

    match exit_status {
        Ok(status) => {
            send_server_control(
                &out_tx,
                ExecServerControl::Exit {
                    exit_code: status.code(),
                    signal: exit_signal(&status),
                },
            )
            .await;
        }
        Err(err) => {
            send_server_control(
                &out_tx,
                ExecServerControl::Error {
                    code: "INTERNAL".into(),
                    message: format!("Failed to wait on child process: {err}"),
                },
            )
            .await;
        }
    }

    drop(out_tx);
    let _ = writer_task.await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::server::machine_input_fixture::{Fixture, DEADLINE};
    use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Error as WsError};
    use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

    #[tokio::test]
    async fn exec_stream_requires_machine_control_and_streams_stdout_stderr_stdin_exit() {
        let fixture = Fixture::new().await;
        let mirror_pin = fixture
            .state
            .auth_manager
            .create_scoped_pairing_code(DevicePermission::Control, DeviceAccessScope::Mirror)
            .unwrap();
        let (mirror_token, _) = fixture
            .state
            .auth_manager
            .exchange_pairing_code(&mirror_pin, "mirror")
            .unwrap();
        let mut req = format!(
            "{}{}",
            fixture.base.replace("http:", "ws:"),
            EXEC_SOCKET_TARGET
        )
        .into_client_request()
        .unwrap();
        req.headers_mut().insert(
            "authorization",
            format!("Bearer {mirror_token}").parse().unwrap(),
        );
        let Err(WsError::Http(resp)) =
            tokio::time::timeout(DEADLINE, tokio_tungstenite::connect_async(req))
                .await
                .unwrap()
        else {
            panic!("mirror scope must be refused");
        };
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        #[cfg(unix)]
        {
            let mut req = format!(
                "{}{}",
                fixture.base.replace("http:", "ws:"),
                EXEC_SOCKET_TARGET
            )
            .into_client_request()
            .unwrap();
            req.headers_mut().insert(
                "authorization",
                format!("Bearer {}", fixture.token).parse().unwrap(),
            );
            let (mut ws, _) = tokio::time::timeout(DEADLINE, tokio_tungstenite::connect_async(req))
                .await
                .unwrap()
                .unwrap();
            let start = ExecStartRequest {
                command: "/bin/sh".into(),
                args: vec![
                    "-c".into(),
                    "cat; echo out_line; echo err_line >&2; exit 7".into(),
                ],
                cwd: None,
                workspace_id: None,
                env: BTreeMap::new(),
                close_stdin: false,
            };
            ws.send(tokio_tungstenite::tungstenite::Message::Text(
                serde_json::to_string(&start).unwrap().into(),
            ))
            .await
            .unwrap();
            let mut stdin_frame = vec![EXEC_FRAME_STDIN];
            stdin_frame.extend_from_slice(b"in_line\n");
            ws.send(tokio_tungstenite::tungstenite::Message::Binary(
                stdin_frame.into(),
            ))
            .await
            .unwrap();
            ws.send(tokio_tungstenite::tungstenite::Message::Text(
                serde_json::to_string(&ExecClientControl::StdinEof)
                    .unwrap()
                    .into(),
            ))
            .await
            .unwrap();

            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let mut exit = None;
            while let Some(frame) = tokio::time::timeout(DEADLINE, ws.next()).await.unwrap() {
                match frame.unwrap() {
                    tokio_tungstenite::tungstenite::Message::Binary(bytes) => {
                        if let Some((&ch, body)) = bytes.split_first() {
                            if ch == EXEC_FRAME_STDOUT {
                                stdout.extend_from_slice(body);
                            } else if ch == EXEC_FRAME_STDERR {
                                stderr.extend_from_slice(body);
                            }
                        }
                    }
                    tokio_tungstenite::tungstenite::Message::Text(txt) => {
                        let ctrl: ExecServerControl = serde_json::from_str(&txt).unwrap();
                        if let ExecServerControl::Exit { exit_code, .. } = ctrl {
                            exit = exit_code;
                            break;
                        }
                    }
                    tokio_tungstenite::tungstenite::Message::Close(_) => break,
                    _ => {}
                }
            }
            assert_eq!(String::from_utf8_lossy(&stdout), "in_line\nout_line\n");
            assert_eq!(String::from_utf8_lossy(&stderr), "err_line\n");
            assert_eq!(exit, Some(7));
        }

        fixture.cleanup().await;
    }

    /// Covers the whole drain window plus a loaded CI host; per-frame waits use it too.
    const EXEC_TEST_DEADLINE: std::time::Duration = std::time::Duration::from_secs(15);

    fn frame_body(message: Option<Message>) -> Vec<u8> {
        match message {
            Some(Message::Binary(bytes)) => bytes[1..].to_vec(),
            other => panic!("expected an output frame, got {other:?}"),
        }
    }

    /// Output a reader has taken from its pipe is delivered however long the client takes to
    /// accept it; only a pipe that stays silent past the drain window after the exit ends the
    /// reader, and before the exit no window applies at all.
    #[tokio::test(start_paused = true)]
    async fn output_reader_delivers_what_it_read_and_ends_only_on_pipe_silence() {
        use tokio::io::AsyncWriteExt;

        let (mut writer, pipe) = tokio::io::duplex(64);
        let (tx, mut rx) = mpsc::channel(1);
        let (exited_tx, exited_rx) = tokio::sync::watch::channel(false);
        // The client is not reading: the queue is already full.
        tx.send(Message::Binary(vec![EXEC_FRAME_STDOUT, b'a'].into()))
            .await
            .unwrap();
        let reader = spawn_output_reader(pipe, EXEC_FRAME_STDOUT, &tx, &exited_rx);

        // Before the exit a silent pipe is fine.
        tokio::time::advance(EXEC_OUTPUT_DRAIN_TIMEOUT * 3).await;
        writer.write_all(b"b").await.unwrap();
        exited_tx.send_replace(true);
        // The reader holds `b` while the queue stays full far past the drain window.
        tokio::time::advance(EXEC_OUTPUT_DRAIN_TIMEOUT * 3).await;
        assert!(!reader.is_finished());

        assert_eq!(frame_body(rx.recv().await), b"a");
        assert_eq!(frame_body(rx.recv().await), b"b");
        // The writer end stays open but silent, like a grandchild holding the pipe.
        assert!(!reader.await.unwrap(), "a silent pipe ends the reader");
        drop(writer);
    }

    #[tokio::test]
    async fn output_reader_reports_a_closed_pipe_as_drained() {
        let (writer, pipe) = tokio::io::duplex(64);
        let (tx, _rx) = mpsc::channel(1);
        let (_exited_tx, exited_rx) = tokio::sync::watch::channel(true);
        drop(writer);
        let reader = spawn_output_reader(pipe, EXEC_FRAME_STDOUT, &tx, &exited_rx);
        assert!(reader.await.unwrap());
    }

    type ExecTestSocket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

    async fn connect_exec(fixture: &Fixture) -> ExecTestSocket {
        let mut req = format!(
            "{}{}",
            fixture.base.replace("http:", "ws:"),
            EXEC_SOCKET_TARGET
        )
        .into_client_request()
        .unwrap();
        req.headers_mut().insert(
            "authorization",
            format!("Bearer {}", fixture.token).parse().unwrap(),
        );
        tokio::time::timeout(DEADLINE, tokio_tungstenite::connect_async(req))
            .await
            .unwrap()
            .unwrap()
            .0
    }

    async fn send_text(ws: &mut ExecTestSocket, text: String) {
        ws.send(tokio_tungstenite::tungstenite::Message::Text(text.into()))
            .await
            .unwrap();
    }

    /// Reads frames until the next control frame, collecting stdout on the way.
    async fn next_control(ws: &mut ExecTestSocket, stdout: &mut Vec<u8>) -> ExecServerControl {
        loop {
            let frame = tokio::time::timeout(EXEC_TEST_DEADLINE, ws.next())
                .await
                .expect("exec frame within the deadline")
                .expect("exec stream still open")
                .unwrap();
            match frame {
                tokio_tungstenite::tungstenite::Message::Binary(bytes) => {
                    if let Some((&EXEC_FRAME_STDOUT, body)) = bytes.split_first() {
                        stdout.extend_from_slice(body);
                    }
                }
                tokio_tungstenite::tungstenite::Message::Text(text) => {
                    return serde_json::from_str(&text).unwrap();
                }
                other => panic!("unexpected exec frame {other:?}"),
            }
        }
    }

    fn start_frame(command: &str, args: &[&str], cwd: Option<&str>, close_stdin: bool) -> String {
        serde_json::to_string(&ExecStartRequest {
            command: command.into(),
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            cwd: cwd.map(str::to_owned),
            workspace_id: None,
            env: BTreeMap::new(),
            close_stdin,
        })
        .unwrap()
    }

    #[tokio::test]
    async fn relative_cwd_without_workspace_is_rejected() {
        let fixture = Fixture::new().await;
        let mut ws = connect_exec(&fixture).await;
        send_text(
            &mut ws,
            start_frame("true", &[], Some("relative/dir"), true),
        )
        .await;
        let control = next_control(&mut ws, &mut Vec::new()).await;
        assert!(
            matches!(&control, ExecServerControl::Error { code, .. } if code == "INVALID_PATH"),
            "{control:?}"
        );
        fixture.cleanup().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unknown_signal_and_malformed_control_are_rejected_without_ending_the_job() {
        let fixture = Fixture::new().await;
        let mut ws = connect_exec(&fixture).await;
        send_text(&mut ws, start_frame("/bin/cat", &[], None, false)).await;
        let bogus = ExecClientControl::Signal {
            signal: "BOGUS".into(),
        };
        send_text(&mut ws, serde_json::to_string(&bogus).unwrap()).await;
        let control = next_control(&mut ws, &mut Vec::new()).await;
        assert!(
            matches!(&control, ExecServerControl::Error { code, .. } if code == "INVALID_SIGNAL"),
            "{control:?}"
        );
        send_text(&mut ws, r#"{"type":"nope"}"#.to_owned()).await;
        let control = next_control(&mut ws, &mut Vec::new()).await;
        assert!(
            matches!(&control, ExecServerControl::Error { code, .. } if code == "INVALID_REQUEST"),
            "{control:?}"
        );
        // `cat` was not signalled: it still runs and exits cleanly on stdin EOF.
        send_text(
            &mut ws,
            serde_json::to_string(&ExecClientControl::StdinEof).unwrap(),
        )
        .await;
        let control = next_control(&mut ws, &mut Vec::new()).await;
        assert_eq!(
            control,
            ExecServerControl::Exit {
                exit_code: Some(0),
                signal: None,
            }
        );
        fixture.cleanup().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn background_grandchild_holding_stdout_cannot_block_exit_and_dies_with_the_job() {
        use std::io::Read;
        use std::os::unix::ffi::OsStrExt;

        let fixture = Fixture::new().await;
        let fifo = fixture.root.path().join("grandchild.fifo");
        let fifo_c = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: a valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) }, 0);
        // The read end sees EOF only once every writer is gone. The only writer left after the
        // shell exits is the backgrounded `sleep`, so EOF proves it was killed.
        let reader = tokio::task::spawn_blocking({
            let fifo = fifo.clone();
            move || {
                let mut buf = Vec::new();
                std::fs::File::open(&fifo)
                    .and_then(|mut file| file.read_to_end(&mut buf))
                    .map(|_| buf)
            }
        });

        let mut ws = connect_exec(&fixture).await;
        let fifo_arg = fifo.to_str().unwrap();
        let script = r#"exec 3>"$1"; sleep 600 & echo hi"#;
        let start = start_frame("/bin/sh", &["-c", script, "sh", fifo_arg], None, true);
        send_text(&mut ws, start).await;
        let mut stdout = Vec::new();
        let control = next_control(&mut ws, &mut stdout).await;
        assert_eq!(
            control,
            ExecServerControl::Exit {
                exit_code: Some(0),
                signal: None,
            }
        );
        assert_eq!(String::from_utf8_lossy(&stdout), "hi\n");

        let written = tokio::time::timeout(EXEC_TEST_DEADLINE, reader)
            .await
            .expect("the backgrounded sleep is killed with the job")
            .unwrap()
            .unwrap();
        assert!(written.is_empty());
        fixture.cleanup().await;
    }
}
