#[cfg(feature = "desktop")]
use crate::ipc::remote::{RemoteGatewayManager, RemoteGatewayStatusResponse};
use crate::ipc::{IpcError, IpcErrorCode};
#[cfg(feature = "desktop")]
use crate::remote::web_login::{
    web_login_launch_url, TicketMintError, WebLoginService, LOCAL_DESKTOP_DEVICE_ID,
};
#[cfg(feature = "desktop")]
use serde::Serialize;
#[cfg(feature = "desktop")]
use std::sync::Arc;
#[cfg(feature = "desktop")]
use tauri::State;

fn invalid_request(message: &str) -> IpcError {
    IpcError::new(IpcErrorCode::InvalidRequest, message)
}

#[cfg(feature = "desktop")]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenInBrowserResponse {
    /// When the one-time ticket in the opened URL stops being redeemable. The ticket itself is
    /// never returned to the renderer.
    pub expires_at_ms: u64,
}

/// The loopback port a local browser can reach the running gateway on.
#[cfg(feature = "desktop")]
fn loopback_browser_port(status: &RemoteGatewayStatusResponse) -> Result<u16, IpcError> {
    if !status.enabled {
        return Err(invalid_request(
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
#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_remote_open_in_browser(
    web_login: State<'_, Arc<WebLoginService>>,
    manager: State<'_, Arc<RemoteGatewayManager>>,
) -> Result<OpenInBrowserResponse, IpcError> {
    let status = crate::ipc::remote::cmd_remote_status(manager).await?;
    let port = loopback_browser_port(&status)?;
    let minted = web_login
        .mint_ticket(LOCAL_DESKTOP_DEVICE_ID, port)
        .map_err(|error| match error {
            TicketMintError::TooManyPending => IpcError::internal(
                "Too many browser sign-in links are pending. Wait a minute and try again.",
            ),
        })?;
    let expires_at_ms = minted.expires_at_ms;
    let launch_url = web_login_launch_url(port, &minted.ticket);
    crate::ipc::run_blocking(move || launch_url_in_default_browser(&launch_url)).await?;
    Ok(OpenInBrowserResponse { expires_at_ms })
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
