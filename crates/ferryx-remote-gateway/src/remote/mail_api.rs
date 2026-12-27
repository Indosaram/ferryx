//! Owner-only remote Mail gateway (E2E Noise IK / authenticated loopback only).
//!
//! Exposes the daemon-owned mail store to the machine owner's paired phone or web client while
//! enforcing strict owner-only isolation:
//! - Mirror-scope and View-only devices are always refused (`403 MAIL_OWNER_ONLY`).
//! - Machine-to-machine peers (`account_machine_id.is_some()`) are always refused: mail belongs
//!   strictly to the owner's human-paired devices, never to peer fleet machines.
//! - Desktop local-filesystem methods (legacy DB import, OS file picker, system open/save) are
//!   refused over the remote API (`403 MAIL_REMOTE_FORBIDDEN`).
//! - Attachment downloads stream raw bytes strictly from `<data>/mail/AttachmentCache` using the
//!   shared canonical containment check (`daemon::mail_service::cached_attachment`) with zero host
//!   path disclosure and `X-Content-Type-Options: nosniff`.

use std::sync::Arc;

use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Query, State,
    },
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde::Deserialize;

use super::{
    auth::{DeviceAccessScope, DeviceInfo, DevicePermission},
    state::RemoteGatewayState,
};
pub use ferryx_daemon_client::remote::mail_api::MAIL_EVENTS_SOCKET_TARGET;

/// Body ceiling for `POST /api/v1/mail/call` (accommodates MIME attachments up to 25 MB base64).
pub const MAIL_CALL_BODY_MAX: usize = 32 * 1024 * 1024;

/// Maximum attachment size streamed over `GET /api/v1/mail/attachments/download` (64 MiB).
const MAX_DOWNLOAD_ATTACHMENT_BYTES: u64 = 64 * 1024 * 1024;

/// Whether `device` is an owner-paired human device allowed to access Mail.
///
/// Requires `Machine` scope, `Control` permission, and `account_machine_id.is_none()` so paired
/// fleet machines, mirror sessions, and view-only viewers are never offered or granted mail access.
pub fn is_mail_owner(device: &DeviceInfo) -> bool {
    device.access_scope == DeviceAccessScope::Machine
        && device.permission == DevicePermission::Control
        && device.account_machine_id.is_none()
}

/// Authenticates an HTTP mail request and enforces [`is_mail_owner`].
fn authenticate_mail_owner(
    state: &RemoteGatewayState,
    headers: &HeaderMap,
) -> Result<DeviceInfo, Response> {
    let device = super::server::authenticate_machine_request(state, headers)
        .map_err(|response| *response)?;
    if !is_mail_owner(&device) {
        return Err(super::server::machine_error(
            StatusCode::FORBIDDEN,
            crate::mail_service::MAIL_OWNER_ONLY,
        ));
    }
    Ok(device)
}

/// Refuses a remote mail route with `error`'s code, message, and details on the machine error envelope.
fn ipc_refusal(error: ferryx_foundation::ipc_error::IpcError) -> Response {
    use ferryx_foundation::ipc_error::IpcErrorCode as Code;
    let status = match &error.code {
        Code::InvalidArgument | Code::InvalidRequest | Code::InvalidPath => StatusCode::BAD_REQUEST,
        Code::PermissionDenied => StatusCode::FORBIDDEN,
        Code::NotFound
        | Code::WorkspaceNotFound
        | Code::WorktreeNotFound
        | Code::SessionNotFound => StatusCode::NOT_FOUND,
        Code::RequestConflict
        | Code::GitNothingToCommit
        | Code::GitPushRejected
        | Code::DirtyWorktree => StatusCode::CONFLICT,
        Code::Timeout | Code::OperationOutcomeUnknown => StatusCode::GATEWAY_TIMEOUT,
        Code::Custom(code)
            if code == crate::mail_service::MAIL_OWNER_ONLY || code == "MAIL_REMOTE_FORBIDDEN" =>
        {
            StatusCode::FORBIDDEN
        }
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    let details = match error.details {
        Some(serde_json::Value::Object(details)) => details,
        _ => serde_json::Map::new(),
    };
    super::server::machine_error_with_details(
        status,
        &error.code.to_string(),
        &error.message,
        details,
    )
}

/// Methods that touch the host's local filesystem or desktop OS shell and must never run remotely.
fn is_remote_forbidden_method(method: &str) -> bool {
    // Decision sync holds this machine's account session and hands out its key.
    method.starts_with("MailSync")
        || matches!(
            method,
            "MailImportLegacy"
                | "ImportLegacy"
                | "ImportLegacyMail"
                | "OpenAttachment"
                | "SaveAttachment"
                | "GetDownloadDir"
                | "PickAttachmentFile"
                | "MailOpenAttachment"
                | "MailSaveAttachment"
        )
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailCallRequest {
    method: String,
    #[serde(default)]
    args: serde_json::Value,
}

/// `POST /api/v1/mail/call` — runs one mail RPC method in the daemon-owned mail service.
pub async fn http_call(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: Result<Json<MailCallRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    if let Err(refusal) = authenticate_mail_owner(&state, &headers) {
        return refusal;
    }
    let Json(req) = match body {
        Ok(parsed) => parsed,
        Err(_) => {
            return super::server::machine_error(StatusCode::BAD_REQUEST, "INVALID_REQUEST");
        }
    };
    if req.method.trim().is_empty() {
        return super::server::machine_error(StatusCode::BAD_REQUEST, "INVALID_REQUEST");
    }
    if is_remote_forbidden_method(&req.method) {
        return super::server::machine_error(StatusCode::FORBIDDEN, "MAIL_REMOTE_FORBIDDEN");
    }
    match crate::mail_service::mail_gateway_service()
        .call(&req.method, req.args)
        .await
    {
        Ok(value) => (
            StatusCode::OK,
            Json(serde_json::json!({ "ok": true, "value": value })),
        )
            .into_response(),
        Err(error) => ipc_refusal(error),
    }
}

/// `GET /api/v1/mail/status` — read-only store status without creating `mail.db` or prompting keystore.
pub async fn http_status(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
) -> Response {
    if let Err(refusal) = authenticate_mail_owner(&state, &headers) {
        return refusal;
    }
    let status = crate::mail_service::mail_gateway_service().status().await;
    (StatusCode::OK, Json(status)).into_response()
}

/// Runs a selection file change on a blocking worker.
async fn watcher_write(
    write: impl FnOnce() -> std::io::Result<()> + Send + 'static,
) -> Result<(), ferryx_foundation::ipc_error::IpcError> {
    ferryx_foundation::blocking::run_blocking(move || {
        write().map_err(|error| ferryx_foundation::ipc_error::IpcError::internal(error.to_string()))
    })
    .await
}

/// `PUT /api/v1/mail/watcher` — this computer watches one account for the calling phone. The
/// account must be set up here and the phone must have registered its push seal key.
pub(super) async fn http_watcher_select(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    Json(request): Json<crate::daemon::mail_watcher_host::HostWatchRequest>,
) -> Response {
    use crate::daemon::mail_watcher_host as host;
    let device = match authenticate_mail_owner(&state, &headers) {
        Ok(device) => device,
        Err(refusal) => return refusal,
    };
    let refuse = |code| super::server::machine_error(StatusCode::CONFLICT, code);
    let Some(path) = host::store_path(&state) else {
        return refuse("MAIL_WATCHER_UNAVAILABLE");
    };
    if state.push.store.device_seal_key(&device.id).is_none() {
        return refuse("MAIL_SEAL_KEY_MISSING");
    }
    let accounts = match crate::mail_service::mail_gateway_service().accounts().await {
        Ok(accounts) => accounts,
        Err(error) => return ipc_refusal(error),
    };
    let known = accounts
        .iter()
        .map(|(id, email)| (id.as_str(), email.as_str()));
    let Some(account_id) = host::account_for_email(known, &request.account_email) else {
        return refuse("MAIL_ACCOUNT_NOT_READY");
    };
    let Some(watch) = host::HostWatch::new(&device.id, &account_id, request) else {
        return super::server::machine_error(StatusCode::BAD_REQUEST, "INVALID_REQUEST");
    };
    match watcher_write(move || host::select(&path, watch)).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => ipc_refusal(error),
    }
}

/// `DELETE /api/v1/mail/watcher/{handle}` — the calling phone's selection ends.
pub(super) async fn http_watcher_revoke(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    axum::extract::Path(handle): axum::extract::Path<String>,
) -> Response {
    use crate::daemon::mail_watcher_host as host;
    let device = match authenticate_mail_owner(&state, &headers) {
        Ok(device) => device,
        Err(refusal) => return refusal,
    };
    let Some(path) = host::store_path(&state) else {
        return StatusCode::NO_CONTENT.into_response();
    };
    match watcher_write(move || host::revoke(&path, &device.id, &handle)).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => ipc_refusal(error),
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailEventsQuery {
    ticket: Option<String>,
    #[serde(default)]
    passive: bool,
}

/// `GET /api/v1/mail/events` — authenticated WebSocket streaming `ferryx_mail_proto::MailEvent` JSON.
pub async fn ws_events(
    ws: WebSocketUpgrade,
    Query(query): Query<MailEventsQuery>,
    headers: HeaderMap,
    State(state): State<Arc<RemoteGatewayState>>,
) -> Result<Response, (StatusCode, String)> {
    let device = super::server::machine_socket_device(
        &state,
        &headers,
        query.ticket.as_deref(),
        None,
        MAIL_EVENTS_SOCKET_TARGET,
    )
    .await?;
    if !is_mail_owner(&device) {
        return Err((
            StatusCode::FORBIDDEN,
            crate::mail_service::MAIL_OWNER_ONLY.into(),
        ));
    }
    let mut revocation = state
        .auth_manager
        .device_revocation(&device.id)
        .map_err(|_| (StatusCode::UNAUTHORIZED, "Invalid or revoked token".into()))?;
    let passive = query.passive;
    Ok(ws.on_upgrade(move |socket| async move {
        tokio::select! {
            biased;
            _ = revocation.wait_for(|revoked| *revoked) => {},
            _ = serve_mail_events(socket, passive) => {},
        }
    }))
}

async fn serve_mail_events(mut socket: WebSocket, passive: bool) {
    let sender = if passive {
        crate::mail_service::mail_gateway_service()
            .wait_until_opened()
            .await
    } else {
        match crate::mail_service::mail_gateway_service()
            .ensure_open()
            .await
        {
            Ok(sender) => sender,
            Err(_) => {
                let _ = futures_util::SinkExt::close(&mut socket).await;
                return;
            }
        }
    };
    let mut rx = sender.subscribe();
    loop {
        tokio::select! {
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Ping(payload))) => {
                        if socket.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    Some(Ok(_)) => {}
                }
            }
            event = rx.recv() => {
                match event {
                    Ok(mail_event) => {
                        if let Ok(json) = serde_json::to_string(&mail_event) {
                            if socket.send(Message::Text(json.into())).await.is_err() {
                                break;
                            }
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        let resync = ferryx_mail_proto::MailEvent::AccountsChanged {
                            account_id: String::new(),
                        };
                        if let Ok(json) = serde_json::to_string(&resync) {
                            if socket.send(Message::Text(json.into())).await.is_err() {
                                break;
                            }
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
    let _ = futures_util::SinkExt::close(&mut socket).await;
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentDownloadQuery {
    token: String,
    filename: Option<String>,
}

/// Strips control characters, quotes, and path separators from an attachment download filename.
fn sanitize_download_filename(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned: String = base
        .chars()
        .filter(|c| !c.is_control() && *c != '"' && *c != '\'' && *c != ';')
        .collect();
    let trimmed = cleaned.trim().trim_matches('.');
    if trimmed.is_empty() {
        "attachment".to_string()
    } else {
        trimmed.chars().take(180).collect()
    }
}

/// `GET /api/v1/mail/attachments/download?token=...&filename=...` — streams cached attachment bytes.
pub async fn http_download_attachment(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    Query(query): Query<AttachmentDownloadQuery>,
) -> Response {
    if let Err(refusal) = authenticate_mail_owner(&state, &headers) {
        return refusal;
    }
    let token = query.token;
    let resolved = match ferryx_foundation::blocking::run_blocking(move || {
        let file = crate::mail_service::mail_gateway_service().cached_attachment(&token)?;
        let meta = std::fs::metadata(&file).map_err(|error| {
            ferryx_foundation::ipc_error::IpcError::new(
                ferryx_foundation::ipc_error::IpcErrorCode::IoError,
                error.to_string(),
            )
        })?;
        if meta.len() > MAX_DOWNLOAD_ATTACHMENT_BYTES {
            return Err(ferryx_foundation::ipc_error::IpcError::new(
                ferryx_foundation::ipc_error::IpcErrorCode::InvalidArgument,
                "attachment exceeds remote download limit",
            ));
        }
        let fallback_name = file
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "attachment".into());
        let bytes = std::fs::read(&file).map_err(|error| {
            ferryx_foundation::ipc_error::IpcError::new(
                ferryx_foundation::ipc_error::IpcErrorCode::IoError,
                error.to_string(),
            )
        })?;
        Ok((bytes, fallback_name))
    })
    .await
    {
        Ok(pair) => pair,
        Err(error) => return ipc_refusal(error),
    };

    let (bytes, fallback_name) = resolved;
    let safe_name = sanitize_download_filename(query.filename.as_deref().unwrap_or(&fallback_name));
    let disposition = format!("attachment; filename=\"{safe_name}\"");

    let mut response = (StatusCode::OK, bytes).into_response();
    let resp_headers = response.headers_mut();
    resp_headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    resp_headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    resp_headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Ok(value) = HeaderValue::from_str(&disposition) {
        resp_headers.insert(header::CONTENT_DISPOSITION, value);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(
        scope: DeviceAccessScope,
        permission: DevicePermission,
        account_machine_id: Option<&str>,
    ) -> DeviceInfo {
        DeviceInfo {
            id: "dev-1".into(),
            name: "Test Device".into(),
            permission,
            access_scope: scope,
            created_at: 0,
            last_seen_at: 0,
            revoked: false,
            installation_id: None,
            attach_public_key: None,
            account_machine_id: account_machine_id.map(str::to_string),
            ssh_login_grant: false,
        }
    }

    #[test]
    fn owner_gate_allows_only_machine_control_non_peer_devices() {
        assert!(is_mail_owner(&device(
            DeviceAccessScope::Machine,
            DevicePermission::Control,
            None,
        )));
        assert!(!is_mail_owner(&device(
            DeviceAccessScope::Machine,
            DevicePermission::View,
            None,
        )));
        assert!(!is_mail_owner(&device(
            DeviceAccessScope::Mirror,
            DevicePermission::Control,
            None,
        )));
        assert!(!is_mail_owner(&device(
            DeviceAccessScope::Machine,
            DevicePermission::Control,
            Some("peer-machine-1"),
        )));
    }

    #[test]
    fn remote_forbidden_methods_are_refused() {
        assert!(is_remote_forbidden_method("MailImportLegacy"));
        assert!(is_remote_forbidden_method("MailSyncRecovery"));
        assert!(is_remote_forbidden_method("OpenAttachment"));
        assert!(is_remote_forbidden_method("SaveAttachment"));
        assert!(!is_remote_forbidden_method("ListAccounts"));
        assert!(!is_remote_forbidden_method("SendEmail"));
    }

    #[test]
    fn sanitize_download_filename_strips_header_injection_and_path_separators() {
        assert_eq!(sanitize_download_filename("../../etc/passwd"), "passwd");
        assert_eq!(
            sanitize_download_filename("report.pdf\"\r\nX-Inject: 1"),
            "report.pdfX-Inject: 1"
        );
        assert_eq!(sanitize_download_filename("..."), "attachment");
    }
}
