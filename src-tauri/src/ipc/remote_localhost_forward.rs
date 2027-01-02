//! Unified desktop Tauri IPC commands for one-click remote `localhost` link port forwarding
//! into the local Ferryx CEF browser across both SSH hosts and Noise-IK paired hosts.
//!
//! Security boundary:
//! - Every `open` request is validated first by [`parse_remote_loopback_url`], which accepts
//!   ONLY `http://` or `https://` URLs targeting `localhost`, `127.0.0.1`, or `[::1]` with an
//!   explicit port in `1..=65535` (no userinfo, no DNS spoofing, no non-HTTP schemes).
//! - Every listener binds strictly to `127.0.0.1:<ephemeral_port>`.
//! - All host/project store reads run off the async worker via [`crate::ipc::run_blocking`].
//! - Forwards are ephemeral, deduplicated per `(host_id, remote_port)`, and auto-reaped when
//!   their owning session closes or the remote host disconnects / is removed.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use ferryx_paired_host::desktop_localhost_forward::{
    parse_remote_loopback_url, rewrite_loopback_url, DesktopForwardConfig,
    DesktopLocalhostForwardRegistry, DesktopLocalhostForwardView, DialFuture, ForwardStream,
    LocalhostForwardError, PairedTcpDialer, PreflightFuture,
};
use ferryx_ssh::tunnel::ephemeral::{EphemeralSshForwardManager, EphemeralTunnelView};
use ferryx_ssh::tunnel::{TunnelRuntimeId, TunnelState};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager, Runtime, State};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

use crate::daemon::client::{ActiveConnection, DaemonClient};
use crate::daemon::protocol::{DaemonRequest, DaemonResponse};
use crate::ipc::{run_blocking, IpcError, IpcErrorCode};
use crate::paired_host::client::{Operation, OperationRequest};
use crate::paired_host::inventory::AuthStatus;
use crate::ssh::SshHost;

/// Transport backing a remote localhost forward.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RemoteForwardHostKind {
    Ssh,
    Paired,
}

/// Request payload for `cmd_remote_localhost_forward_open`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteLocalhostForwardOpenRequest {
    /// Transport kind (`"ssh"` or `"paired"`). Inferred from `workspace_id` when omitted.
    #[serde(default)]
    pub host_kind: Option<RemoteForwardHostKind>,
    /// Explicit host ID (SSH host ID or paired host ID). Resolved from `workspace_id` if omitted.
    #[serde(default)]
    pub host_id: Option<String>,
    /// Workspace ID (`ssh:<hash>` or `daemon:<hash>`) of the originating remote terminal pane.
    #[serde(default)]
    pub workspace_id: Option<String>,
    /// Remote loopback URL clicked in the terminal (e.g. `http://localhost:3000/app?x=1`).
    pub url: String,
    /// Owning terminal session ID used for lifecycle auto-reaping.
    pub session_id: String,
}

/// Unified DTO returned by `cmd_remote_localhost_forward_open` and
/// `cmd_remote_localhost_forward_list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteLocalhostForwardInfo {
    pub forward_id: String,
    pub host_kind: RemoteForwardHostKind,
    pub host_id: String,
    pub remote_host: String,
    pub remote_port: u16,
    pub local_host: String,
    pub local_port: u16,
    pub local_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_url: Option<String>,
    pub state: String,
    pub ephemeral: bool,
    pub owner_session_ids: Vec<String>,
    pub reused: bool,
}

fn map_forward_error(err: LocalhostForwardError) -> IpcError {
    let code = match &err {
        LocalhostForwardError::InvalidUrl(_)
        | LocalhostForwardError::InvalidRequest(_)
        | LocalhostForwardError::TargetNotLoopback(_) => IpcErrorCode::InvalidArgument,
        LocalhostForwardError::BindFailed(_) => IpcErrorCode::IoError,
        LocalhostForwardError::Timeout => IpcErrorCode::HostUnavailable,
        LocalhostForwardError::Upstream { code, .. } => match code.as_str() {
            "UNAUTHORIZED" | "TOKEN_EXPIRED" | "PERMISSION_DENIED" | "MACHINE_ACCESS_REQUIRED" => {
                IpcErrorCode::PermissionDenied
            }
            "UNSUPPORTED" | "CAPABILITY_UNSUPPORTED" => IpcErrorCode::UnsupportedCapability,
            "NOT_FOUND" => IpcErrorCode::NotFound,
            "INVALID_REQUEST" => IpcErrorCode::InvalidArgument,
            _ => IpcErrorCode::HostUnavailable,
        },
    };
    IpcError::new(code, err.to_string()).with_details(serde_json::json!({ "reason": err.code() }))
}

struct DaemonPairedTcpDialer {
    daemon: Arc<DaemonClient>,
}

impl DaemonPairedTcpDialer {
    fn new(daemon: Arc<DaemonClient>) -> Self {
        Self { daemon }
    }

    async fn resolve_paired_generation(
        daemon: &DaemonClient,
        host_id: &str,
    ) -> Result<ferryx_foundation::scoped_contracts::Epoch, LocalhostForwardError> {
        let hosts =
            daemon
                .paired_host_list()
                .await
                .map_err(|err| LocalhostForwardError::Upstream {
                    code: err.code,
                    message: err.message,
                })?;
        let host = hosts
            .into_iter()
            .find(|h| h.host_id == host_id)
            .ok_or_else(|| LocalhostForwardError::Upstream {
                code: "NOT_FOUND".into(),
                message: format!("Paired host `{host_id}` not found"),
            })?;
        if host.auth_status != AuthStatus::Paired {
            return Err(LocalhostForwardError::Upstream {
                code: "UNAUTHORIZED".into(),
                message: "Machine authorization is required for this paired host".into(),
            });
        }
        Ok(host.generation)
    }
}

impl PairedTcpDialer for DaemonPairedTcpDialer {
    fn preflight(&self, host_id: &str, _target: SocketAddr) -> PreflightFuture {
        let daemon = Arc::clone(&self.daemon);
        let host_id = host_id.to_owned();
        Box::pin(async move {
            let generation = Self::resolve_paired_generation(&daemon, &host_id).await?;
            daemon
                .paired_host_operation(OperationRequest {
                    host_id,
                    generation,
                    operation: Operation::TcpForward,
                })
                .await
                .map(|_| ())
                .map_err(|err| {
                    let message = err
                        .machine_error
                        .as_ref()
                        .map(|m| m.message.clone())
                        .filter(|m| !m.is_empty())
                        .unwrap_or_else(|| err.code.clone());
                    LocalhostForwardError::Upstream {
                        code: err.code,
                        message,
                    }
                })
        })
    }

    fn dial(&self, host_id: String, target: SocketAddr) -> DialFuture {
        let daemon = Arc::clone(&self.daemon);
        Box::pin(async move {
            let generation = Self::resolve_paired_generation(&daemon, &host_id).await?;
            let ActiveConnection {
                mut reader,
                mut writer,
                ..
            } = daemon.connect_and_handshake().await.map_err(|err| {
                LocalhostForwardError::Upstream {
                    code: "DAEMON_UNAVAILABLE".into(),
                    message: err.message,
                }
            })?;

            let req = DaemonRequest::PairedTcpForwardAttach {
                host_id,
                generation,
                remote_host: target.ip().to_string(),
                remote_port: target.port(),
            };
            let mut payload = serde_json::to_vec(&req).map_err(|err| {
                LocalhostForwardError::InvalidRequest(format!("Failed to encode request: {err}"))
            })?;
            payload.push(b'\n');
            writer
                .write_all(&payload)
                .await
                .map_err(|err| LocalhostForwardError::Upstream {
                    code: "DAEMON_UNAVAILABLE".into(),
                    message: err.to_string(),
                })?;
            writer
                .flush()
                .await
                .map_err(|err| LocalhostForwardError::Upstream {
                    code: "DAEMON_UNAVAILABLE".into(),
                    message: err.to_string(),
                })?;

            let mut line = String::new();
            let read_bytes = reader.read_line(&mut line).await.map_err(|err| {
                LocalhostForwardError::Upstream {
                    code: "DAEMON_UNAVAILABLE".into(),
                    message: err.to_string(),
                }
            })?;
            if read_bytes == 0 || line.trim().is_empty() {
                return Err(LocalhostForwardError::Upstream {
                    code: "DAEMON_UNAVAILABLE".into(),
                    message: "Daemon closed connection before acknowledging TCP forward".into(),
                });
            }

            let response: DaemonResponse = serde_json::from_str(line.trim()).map_err(|err| {
                LocalhostForwardError::Upstream {
                    code: "PAIRED_HOST_INVALID_RESPONSE".into(),
                    message: err.to_string(),
                }
            })?;

            match response {
                DaemonResponse::PairedTcpForwardAttachOk => {
                    // Preserve `reader` directly (not `into_inner()`) so any upstream bytes
                    // already buffered behind the newline are forwarded verbatim.
                    Ok(Box::new(tokio::io::join(reader, writer)) as Box<dyn ForwardStream>)
                }
                DaemonResponse::PairedHostOperationError { error } => {
                    let message = error
                        .machine_error
                        .as_ref()
                        .map(|m| m.message.clone())
                        .filter(|m| !m.is_empty())
                        .unwrap_or_else(|| error.code.clone());
                    Err(LocalhostForwardError::Upstream {
                        code: error.code,
                        message,
                    })
                }
                DaemonResponse::Error { message, code, .. } => {
                    Err(LocalhostForwardError::Upstream {
                        code: code.unwrap_or_else(|| "INTERNAL_ERROR".into()),
                        message,
                    })
                }
                other => Err(LocalhostForwardError::Upstream {
                    code: "PAIRED_HOST_INVALID_RESPONSE".into(),
                    message: format!("Unexpected daemon attach response: {other:?}"),
                }),
            }
        })
    }
}

/// Tauri managed state owning ephemeral localhost port forwards for both SSH and paired hosts.
pub struct RemoteLocalhostForwardState {
    inner: Arc<RemoteLocalhostForwardInner>,
}

struct RemoteLocalhostForwardInner {
    ssh: EphemeralSshForwardManager,
    paired: Arc<DesktopLocalhostForwardRegistry>,
}

static ACTIVE_FORWARD_STATE: parking_lot::Mutex<std::sync::Weak<RemoteLocalhostForwardInner>> =
    parking_lot::Mutex::new(std::sync::Weak::new());

/// Spawns a best-effort reap of all ephemeral forwards owned exclusively by `session_id`.
/// No-op when desktop forward state is not initialized (e.g., isolated unit tests).
pub fn reap_session_best_effort(session_id: String) {
    let trimmed = session_id.trim().to_owned();
    if trimmed.is_empty() {
        return;
    }
    let Some(inner) = ACTIVE_FORWARD_STATE.lock().upgrade() else {
        return;
    };
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(ferryx_foundation::task::boxed(async move {
            inner.reap_session(&trimmed).await;
        }));
    }
}

/// Spawns a best-effort reap of all ephemeral forwards targeting `(host_kind, host_id)`.
pub fn reap_host_best_effort(host_kind: RemoteForwardHostKind, host_id: String) {
    let trimmed = host_id.trim().to_owned();
    if trimmed.is_empty() {
        return;
    }
    let Some(inner) = ACTIVE_FORWARD_STATE.lock().upgrade() else {
        return;
    };
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(ferryx_foundation::task::boxed(async move {
            inner.reap_host(host_kind, &trimmed).await;
        }));
    }
}

impl RemoteLocalhostForwardInner {
    async fn reap_session(&self, session_id: &str) {
        if let Err(err) = self.ssh.reap_session(session_id).await {
            tracing::debug!(session_id, error = %err.message, "SSH ephemeral forward session reap warning");
        }
        let _ = self.paired.reap_session(session_id).await;
    }

    async fn reap_host(&self, host_kind: RemoteForwardHostKind, host_id: &str) {
        match host_kind {
            RemoteForwardHostKind::Ssh => {
                if let Err(err) = self.ssh.reap_host(host_id).await {
                    tracing::debug!(host_id, error = %err.message, "SSH ephemeral forward host reap warning");
                }
            }
            RemoteForwardHostKind::Paired => {
                let _ = self.paired.reap_host(host_id).await;
            }
        }
    }
}

impl RemoteLocalhostForwardState {
    pub fn new(daemon: Arc<DaemonClient>) -> Self {
        let dialer = Arc::new(DaemonPairedTcpDialer::new(daemon));
        let inner = Arc::new(RemoteLocalhostForwardInner {
            ssh: EphemeralSshForwardManager::new(),
            paired: DesktopLocalhostForwardRegistry::new(dialer, DesktopForwardConfig::default()),
        });
        *ACTIVE_FORWARD_STATE.lock() = Arc::downgrade(&inner);
        Self { inner }
    }

    /// Reaps ephemeral forwards owned exclusively by `session_id` across both transports.
    pub async fn reap_session(&self, session_id: &str) {
        let trimmed = session_id.trim();
        if trimmed.is_empty() {
            return;
        }
        self.inner.reap_session(trimmed).await;
    }

    /// Reaps all ephemeral forwards targeting `(host_kind, host_id)`.
    pub async fn reap_host(&self, host_kind: RemoteForwardHostKind, host_id: &str) {
        let trimmed = host_id.trim();
        if trimmed.is_empty() {
            return;
        }
        self.inner.reap_host(host_kind, trimmed).await;
    }

    /// Stops all active ephemeral forwards cleanly on shutdown.
    pub async fn shutdown(&self) {
        let _ = self.inner.ssh.shutdown().await;
        self.inner.paired.stop_all().await;
    }

    fn list_all(
        &self,
        host_id: Option<&str>,
        session_id: Option<&str>,
    ) -> Vec<RemoteLocalhostForwardInfo> {
        let mut items: Vec<RemoteLocalhostForwardInfo> = self
            .inner
            .ssh
            .list(host_id, session_id)
            .into_iter()
            .map(|view| ssh_view_to_info(view, None, None))
            .collect();
        items.extend(
            self.inner
                .paired
                .list(host_id, session_id)
                .into_iter()
                .map(|view| paired_view_to_info(view, None, None)),
        );
        items.sort_by(|a, b| {
            (a.host_kind, &a.host_id, a.remote_port, &a.forward_id).cmp(&(
                b.host_kind,
                &b.host_id,
                b.remote_port,
                &b.forward_id,
            ))
        });
        items
    }
}

fn tunnel_state_str(state: TunnelState) -> &'static str {
    match state {
        TunnelState::Stopped => "stopped",
        TunnelState::Listening => "listening",
        TunnelState::Reconnecting => "reconnecting",
        TunnelState::Failed => "failed",
    }
}

fn ssh_view_to_info(
    view: EphemeralTunnelView,
    local_url: Option<String>,
    original_url: Option<String>,
) -> RemoteLocalhostForwardInfo {
    let local_port = view.local_port;
    RemoteLocalhostForwardInfo {
        forward_id: format!("ssh:{}", view.runtime_id.0),
        host_kind: RemoteForwardHostKind::Ssh,
        host_id: view.host_id,
        remote_host: view.remote_host,
        remote_port: view.remote_port,
        local_host: "127.0.0.1".into(),
        local_port,
        local_url: local_url.unwrap_or_else(|| format!("http://127.0.0.1:{local_port}/")),
        original_url,
        state: tunnel_state_str(view.state).into(),
        ephemeral: true,
        owner_session_ids: view.owner_session_ids,
        reused: view.reused,
    }
}

fn paired_view_to_info(
    view: DesktopLocalhostForwardView,
    local_url: Option<String>,
    original_url: Option<String>,
) -> RemoteLocalhostForwardInfo {
    let local_port = view.local_port;
    RemoteLocalhostForwardInfo {
        forward_id: view.forward_id,
        host_kind: RemoteForwardHostKind::Paired,
        host_id: view.host_id,
        remote_host: view.remote_host,
        remote_port: view.remote_port,
        local_host: view.local_host,
        local_port,
        local_url: local_url.unwrap_or_else(|| format!("http://127.0.0.1:{local_port}/")),
        original_url,
        state: "listening".into(),
        ephemeral: true,
        owner_session_ids: view.owner_session_ids,
        reused: view.reused,
    }
}

fn infer_host_kind(
    explicit: Option<RemoteForwardHostKind>,
    workspace_id: Option<&str>,
) -> Result<RemoteForwardHostKind, IpcError> {
    if let Some(kind) = explicit {
        return Ok(kind);
    }
    match workspace_id.map(str::trim) {
        Some(ws) if ws.starts_with("ssh:") => Ok(RemoteForwardHostKind::Ssh),
        Some(ws) if ws.starts_with("daemon:") => Ok(RemoteForwardHostKind::Paired),
        _ => Err(IpcError::new(
            IpcErrorCode::InvalidArgument,
            "Unable to determine remote host transport kind; supply hostKind or a remote workspaceId",
        )),
    }
}

async fn resolve_ssh_host(
    host_store: PathBuf,
    host_id: Option<String>,
    workspace_id: Option<String>,
) -> Result<SshHost, IpcError> {
    run_blocking(move || {
        if let Some(id) = host_id.filter(|v| !v.trim().is_empty()) {
            return ferryx_ssh::projects::enabled_host(&host_store, id.trim());
        }
        let ws = workspace_id
            .filter(|v| !v.trim().is_empty())
            .ok_or_else(|| {
                IpcError::new(
                    IpcErrorCode::InvalidArgument,
                    "SSH localhost forward requires hostId or workspaceId",
                )
            })?;
        let entries = ferryx_ssh::projects::list_enabled_with_hosts(&host_store)?;
        entries
            .into_iter()
            .find(|(project, _)| project.workspace_id == ws)
            .map(|(_, host)| host)
            .ok_or_else(|| {
                IpcError::new(
                    IpcErrorCode::NotFound,
                    format!("No enabled SSH host found for workspace `{ws}`"),
                )
            })
    })
    .await
}

async fn resolve_paired_host_id(
    daemon: &DaemonClient,
    data_dir: PathBuf,
    host_id: Option<String>,
    workspace_id: Option<String>,
    session_id: &str,
) -> Result<String, IpcError> {
    if let Some(id) = host_id.filter(|v| !v.trim().is_empty()) {
        return Ok(id.trim().to_owned());
    }
    if let Ok(Some(descriptor)) = daemon
        .paired_terminal_descriptor(session_id.to_owned())
        .await
    {
        if !descriptor.host_id.trim().is_empty() {
            return Ok(descriptor.host_id);
        }
    }
    let ws = workspace_id
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| {
            IpcError::new(
                IpcErrorCode::InvalidArgument,
                "Paired localhost forward requires hostId or workspaceId",
            )
        })?;
    run_blocking(move || {
        let stored = ferryx_paired_host_runtime::projects::read_stored_projects(&data_dir)
            .map_err(|err| IpcError::new(IpcErrorCode::IoError, err.to_string()))?;
        stored
            .get(&ws)
            .and_then(|project| match &project.target {
                ferryx_foundation::scoped_contracts::RunTarget::PairedDaemon { host_id } => {
                    Some(host_id.clone())
                }
                _ => None,
            })
            .ok_or_else(|| {
                IpcError::new(
                    IpcErrorCode::NotFound,
                    format!("No paired host found for workspace `{ws}`"),
                )
            })
    })
    .await
}

/// Opens (or deduplicates) an ephemeral loopback port forward for a remote `localhost` URL
/// across either an SSH host or a Noise-IK paired host, returning the rewritten `127.0.0.1:<port>`
/// URL ready to open in a local Ferryx CEF browser tab.
#[tauri::command]
pub async fn cmd_remote_localhost_forward_open<R: Runtime>(
    app: AppHandle<R>,
    daemon: State<'_, Arc<DaemonClient>>,
    forwards: State<'_, RemoteLocalhostForwardState>,
    request: RemoteLocalhostForwardOpenRequest,
) -> Result<RemoteLocalhostForwardInfo, IpcError> {
    let parsed = parse_remote_loopback_url(&request.url).map_err(map_forward_error)?;
    let session_id = request.session_id.trim().to_owned();
    if session_id.is_empty() {
        return Err(IpcError::new(
            IpcErrorCode::InvalidArgument,
            "sessionId must be non-empty",
        ));
    }

    let host_kind = infer_host_kind(request.host_kind, request.workspace_id.as_deref())?;
    match host_kind {
        RemoteForwardHostKind::Ssh => {
            let host_store = crate::ipc::ssh::get_ssh_store_path(&app)?;
            let host = resolve_ssh_host(host_store, request.host_id, request.workspace_id).await?;
            let view = forwards
                .inner
                .ssh
                .open(&host, &parsed.remote_host_ip, parsed.port, session_id)
                .await?;
            if view.state == TunnelState::Failed {
                let code = view
                    .failure
                    .map(|f| format!("{f:?}"))
                    .unwrap_or_else(|| "Unknown".into());
                return Err(IpcError::new(
                    IpcErrorCode::HostUnavailable,
                    format!(
                        "Could not open SSH port forward to {}:{} ({code})",
                        parsed.host, parsed.port
                    ),
                )
                .with_details(serde_json::json!({
                    "failureCode": view.failure,
                    "failurePiece": view.failure_piece,
                })));
            }
            let local_url =
                rewrite_loopback_url(&parsed, view.local_port).map_err(map_forward_error)?;
            Ok(ssh_view_to_info(
                view,
                Some(local_url),
                Some(parsed.original_url),
            ))
        }
        RemoteForwardHostKind::Paired => {
            let data_dir = app.path().app_data_dir().map_err(|err| {
                IpcError::new(
                    IpcErrorCode::IoError,
                    format!("Failed to resolve app data directory: {err}"),
                )
            })?;
            let host_id = resolve_paired_host_id(
                daemon.inner(),
                data_dir,
                request.host_id,
                request.workspace_id,
                &session_id,
            )
            .await?;
            let view = forwards
                .inner
                .paired
                .open(
                    host_id,
                    Some(&parsed.remote_host_ip),
                    parsed.port,
                    session_id,
                )
                .await
                .map_err(map_forward_error)?;
            let local_url =
                rewrite_loopback_url(&parsed, view.local_port).map_err(map_forward_error)?;
            Ok(paired_view_to_info(
                view,
                Some(local_url),
                Some(parsed.original_url),
            ))
        }
    }
}

/// Lists active ephemeral remote localhost forwards, optionally filtered by `host_id` and/or
/// `session_id`.
#[tauri::command]
pub async fn cmd_remote_localhost_forward_list(
    forwards: State<'_, RemoteLocalhostForwardState>,
    host_id: Option<String>,
    session_id: Option<String>,
) -> Result<Vec<RemoteLocalhostForwardInfo>, IpcError> {
    let host_filter = host_id.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let session_filter = session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    Ok(forwards.list_all(host_filter, session_filter))
}

/// Stops one active ephemeral remote localhost forward by `forward_id`.
#[tauri::command]
pub async fn cmd_remote_localhost_forward_stop(
    forwards: State<'_, RemoteLocalhostForwardState>,
    forward_id: String,
    host_kind: Option<RemoteForwardHostKind>,
) -> Result<bool, IpcError> {
    let trimmed = forward_id.trim();
    if trimmed.is_empty() {
        return Err(IpcError::new(
            IpcErrorCode::InvalidArgument,
            "forwardId must be non-empty",
        ));
    }

    if let Some(raw_ssh_id) = trimmed.strip_prefix("ssh:") {
        return forwards
            .inner
            .ssh
            .stop(&TunnelRuntimeId(raw_ssh_id.to_owned()))
            .await;
    }
    if trimmed.starts_with("paired:") {
        return Ok(forwards.inner.paired.stop(trimmed).await);
    }

    match host_kind {
        Some(RemoteForwardHostKind::Ssh) => {
            forwards
                .inner
                .ssh
                .stop(&TunnelRuntimeId(trimmed.to_owned()))
                .await
        }
        Some(RemoteForwardHostKind::Paired) => Ok(forwards.inner.paired.stop(trimmed).await),
        None => {
            let stopped_ssh = forwards
                .inner
                .ssh
                .stop(&TunnelRuntimeId(trimmed.to_owned()))
                .await?;
            if stopped_ssh {
                return Ok(true);
            }
            Ok(forwards.inner.paired.stop(trimmed).await)
        }
    }
}
