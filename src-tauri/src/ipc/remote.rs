// allow: SIZE_OK — IPC remote gateway command handlers and forwarding bridge within constrained write scope
use crate::daemon::client::DaemonClient;
use crate::ipc::IpcError;
use crate::remote::auth::{DeviceInfo, DevicePermission, PairingWindowStatus};
use crate::remote::protocol::{
    RemoteActiveDesktopSelection, RemoteSessionAttention, RemoteTerminalTabInfo,
    RemoteWorktreeAttention,
};
use crate::remote::server::{start_remote_server, RemoteServerHandle};
use crate::remote::state::{
    RemoteGatewayConfig, RemoteGatewayState, RemoteNetworkMode, RemoteRestartPolicy,
    REMOTE_GATEWAY_PORT,
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
#[cfg(feature = "desktop")]
use tauri::State;

#[derive(Clone)]
pub struct RemoteGatewayManager {
    inner: RemoteGatewayManagerInner,
    browser_backend: Arc<
        parking_lot::RwLock<Option<Arc<dyn crate::remote::browser_backend::RemoteBrowserBackend>>>,
    >,
}

#[derive(Clone)]
enum RemoteGatewayManagerInner {
    Daemon(Arc<DaemonClient>),
    State {
        state: Arc<RemoteGatewayState>,
        server_handle: Arc<Mutex<Option<RemoteServerHandle>>>,
    },
}

impl RemoteGatewayManager {
    pub fn new(state: Arc<RemoteGatewayState>) -> Self {
        Self {
            inner: RemoteGatewayManagerInner::State {
                state,
                server_handle: Arc::new(Mutex::new(None)),
            },
            browser_backend: Arc::new(parking_lot::RwLock::new(None)),
        }
    }

    pub fn from_daemon(daemon_client: Arc<DaemonClient>) -> Self {
        Self {
            inner: RemoteGatewayManagerInner::Daemon(daemon_client),
            browser_backend: Arc::new(parking_lot::RwLock::new(None)),
        }
    }

    pub fn state(&self) -> Option<&Arc<RemoteGatewayState>> {
        match &self.inner {
            RemoteGatewayManagerInner::State { state, .. } => Some(state),
            RemoteGatewayManagerInner::Daemon(_) => None,
        }
    }

    pub(crate) fn daemon_client(&self) -> Option<&Arc<DaemonClient>> {
        match &self.inner {
            RemoteGatewayManagerInner::Daemon(client) => Some(client),
            RemoteGatewayManagerInner::State { .. } => None,
        }
    }

    pub fn set_browser_backend(
        &self,
        backend: Arc<dyn crate::remote::browser_backend::RemoteBrowserBackend>,
    ) {
        *self.browser_backend.write() = Some(Arc::clone(&backend));
        match &self.inner {
            RemoteGatewayManagerInner::State { state, .. } => {
                state.set_browser_backend(backend);
            }
            RemoteGatewayManagerInner::Daemon(_) => {
                // In daemon mode, retain the configured backend reference so the GUI
                // bridge and callers can access it directly (R5-1).
            }
        }
    }

    pub fn browser_backend(
        &self,
    ) -> Option<Arc<dyn crate::remote::browser_backend::RemoteBrowserBackend>> {
        if let Some(backend) = self.browser_backend.read().clone() {
            return Some(backend);
        }
        match &self.inner {
            RemoteGatewayManagerInner::State { state, .. } => Some(state.browser_backend()),
            RemoteGatewayManagerInner::Daemon(_) => None,
        }
    }

    pub async fn restore_persisted_listener(&self) -> Result<bool, String> {
        match &self.inner {
            RemoteGatewayManagerInner::Daemon(client) => {
                let status = client
                    .remote_get_status()
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(status.is_running)
            }
            RemoteGatewayManagerInner::State {
                state,
                server_handle,
            } => {
                let mode = state.config.read().mode;
                if mode == RemoteNetworkMode::Off {
                    return Ok(false);
                }

                if let Some(handle) = server_handle.lock().take() {
                    handle.stop();
                }

                let (handle, _addr) = start_remote_server(Arc::clone(state))
                    .await
                    .map_err(|e| format!("Failed to restore remote gateway listener: {e}"))?;
                *server_handle.lock() = Some(handle);
                Ok(true)
            }
        }
    }

    pub fn stop(&self) {
        match &self.inner {
            RemoteGatewayManagerInner::Daemon(_) => {}
            RemoteGatewayManagerInner::State { server_handle, .. } => {
                if let Some(handle) = server_handle.lock().take() {
                    handle.stop();
                }
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteGatewayStatusResponse {
    /// True only while this process has a bound listener. Never restored from disk.
    pub enabled: bool,
    pub mode: RemoteNetworkMode,
    pub port: u16,
    pub bound_address: Option<String>,
    pub local_ip: Option<String>,
    pub restart_policy: RemoteRestartPolicy,
    pub relay_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_connected: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_channel_connected: Option<bool>,
    // N5 (round 2): surface the direct-gateway gate projection to the renderer
    // so the UI can distinguish a gated LAN listener from ordinary status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_status: Option<crate::remote::server::DirectGatewayGateStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_reason: Option<String>,
    /// Insecure transport modes in effect (`direct`, `relay`) in the gateway process or this one.
    /// Non-empty means the desktop shows its persistent insecure-transport banner.
    #[serde(default)]
    pub insecure_modes: Vec<String>,
    /// A static relay machine token is set in the gateway process.
    #[serde(default)]
    pub token_configured: bool,
    /// Who can reach the listener: this computer, the local network, or the relay.
    pub bind_scope: RemoteBindScope,
    /// True while the relay is connected or an insecure transport mode is in effect.
    pub public_exposure: bool,
    #[serde(default)]
    pub pairing_window: PairingWindowStatus,
    /// This machine's attach public key (standard base64), which a pairing QR carries so the
    /// device can bind its end-to-end channel to it; absent when the identity cannot be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine_attach_pubkey: Option<String>,
    /// Origins a paired device may dial without the relay, as the gateway publishes them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub route_hints: Vec<crate::paired_host::inventory::PublishedOrigin>,
    /// Direct-path telemetry of the process that runs the direct paths (the daemon, or this
    /// process when it owns the gateway). Empty against a daemon that predates it.
    #[serde(default)]
    pub direct_path: crate::paired_host::direct_metrics::DirectPathStatusResponse,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RemoteBindScope {
    Loopback,
    Lan,
    Relay,
}

/// Where the gateway is reachable from. The relay wins whenever it carries traffic; otherwise a
/// listener bound to a loopback address (or no listener) is this computer only.
pub fn remote_bind_scope(
    mode: RemoteNetworkMode,
    bound_address: Option<&str>,
    relay_connected: Option<bool>,
) -> RemoteBindScope {
    if mode == RemoteNetworkMode::Relay || relay_connected == Some(true) {
        return RemoteBindScope::Relay;
    }
    let loopback = bound_address
        .and_then(|address| address.parse::<std::net::SocketAddr>().ok())
        .is_none_or(|address| address.ip().is_loopback());
    if loopback {
        RemoteBindScope::Loopback
    } else {
        RemoteBindScope::Lan
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnableRemoteGatewayRequest {
    pub mode: RemoteNetworkMode,
    /// Deprecated, kept for wire compatibility, always ignored; gateway port is fixed to REMOTE_GATEWAY_PORT.
    pub port: Option<u16>,
    pub allow_control: Option<bool>,
    #[serde(default)]
    pub relay_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreatePairingCodeResponse {
    pub code: String,
    pub expires_in_seconds: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pairing_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_remote_status(
    manager: State<'_, Arc<RemoteGatewayManager>>,
) -> Result<RemoteGatewayStatusResponse, IpcError> {
    let local_ip = get_local_ip();
    let local_insecure =
        crate::ipc::run_blocking(|| Ok(crate::remote::security_settings::active_insecure_modes()))
            .await?;
    let machine_attach_pubkey = crate::ipc::run_blocking(|| {
        crate::remote::attach_identity::load_or_generate_canonical_attach_identity()
            .map(|identity| identity.public_key)
            .map_err(IpcError::internal)
    })
    .await
    .inspect_err(|error| tracing::warn!(error = %error.message, "Machine attach key unavailable"))
    .ok();

    match &manager.inner {
        RemoteGatewayManagerInner::Daemon(client) => {
            let status = client.remote_get_status().await?;
            let mut insecure_modes = status.insecure_modes;
            for mode in local_insecure {
                if !insecure_modes.contains(&mode) {
                    insecure_modes.push(mode);
                }
            }
            let bind_scope = remote_bind_scope(
                status.mode,
                status.bound_address.as_deref(),
                status.relay_connected,
            );
            let public_exposure =
                status.relay_connected == Some(true) || !insecure_modes.is_empty();
            Ok(RemoteGatewayStatusResponse {
                enabled: status.is_running,
                mode: status.mode,
                port: status.port,
                bound_address: status.bound_address,
                local_ip,
                restart_policy: RemoteRestartPolicy::RestoreListener,
                relay_url: status.relay_url,
                machine_id: status.machine_id,
                relay_connected: status.relay_connected,
                control_channel_connected: status.control_channel_connected,
                gate_status: status.gate_status,
                gate_reason: status.gate_reason,
                insecure_modes,
                token_configured: status.token_configured,
                bind_scope,
                public_exposure,
                pairing_window: status.pairing_window.unwrap_or_default(),
                machine_attach_pubkey,
                route_hints: status.published_origins,
                direct_path: client.direct_path_status().await.unwrap_or_else(|error| {
                    tracing::debug!(error = %error.message, "direct-path status unavailable");
                    Default::default()
                }),
            })
        }
        RemoteGatewayManagerInner::State {
            state,
            server_handle,
            ..
        } => {
            let config = state.config.read().clone();
            let is_running = *state.is_running.read();
            let bound_address = state.bound_address.read().clone();
            let identity = crate::remote::auth::canonical_identity_dir()
                .ok()
                .and_then(|dir| crate::remote::auth::load_or_generate_machine_identity(&dir).ok());
            let machine_id = identity.map(|id| id.machine_id);
            let (relay_connected, control_channel_connected) = {
                let relay_client = state.relay_client.read();
                crate::remote::relay_client::relay_connection_flags(relay_client.as_ref())
            };
            let bind_scope =
                remote_bind_scope(config.mode, bound_address.as_deref(), relay_connected);
            let public_exposure = relay_connected == Some(true) || !local_insecure.is_empty();
            Ok(RemoteGatewayStatusResponse {
                token_configured: crate::remote::server::machine_token_configured(),
                bind_scope,
                public_exposure,
                pairing_window: state.auth_manager.pairing_window_status(),
                enabled: is_running,
                mode: config.mode,
                port: config.port,
                bound_address,
                local_ip,
                restart_policy: config.restart_policy(),
                relay_url: config.relay_url,
                machine_id,
                relay_connected,
                control_channel_connected,
                gate_status: {
                    let handle_guard = server_handle.lock();
                    handle_guard.as_ref().map(|h| h.gate_status())
                },
                gate_reason: {
                    let handle_guard = server_handle.lock();
                    handle_guard.as_ref().and_then(|h| match h.gate_status() {
                        crate::remote::server::DirectGatewayGateStatus::InsecureLanGated {
                            reason,
                            ..
                        } => Some(reason),
                        _ => None,
                    })
                },
                insecure_modes: local_insecure,
                machine_attach_pubkey,
                route_hints: state.published_origins.read().clone(),
                direct_path: crate::paired_host::direct_metrics::GLOBAL_DIRECT_METRICS.snapshot(),
            })
        }
    }
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_remote_enable(
    manager: State<'_, Arc<RemoteGatewayManager>>,
    request: EnableRemoteGatewayRequest,
) -> Result<RemoteGatewayStatusResponse, IpcError> {
    match &manager.inner {
        RemoteGatewayManagerInner::Daemon(client) => {
            let current = client.remote_get_status().await?;
            let config = RemoteGatewayConfig {
                mode: request.mode,
                port: REMOTE_GATEWAY_PORT,
                allow_control: request.allow_control.unwrap_or(current.allow_control),
                relay_url: request.relay_url.or(current.relay_url),
            };
            client.remote_configure(config).await?;
        }
        RemoteGatewayManagerInner::State {
            state,
            server_handle,
        } => {
            if let Some(handle) = server_handle.lock().take() {
                handle.stop();
            }
            {
                let mut config = state.config.write();
                config.mode = request.mode;
                config.port = REMOTE_GATEWAY_PORT;
                if let Some(allow_ctrl) = request.allow_control {
                    config.allow_control = allow_ctrl;
                }
                if request.relay_url.is_some() {
                    config.relay_url = request.relay_url;
                }
            }
            let _ = state.persist_config();
            if request.mode != RemoteNetworkMode::Off {
                let (handle, _addr) =
                    start_remote_server(Arc::clone(state)).await.map_err(|e| {
                        IpcError::internal(format!("Failed to start remote gateway: {e}"))
                    })?;
                *server_handle.lock() = Some(handle);
            }
        }
    }
    cmd_remote_status(manager).await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_remote_disable(
    manager: State<'_, Arc<RemoteGatewayManager>>,
) -> Result<RemoteGatewayStatusResponse, IpcError> {
    match &manager.inner {
        RemoteGatewayManagerInner::Daemon(client) => {
            let current = client.remote_get_status().await?;
            let config = RemoteGatewayConfig {
                mode: RemoteNetworkMode::Off,
                port: current.port,
                allow_control: current.allow_control,
                relay_url: current.relay_url,
            };
            client.remote_configure(config).await?;
        }
        RemoteGatewayManagerInner::State {
            state,
            server_handle,
        } => {
            if let Some(handle) = server_handle.lock().take() {
                handle.stop();
            }
            {
                let mut config = state.config.write();
                config.mode = RemoteNetworkMode::Off;
                *state.is_running.write() = false;
                *state.bound_address.write() = None;
            }
            let _ = state.persist_config();
        }
    }
    cmd_remote_status(manager).await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_remote_pairing_create(
    manager: State<'_, Arc<RemoteGatewayManager>>,
    permission: Option<DevicePermission>,
) -> Result<CreatePairingCodeResponse, IpcError> {
    let perm = permission.unwrap_or(DevicePermission::Control);
    match &manager.inner {
        RemoteGatewayManagerInner::Daemon(client) => {
            let (code, pairing_token, machine_id, relay_url) = client
                .remote_create_pairing_code_detailed(Some(perm))
                .await?;
            Ok(CreatePairingCodeResponse {
                code,
                expires_in_seconds: 60,
                pairing_token,
                machine_id,
                relay_url,
            })
        }
        RemoteGatewayManagerInner::State { state, .. } => {
            let coordinator = state
                .relay_pairing
                .read()
                .as_ref()
                .map(|published| published.coordinator.clone());
            if let Some(coordinator) = coordinator {
                let info = coordinator
                    .generate_pairing_with_permission(std::time::Duration::from_secs(60), perm)
                    .await
                    .map_err(IpcError::internal)?;
                let effective_relay = state
                    .config
                    .read()
                    .relay_url
                    .clone()
                    .or_else(|| {
                        std::env::var("FERRYX_RELAY_URL")
                            .ok()
                            .filter(|s| !s.trim().is_empty())
                    })
                    .or_else(|| Some(crate::remote::relay_server::DEFAULT_RELAY_URL.to_string()));
                Ok(CreatePairingCodeResponse {
                    code: info.pin,
                    expires_in_seconds: 60,
                    pairing_token: Some(info.pairing_token),
                    machine_id: Some(info.machine_id),
                    relay_url: effective_relay,
                })
            } else {
                let code = state.auth_manager.create_pairing_code(perm);
                let machine_id = crate::remote::auth::canonical_identity_dir()
                    .ok()
                    .and_then(|dir| {
                        crate::remote::auth::load_or_generate_machine_identity(&dir).ok()
                    })
                    .map(|id| id.machine_id);
                Ok(CreatePairingCodeResponse {
                    code,
                    expires_in_seconds: 60,
                    pairing_token: None,
                    machine_id,
                    relay_url: None,
                })
            }
        }
    }
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_remote_devices(
    manager: State<'_, Arc<RemoteGatewayManager>>,
) -> Result<Vec<DeviceInfo>, IpcError> {
    match &manager.inner {
        RemoteGatewayManagerInner::Daemon(client) => client.remote_list_devices().await,
        RemoteGatewayManagerInner::State { state, .. } => Ok(state.auth_manager.list_devices()),
    }
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_remote_device_revoke(
    manager: State<'_, Arc<RemoteGatewayManager>>,
    device_id: String,
) -> Result<bool, IpcError> {
    match &manager.inner {
        RemoteGatewayManagerInner::Daemon(client) => {
            match client.remote_revoke_device(&device_id).await {
                Ok(()) => Ok(true),
                Err(_) => Ok(false),
            }
        }
        RemoteGatewayManagerInner::State { state, .. } => state
            .auth_manager
            .revoke_device(&device_id)
            .map_err(|e| IpcError::internal(e.to_string())),
    }
}

/// Owner-only role change for a paired device. Remote devices use
/// `POST /api/v1/devices/{id}/permission`, which requires a Control caller and only downgrades.
#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_remote_device_set_permission(
    manager: State<'_, Arc<RemoteGatewayManager>>,
    device_id: String,
    permission: DevicePermission,
) -> Result<DeviceInfo, IpcError> {
    set_device_permission(&manager, device_id, permission).await
}

pub(crate) async fn set_device_permission(
    manager: &RemoteGatewayManager,
    device_id: String,
    permission: DevicePermission,
) -> Result<DeviceInfo, IpcError> {
    match &manager.inner {
        RemoteGatewayManagerInner::Daemon(client) => {
            client
                .remote_set_device_permission(&device_id, permission)
                .await
        }
        RemoteGatewayManagerInner::State { state, .. } => {
            let auth = Arc::clone(&state.auth_manager);
            crate::ipc::run_blocking(move || {
                auth.set_device_permission(&device_id, permission)
                    .map_err(|error| match error {
                        crate::remote::auth::PermissionChangeError::NotFound => IpcError::new(
                            crate::ipc::error::IpcErrorCode::NotFound,
                            error.to_string(),
                        ),
                        crate::remote::auth::PermissionChangeError::MachineRequiresControl => {
                            IpcError::new(
                                crate::ipc::error::IpcErrorCode::InvalidArgument,
                                error.to_string(),
                            )
                        }
                        crate::remote::auth::PermissionChangeError::Auth(_) => IpcError::new(
                            crate::ipc::error::IpcErrorCode::IoError,
                            error.to_string(),
                        ),
                    })
            })
            .await
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetActiveDesktopSelectionRequest {
    #[serde(default)]
    pub attention_inventory: Vec<RemoteWorktreeAttention>,
    #[serde(default)]
    pub session_attention: Vec<RemoteSessionAttention>,
    pub workspace_id: Option<String>,
    pub worktree_slug: Option<String>,
    pub worktree_label: Option<String>,
    pub session_id: Option<String>,
    #[serde(default, alias = "activeTabId")]
    pub tab_id: Option<String>,
    #[serde(default, alias = "tabs")]
    pub terminal_tabs: Vec<RemoteTerminalTabInfo>,
}

fn remote_terminal_tab_label(label: String) -> String {
    let trimmed = label.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('/')
        || trimmed.starts_with('\\')
        || trimmed.starts_with("~/")
        || trimmed.starts_with("~\\")
        || trimmed.starts_with("file:")
        || trimmed.as_bytes().get(1) == Some(&b':')
            && matches!(trimmed.as_bytes().first(), Some(b'A'..=b'Z' | b'a'..=b'z'))
    {
        "Terminal".to_string()
    } else {
        trimmed.to_string()
    }
}

fn sanitize_activity_state(state: Option<String>) -> Option<String> {
    let s = state?;
    match s.trim().to_ascii_lowercase().as_str() {
        "working" => Some("working".to_string()),
        "waiting" | "blocked" => Some("waiting".to_string()),
        "done" => Some("done".to_string()),
        _ => None,
    }
}

fn sanitize_agent_type(agent_type: Option<String>) -> Option<String> {
    let s = agent_type?;
    let trimmed = s.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || trimmed.starts_with('/')
        || trimmed.starts_with('\\')
        || trimmed.starts_with("~/")
        || trimmed.starts_with("~\\")
        || trimmed.starts_with("file:")
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || (trimmed.as_bytes().get(1) == Some(&b':')
            && matches!(trimmed.as_bytes().first(), Some(b'A'..=b'Z' | b'a'..=b'z')))
    {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Worktree slugs and branch labels legitimately contain `/` (`orca/<ws-id>/<slug>`), so this
/// rejects only filesystem-path leaks instead of every separator.
fn sanitize_worktree_text(value: Option<String>) -> Option<String> {
    let s = value?;
    let trimmed = s.trim();
    if trimmed.is_empty()
        || trimmed.len() > 128
        || trimmed.starts_with('/')
        || trimmed.starts_with('\\')
        || trimmed.starts_with("~/")
        || trimmed.starts_with("~\\")
        || trimmed.starts_with("file:")
        || (trimmed.as_bytes().get(1) == Some(&b':')
            && matches!(trimmed.as_bytes().first(), Some(b'A'..=b'Z' | b'a'..=b'z')))
    {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn sanitize_session_id(value: Option<String>) -> Option<String> {
    let s = value?;
    let trimmed = s.trim();
    if trimmed.is_empty() || trimmed.len() > 128 || trimmed.chars().any(char::is_control) {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// An exited pane's provider session, same shape a sessions row publishes. A path-like or
/// control-bearing id is dropped rather than failing the whole selection.
fn sanitize_published_provider_session(
    session: Option<crate::daemon::protocol::AgentProviderSession>,
) -> Option<crate::daemon::protocol::AgentProviderSession> {
    let session = session?;
    let id = session.id.trim();
    if !crate::agent_transcript::is_valid_session_id(id) {
        return None;
    }
    let transcript_path = session.transcript_path.as_deref().and_then(|path| {
        let trimmed = path.trim();
        if trimmed.is_empty() || trimmed.len() > 4096 || trimmed.chars().any(char::is_control) {
            return None;
        }
        let path = std::path::Path::new(trimmed);
        if !path.is_absolute()
            || path
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
        {
            return None;
        }
        Some(trimmed.to_string())
    });
    Some(crate::daemon::protocol::AgentProviderSession {
        key: session.key,
        id: id.to_string(),
        transcript_path,
        launcher: session.launcher,
    })
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_remote_set_active_selection<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    manager: State<'_, Arc<RemoteGatewayManager>>,
    request: SetActiveDesktopSelectionRequest,
) -> Result<(), IpcError> {
    let selection = if request.workspace_id.is_none()
        && request.worktree_slug.is_none()
        && request.worktree_label.is_none()
        && request.session_id.is_none()
        && request.tab_id.is_none()
        && request.terminal_tabs.is_empty()
        && request.attention_inventory.is_empty()
        && request.session_attention.is_empty()
    {
        None
    } else {
        Some(RemoteActiveDesktopSelection {
            attention_inventory: request
                .attention_inventory
                .into_iter()
                .map(|entry| RemoteWorktreeAttention {
                    workspace_id: entry.workspace_id,
                    worktree_slug: sanitize_worktree_text(entry.worktree_slug),
                    worktree_label: sanitize_worktree_text(entry.worktree_label),
                    state: sanitize_activity_state(entry.state),
                })
                .collect(),
            session_attention: request
                .session_attention
                .into_iter()
                .filter_map(|entry| {
                    Some(RemoteSessionAttention {
                        backend_session_id: sanitize_session_id(Some(entry.backend_session_id))?,
                        workspace_id: entry.workspace_id,
                        worktree_slug: sanitize_worktree_text(entry.worktree_slug),
                        state: sanitize_activity_state(Some(entry.state))
                            .filter(|state| state != "working")?,
                        agent_type: sanitize_agent_type(entry.agent_type),
                    })
                })
                .collect(),
            workspace_id: request.workspace_id,
            worktree_slug: request.worktree_slug,
            worktree_label: request.worktree_label,
            session_id: request.session_id,
            tab_id: request.tab_id,
            terminal_tabs: request
                .terminal_tabs
                .into_iter()
                .map(|tab| RemoteTerminalTabInfo {
                    id: tab.id,
                    label: remote_terminal_tab_label(tab.label),
                    activity_state: sanitize_activity_state(tab.activity_state),
                    agent_type: sanitize_agent_type(tab.agent_type),
                    worktree_slug: sanitize_worktree_text(tab.worktree_slug),
                    worktree_label: sanitize_worktree_text(tab.worktree_label),
                    session_id: sanitize_session_id(tab.session_id),
                    running: tab.running,
                    provider_session: sanitize_published_provider_session(tab.provider_session),
                })
                .collect(),
        })
    };
    match &manager.inner {
        RemoteGatewayManagerInner::Daemon(client) => {
            let path = crate::ipc::ssh::get_ssh_store_path(&app)?;
            client
                .remote_set_active_selection_with_ssh_store(selection, Some(path))
                .await
        }
        RemoteGatewayManagerInner::State { state, .. } => {
            *state.ssh_store_path.write() = Some(crate::ipc::ssh::get_ssh_store_path(&app)?);
            state.set_active_selection_opt(selection);
            Ok(())
        }
    }
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_remote_get_active_selection(
    manager: State<'_, Arc<RemoteGatewayManager>>,
) -> Result<Option<RemoteActiveDesktopSelection>, IpcError> {
    match &manager.inner {
        RemoteGatewayManagerInner::Daemon(client) => client.remote_get_active_selection().await,
        RemoteGatewayManagerInner::State { state, .. } => Ok(state.active_selection()),
    }
}

/// The desktop window's native focus, reported by the GUI. Phone pushes are held while it is
/// focused; the GUI re-reports while focused because a stale report counts as unfocused.
#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_remote_set_window_focused(
    manager: State<'_, Arc<RemoteGatewayManager>>,
    focused: bool,
) -> Result<(), IpcError> {
    match &manager.inner {
        RemoteGatewayManagerInner::Daemon(client) => {
            client.remote_set_window_focused(focused).await
        }
        RemoteGatewayManagerInner::State { state, .. } => {
            state.set_desktop_window_focused(focused);
            Ok(())
        }
    }
}

/// Mutes or unmutes phone push for one session (`<hostId>:<sessionId>`). The session still
/// shows in the panel; only its decision pushes stop.
#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_session_mute(
    manager: State<'_, Arc<RemoteGatewayManager>>,
    session_ref: String,
    muted: bool,
) -> Result<(), IpcError> {
    match &manager.inner {
        RemoteGatewayManagerInner::Daemon(client) => client.session_mute(&session_ref, muted).await,
        RemoteGatewayManagerInner::State { state, .. } => {
            state.set_session_push_muted(&session_ref, muted).await
        }
    }
}

fn get_local_ip() -> Option<String> {
    use std::net::UdpSocket;
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("8.8.8.8:80").ok()?;
    socket.local_addr().ok().map(|addr| addr.ip().to_string())
}
