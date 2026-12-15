//! Authenticated non-interactive command execution stream over the remote gateway.
//!
//! `GET /api/v1/exec/stream` upgrades over the paired E2E Noise tunnel (or direct
//! adapter), validates `Machine` + `Control` + active revocation, spawns one child
//! process with piped stdin/stdout/stderr (no PTY), streams binary stdout/stderr
//! chunks back to the caller, and finishes with an `exit` JSON frame carrying the
//! real exit status.

use std::collections::BTreeMap;
use std::path::PathBuf;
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

pub const EXEC_CAPABILITY: &str = "execV1";
pub const EXEC_SOCKET_TARGET: &str = "/api/v1/exec/stream";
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
        (None, Some(dir)) => std::fs::canonicalize(dir)
            .map_err(|e| ("INVALID_PATH", format!("Cannot resolve cwd: {e}"))),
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

/// Kills the exec child's whole process group when the request ends without the child
/// exiting on its own (socket closed, task dropped), so grandchildren cannot outlive it.
#[cfg(unix)]
struct ProcessGroupGuard(Option<u32>);

#[cfg(unix)]
impl ProcessGroupGuard {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

#[cfg(unix)]
impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.0.take() {
            // SAFETY: kill(2) takes plain integers; the group was created by `process_group(0)`.
            unsafe {
                let _ = libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
            }
        }
    }
}

fn send_child_signal(child: &mut tokio::process::Child, signal: &str) {
    #[cfg(unix)]
    {
        if let Some(pid) = child.id() {
            let sig = match signal.to_ascii_uppercase().as_str() {
                "INT" | "SIGINT" => libc::SIGINT,
                "KILL" | "SIGKILL" => libc::SIGKILL,
                _ => libc::SIGTERM,
            };
            unsafe {
                // Target the child's dedicated process group first so grandchildren spawned via
                // `sh -c` or build tools do not survive as orphans holding stdout/stderr pipes.
                if libc::kill(-(pid as libc::pid_t), sig) != 0 {
                    libc::kill(pid as libc::pid_t, sig);
                }
            }
            return;
        }
    }
    let _ = signal;
    let _ = child.start_kill();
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

async fn serve_exec(socket: WebSocket, machine: Arc<crate::daemon::MachineServices>) {
    let (mut ws_tx, mut ws_rx) = socket.split();
    let (out_tx, mut out_rx) = mpsc::channel::<Message>(64);

    let writer_task = tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            if ws_tx.send(msg).await.is_err() {
                break;
            }
        }
        let _ = ws_tx.send(Message::Close(None)).await;
    });

    let start_req = match ws_rx.next().await {
        Some(Ok(Message::Text(text))) => match serde_json::from_str::<ExecStartRequest>(&text) {
            Ok(req) => req,
            Err(err) => {
                send_server_control(
                    &out_tx,
                    ExecServerControl::Error {
                        code: "INVALID_REQUEST".into(),
                        message: format!("Malformed exec request: {err}"),
                    },
                )
                .await;
                drop(out_tx);
                let _ = writer_task.await;
                return;
            }
        },
        _ => {
            send_server_control(
                &out_tx,
                ExecServerControl::Error {
                    code: "INVALID_REQUEST".into(),
                    message: "Expected JSON exec start frame".into(),
                },
            )
            .await;
            drop(out_tx);
            let _ = writer_task.await;
            return;
        }
    };

    if start_req.command.trim().is_empty() {
        send_server_control(
            &out_tx,
            ExecServerControl::Error {
                code: "INVALID_REQUEST".into(),
                message: "Exec command cannot be empty".into(),
            },
        )
        .await;
        drop(out_tx);
        let _ = writer_task.await;
        return;
    }

    let cwd_res = {
        let machine = Arc::clone(&machine);
        let ws = start_req.workspace_id.clone();
        let cwd = start_req.cwd.clone();
        crate::ipc::run_blocking(move || {
            Ok(resolve_exec_cwd(&machine, ws.as_deref(), cwd.as_deref()))
        })
        .await
    };
    let cwd = match cwd_res {
        Ok(Ok(path)) => path,
        Ok(Err((code, message))) => {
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
            return;
        }
        Err(err) => {
            send_server_control(
                &out_tx,
                ExecServerControl::Error {
                    code: "INTERNAL".into(),
                    message: format!("Failed to resolve cwd: {err}"),
                },
            )
            .await;
            drop(out_tx);
            let _ = writer_task.await;
            return;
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
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            send_server_control(
                &out_tx,
                ExecServerControl::Error {
                    code: "SPAWN_FAILED".into(),
                    message: format!("Failed to spawn '{}': {err}", start_req.command),
                },
            )
            .await;
            drop(out_tx);
            let _ = writer_task.await;
            return;
        }
    };
    #[cfg(unix)]
    let mut pgid_guard = ProcessGroupGuard(child.id());

    let mut stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let stdout_task = stdout.map(|mut pipe| {
        let tx = out_tx.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; EXEC_CHUNK_MAX_BYTES];
            loop {
                match pipe.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let mut frame = Vec::with_capacity(n + 1);
                        frame.push(EXEC_FRAME_STDOUT);
                        frame.extend_from_slice(&buf[..n]);
                        if tx.send(Message::Binary(frame.into())).await.is_err() {
                            break;
                        }
                    }
                }
            }
        })
    });

    let stderr_task = stderr.map(|mut pipe| {
        let tx = out_tx.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; EXEC_CHUNK_MAX_BYTES];
            loop {
                match pipe.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let mut frame = Vec::with_capacity(n + 1);
                        frame.push(EXEC_FRAME_STDERR);
                        frame.extend_from_slice(&buf[..n]);
                        if tx.send(Message::Binary(frame.into())).await.is_err() {
                            break;
                        }
                    }
                }
            }
        })
    });

    let exit_status = loop {
        tokio::select! {
            status = child.wait() => {
                #[cfg(unix)]
                pgid_guard.disarm();
                break status;
            }
            incoming = ws_rx.next() => {
                match incoming {
                    Some(Ok(Message::Binary(bytes))) => {
                        if let Some(tag) = bytes.first().copied() {
                            if tag == EXEC_FRAME_STDIN && bytes.len() > 1 {
                                if let Some(pipe) = stdin.as_mut() {
                                    if pipe.write_all(&bytes[1..]).await.is_err() {
                                        stdin = None;
                                    }
                                }
                            }
                        }
                    }
                    Some(Ok(Message::Text(text))) => {
                        if let Ok(ctrl) = serde_json::from_str::<ExecClientControl>(&text) {
                            match ctrl {
                                ExecClientControl::StdinEof => {
                                    drop(stdin.take());
                                }
                                ExecClientControl::Signal { signal } => {
                                    send_child_signal(&mut child, &signal);
                                }
                            }
                        }
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => {
                        send_child_signal(&mut child, "KILL");
                        let _ = child.kill().await;
                        if let Some(t) = stdout_task {
                            t.abort();
                        }
                        if let Some(t) = stderr_task {
                            t.abort();
                        }
                        drop(out_tx);
                        let _ = writer_task.await;
                        return;
                    }
                    Some(Ok(_)) => {}
                }
            }
        }
    };

    if let Some(t) = stdout_task {
        let _ = t.await;
    }
    if let Some(t) = stderr_task {
        let _ = t.await;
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
}
