#[cfg(feature = "desktop")]
use crate::daemon::client::DaemonClient;
#[cfg(feature = "desktop")]
use crate::ipc::remote::{RemoteGatewayManager, RemoteGatewayStatusResponse};
use crate::ipc::{IpcError, IpcErrorCode};
#[cfg(feature = "desktop")]
use crate::remote::auth::{AuthManager, DevicePermission};
#[cfg(feature = "desktop")]
use crate::remote::state::RemoteGatewayState;
#[cfg(feature = "desktop")]
use crate::remote::web_login::{web_login_launch_url, TicketMintError, WEB_LOGIN_TICKET_PATH};
#[cfg(feature = "desktop")]
use serde::{Deserialize, Serialize};
#[cfg(feature = "desktop")]
use std::sync::Arc;
#[cfg(feature = "desktop")]
use std::time::Duration;
#[cfg(feature = "desktop")]
use tauri::State;

fn invalid_request(message: &str) -> IpcError {
    IpcError::new(IpcErrorCode::InvalidRequest, message)
}

/// The paired device every browser session this desktop opens acts as.
#[cfg(feature = "desktop")]
const BROWSER_DEVICE_NAME: &str = "Browser on this computer";

/// Bound on each loopback request to the gateway.
#[cfg(feature = "desktop")]
const GATEWAY_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// The gateway route that redeems a pairing code for a device bearer.
#[cfg(feature = "desktop")]
const PAIR_EXCHANGE_PATH: &str = "/api/v1/pair/exchange";

/// The bearer of [`BROWSER_DEVICE_NAME`], held in memory only. When it is lost or no longer
/// accepted, a fresh device is paired and the earlier one revoked.
#[cfg(feature = "desktop")]
static BROWSER_DEVICE_TOKEN: parking_lot::Mutex<Option<String>> = parking_lot::Mutex::new(None);

#[cfg(feature = "desktop")]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenInBrowserResponse {
    /// When the one-time ticket in the opened URL stops being redeemable. The ticket itself is
    /// never returned to the renderer.
    pub expires_at_ms: u64,
}

/// A one-time login ticket the gateway minted. The ticket is a bearer secret, so no `Debug`.
#[cfg(feature = "desktop")]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BrowserTicket {
    ticket: String,
    expires_at_ms: u64,
}

/// The body of `POST /api/v1/pair/exchange`. It carries the pairing code, so no `Debug`.
#[cfg(feature = "desktop")]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PairRequest<'a> {
    code: &'a str,
    device_name: &'a str,
}

/// The part of the pair exchange answer this client reads. A bearer secret, so no `Debug`.
#[cfg(feature = "desktop")]
#[derive(Deserialize)]
struct PairedBrowser {
    token: String,
}

/// No gateway on this computer can redeem a browser sign-in ticket.
#[cfg(feature = "desktop")]
fn gateway_not_running(message: &str) -> IpcError {
    IpcError::new(IpcErrorCode::HostUnavailable, message)
        .with_details(serde_json::json!({ "reason": "REMOTE_GATEWAY_NOT_RUNNING" }))
}

#[cfg(feature = "desktop")]
fn gateway_unreachable(_: reqwest::Error) -> IpcError {
    gateway_not_running("Could not reach the remote gateway on this computer.")
}

#[cfg(feature = "desktop")]
fn too_many_pending() -> IpcError {
    IpcError::new(
        IpcErrorCode::RateLimited,
        "Too many browser sign-in links are pending. Wait a minute and try again.",
    )
}

/// The loopback port a local browser can reach the running gateway on.
#[cfg(feature = "desktop")]
fn loopback_browser_port(status: &RemoteGatewayStatusResponse) -> Result<u16, IpcError> {
    if !status.enabled {
        return Err(gateway_not_running(
            "Remote access is off. Turn it on before opening the browser client.",
        ));
    }
    match status
        .bound_address
        .as_deref()
        .and_then(|address| address.parse::<std::net::SocketAddr>().ok())
    {
        Some(address) if address.ip().is_loopback() || address.ip().is_unspecified() => {
            Ok(address.port())
        }
        Some(_) => Err(invalid_request(
            "The gateway is not listening on this computer's loopback address.",
        )),
        None => Ok(status.port),
    }
}

/// Opens the local remote web client in the default browser, signed in through a one-time
/// loopback ticket carried in the URL fragment.
///
/// The ticket is minted by the gateway that will redeem it: through its own loopback ticket route
/// when the daemon hosts it, or directly on the shared service when this process does. A ticket
/// from any other service would be unredeemable.
#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_remote_open_in_browser(
    manager: State<'_, Arc<RemoteGatewayManager>>,
) -> Result<OpenInBrowserResponse, IpcError> {
    let gateway = Arc::clone(manager.inner());
    let status = crate::ipc::remote::cmd_remote_status(manager).await?;
    let port = loopback_browser_port(&status)?;
    let minted = match gateway.state() {
        Some(state) => mint_in_process(state, port).await?,
        None => mint_through_gateway(&gateway, port).await?,
    };
    let launch_url = web_login_launch_url(port, &minted.ticket);
    crate::ipc::run_blocking(move || launch_url_in_default_browser(&launch_url)).await?;
    Ok(OpenInBrowserResponse {
        expires_at_ms: minted.expires_at_ms,
    })
}

/// Mints on the web login service of the gateway this process hosts.
#[cfg(feature = "desktop")]
async fn mint_in_process(
    state: &Arc<RemoteGatewayState>,
    port: u16,
) -> Result<BrowserTicket, IpcError> {
    let service = crate::remote::server::shared_web_login_service().ok_or_else(|| {
        gateway_not_running("The remote gateway on this computer has not enabled browser sign-in.")
    })?;
    let auth = Arc::clone(&state.auth_manager);
    let device_id = crate::ipc::run_blocking(move || in_process_browser_device(&auth)).await?;
    let minted = service
        .mint_ticket(&device_id, port)
        .map_err(|TicketMintError::TooManyPending| too_many_pending())?;
    Ok(BrowserTicket {
        ticket: minted.ticket,
        expires_at_ms: minted.expires_at_ms,
    })
}

/// The id of the browser device in `auth`, pairing a fresh one (and revoking the earlier one)
/// when the held bearer no longer validates. Blocking: the device store persists to disk.
#[cfg(feature = "desktop")]
fn in_process_browser_device(auth: &AuthManager) -> Result<String, IpcError> {
    let held = BROWSER_DEVICE_TOKEN.lock().clone();
    if let Some(device) = held.and_then(|token| auth.validate_token(&token).ok()) {
        return Ok(device.id);
    }
    for device in auth.list_devices() {
        if device.name == BROWSER_DEVICE_NAME {
            auth.revoke_device(&device.id).map_err(IpcError::internal)?;
        }
    }
    let code = auth.create_pairing_code(DevicePermission::Control);
    let (token, device) = auth
        .exchange_pairing_code(&code, BROWSER_DEVICE_NAME)
        .map_err(IpcError::internal)?;
    *BROWSER_DEVICE_TOKEN.lock() = Some(token);
    Ok(device.id)
}

/// Mints through the daemon-hosted gateway's own loopback ticket route, as the browser device.
#[cfg(feature = "desktop")]
async fn mint_through_gateway(
    gateway: &RemoteGatewayManager,
    port: u16,
) -> Result<BrowserTicket, IpcError> {
    let daemon = gateway
        .daemon_client()
        .ok_or_else(|| gateway_not_running("No remote gateway is running on this computer."))?;
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(GATEWAY_REQUEST_TIMEOUT)
        .no_proxy()
        .build()
        .map_err(|_| IpcError::internal("Could not prepare the remote gateway request"))?;
    let base = format!("http://127.0.0.1:{port}");
    let held = BROWSER_DEVICE_TOKEN.lock().clone();
    if let Some(token) = held {
        if let Some(ticket) = request_ticket(&http, &base, &token).await? {
            return Ok(ticket);
        }
    }
    let token = pair_browser_device(daemon, &http, &base).await?;
    let ticket = request_ticket(&http, &base, &token).await?.ok_or_else(|| {
        IpcError::new(
            IpcErrorCode::Unauthorized,
            "The remote gateway refused the browser device it just paired.",
        )
    })?;
    *BROWSER_DEVICE_TOKEN.lock() = Some(token);
    Ok(ticket)
}

/// `POST /api/v1/web-login/ticket` as the device `token` authenticates; `None` when the gateway
/// no longer accepts the token.
#[cfg(feature = "desktop")]
async fn request_ticket(
    http: &reqwest::Client,
    base: &str,
    token: &str,
) -> Result<Option<BrowserTicket>, IpcError> {
    let response = http
        .post(format!("{base}{WEB_LOGIN_TICKET_PATH}"))
        .bearer_auth(token)
        .send()
        .await
        .map_err(gateway_unreachable)?;
    match response.status() {
        reqwest::StatusCode::UNAUTHORIZED => Ok(None),
        reqwest::StatusCode::TOO_MANY_REQUESTS => Err(too_many_pending()),
        status if status.is_success() => response
            .json::<BrowserTicket>()
            .await
            .map(Some)
            .map_err(gateway_unreachable),
        status => Err(IpcError::internal(format!(
            "The remote gateway refused the browser sign-in link ({status})"
        ))),
    }
}

/// Pairs a fresh browser device with the daemon's gateway and returns its bearer, revoking any
/// earlier browser device whose bearer this process no longer holds.
#[cfg(feature = "desktop")]
async fn pair_browser_device(
    daemon: &DaemonClient,
    http: &reqwest::Client,
    base: &str,
) -> Result<String, IpcError> {
    for device in daemon.remote_list_devices().await? {
        if device.name == BROWSER_DEVICE_NAME {
            daemon.remote_revoke_device(&device.id).await?;
        }
    }
    let code = daemon
        .remote_create_pairing_code(Some(DevicePermission::Control))
        .await?;
    let response = http
        .post(format!("{base}{PAIR_EXCHANGE_PATH}"))
        .json(&PairRequest {
            code: &code,
            device_name: BROWSER_DEVICE_NAME,
        })
        .send()
        .await
        .map_err(gateway_unreachable)?;
    let status = response.status();
    if !status.is_success() {
        return Err(IpcError::internal(format!(
            "The remote gateway refused to pair the browser ({status})"
        )));
    }
    let paired: PairedBrowser = response.json().await.map_err(gateway_unreachable)?;
    Ok(paired.token)
}

/// Opens `url` in the OS default browser: `open` on macOS, `xdg-open` (or `gio open`) on Linux
/// and `ShellExecuteW` on Windows, which never routes the URL through `cmd` parsing.
///
/// Only loopback `http://` URLs are accepted, so this cannot be turned into a generic opener.
/// Blocking: call it through `crate::ipc::run_blocking`.
pub fn launch_url_in_default_browser(url: &str) -> Result<(), IpcError> {
    let parsed = url::Url::parse(url)
        .map_err(|_| invalid_request("Browser launch URL is not a valid URL"))?;
    let loopback_host = match parsed.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    };
    if parsed.scheme() != "http" || !loopback_host || parsed.query().is_some() {
        return Err(invalid_request(
            "Browser launch URL must be a loopback http:// URL without a query string",
        ));
    }
    open_url(url)
}

#[cfg(feature = "desktop")]
fn open_url(url: &str) -> Result<(), IpcError> {
    crate::ipc::browser::open_system_target(std::ffi::OsStr::new(url))
}

#[cfg(not(feature = "desktop"))]
fn open_url(url: &str) -> Result<(), IpcError> {
    #[cfg(target_os = "macos")]
    let mut command = std::process::Command::new("open");
    #[cfg(target_os = "windows")]
    let mut command = {
        let mut command = std::process::Command::new("cmd");
        command.args(["/C", "start", ""]);
        command
    };
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let mut command = std::process::Command::new("xdg-open");
    let status = command
        .arg(url)
        .status()
        .map_err(|error| IpcError::internal(format!("could not start the browser: {error}")))?;
    if status.success() {
        Ok(())
    } else {
        Err(IpcError::internal(format!(
            "browser opener exited with {status}"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launcher_refuses_non_loopback_or_query_urls() {
        for url in [
            "https://127.0.0.1:47123/__ferryx/web#ticket=x",
            "http://evil.example:47123/__ferryx/web#ticket=x",
            "http://localhost:47123/__ferryx/web#ticket=x",
            "http://127.0.0.1:47123/__ferryx/web?ticket=x",
            "file:///etc/passwd",
            "not a url",
        ] {
            assert!(launch_url_in_default_browser(url).is_err(), "{url}");
        }
    }
}
