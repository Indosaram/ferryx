//! Authenticated generic TCP port forwarding (`ssh -L` equivalent) over the remote gateway.
//!
//! `GET /api/v1/tunnel/tcp?host=<target>&port=<port>` upgrades over the paired E2E Noise
//! tunnel (or direct adapter), authorizes `Machine` + `Control` + active revocation,
//! connects to the target TCP endpoint from the host, and copies bytes bidirectionally.
//! Preview forwards accept only literal loopback addresses. Generic non-preview CLI and
//! paired-desktop forwards with full `Machine` + `Control` credentials retain their broader
//! host contract separately.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;

use axum::extract::ws::WebSocket;
use axum::extract::{Query, State, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use serde::Deserialize;

use super::auth::{DeviceAccessScope, DevicePermission};
use super::state::RemoteGatewayState;
pub use ferryx_daemon_client::remote::tcp_forward::{
    validate_forward_target, PREVIEW_FORWARD_TARGET, TCP_FORWARD_CAPABILITY, TCP_FORWARD_TARGET,
};

pub const PREVIEW_FORWARD_CAPABILITY: &str = "preview_loopback_v1";
#[derive(Debug, Deserialize)]
pub struct TcpForwardQuery {
    #[serde(default)]
    host: Option<String>,
    port: u16,
    #[serde(default)]
    preview: bool,
    #[serde(default)]
    ticket: Option<String>,
    #[serde(default)]
    token: Option<String>,
}

/// Parses only canonical loopback literals; no hostname resolution is permitted.
pub fn validate_preview_target(host: Option<&str>, port: u16) -> Result<SocketAddr, &'static str> {
    if port == 0 {
        return Err("Target port must be between 1 and 65535");
    }
    let trimmed = host.map(str::trim).unwrap_or("127.0.0.1");
    let literal = match trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        Some("::1") => "::1",
        Some(_) => return Err("Preview target must be a canonical loopback literal"),
        None => trimmed,
    };
    if literal != "127.0.0.1" && literal != "::1" {
        return Err("Preview target must be a canonical loopback literal");
    }
    let ip = literal
        .parse::<IpAddr>()
        .map_err(|_| "Invalid preview target")?;
    if ip != IpAddr::V4(Ipv4Addr::LOCALHOST) && ip != IpAddr::V6(Ipv6Addr::LOCALHOST) {
        return Err("Preview target must be a canonical loopback literal");
    }
    Ok(SocketAddr::new(ip, port))
}

pub async fn ws_tcp_forward_handler(
    ws: WebSocketUpgrade,
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    Query(query): Query<TcpForwardQuery>,
) -> Result<Response, (StatusCode, String)> {
    let expected_target = if query.preview {
        PREVIEW_FORWARD_TARGET
    } else {
        TCP_FORWARD_TARGET
    };
    let device = super::server::machine_socket_device(
        &state,
        &headers,
        query.ticket.as_deref(),
        query.token.as_deref(),
        expected_target,
    )
    .await?;
    if device.access_scope != DeviceAccessScope::Machine
        || device.permission != DevicePermission::Control
    {
        return Err((StatusCode::FORBIDDEN, "MACHINE_ACCESS_REQUIRED".into()));
    }
    let mut revocation = state
        .auth_manager
        .device_revocation(&device.id)
        .map_err(|_| (StatusCode::UNAUTHORIZED, "Invalid or revoked token".into()))?;
    let preview_target = if query.preview {
        Some(
            validate_preview_target(query.host.as_deref(), query.port)
                .map_err(|msg| (StatusCode::BAD_REQUEST, msg.into()))?,
        )
    } else {
        None
    };
    let (target_host, target_port) = match preview_target {
        Some(addr) => (addr.ip().to_string(), addr.port()),
        None => validate_forward_target(query.host.as_deref(), query.port)
            .map_err(|msg| (StatusCode::BAD_REQUEST, msg.into()))?,
    };

    let tcp_stream = match tokio::time::timeout(std::time::Duration::from_secs(10), async {
        match preview_target {
            Some(addr) => tokio::net::TcpStream::connect(addr).await,
            None => tokio::net::TcpStream::connect((target_host.as_str(), target_port)).await,
        }
    })
    .await
    {
        Ok(Ok(stream)) => stream,
        Ok(Err(err)) => {
            return Err((
                StatusCode::BAD_GATEWAY,
                format!("Failed to connect to {target_host}:{target_port}: {err}"),
            ));
        }
        Err(_) => {
            return Err((
                StatusCode::GATEWAY_TIMEOUT,
                format!("Timed out connecting to {target_host}:{target_port}"),
            ));
        }
    };
    let _ = tcp_stream.set_nodelay(true);

    Ok(ws.on_upgrade(move |socket| async move {
        tokio::select! {
            biased;
            _ = revocation.wait_for(|revoked| *revoked) => {},
            _ = serve(socket, tcp_stream) => {},
        }
    }))
}

async fn serve(socket: WebSocket, mut tcp_stream: tokio::net::TcpStream) {
    let mut socket = super::attach_router::AxumWebSocketStream::new(socket);
    let _ = tokio::io::copy_bidirectional(&mut socket, &mut tcp_stream).await;
}

#[cfg(test)]
mod tests {
    use super::*;


    #[test]
    fn preview_target_accepts_only_canonical_loopback_literals() {
        for (host, expected) in [
            (None, "127.0.0.1:1"),
            (Some("127.0.0.1"), "127.0.0.1:1"),
            (Some("::1"), "[::1]:1"),
            (Some("[::1]"), "[::1]:1"),
            (Some(" ::1 "), "[::1]:1"),
        ] {
            assert_eq!(
                validate_preview_target(host, 1).unwrap().to_string(),
                expected
            );
        }
        assert_eq!(
            validate_preview_target(None, u16::MAX).unwrap().port(),
            u16::MAX
        );
        assert!(validate_preview_target(None, 0).is_err());
        for host in [
            "",
            "localhost",
            "example.com",
            "0.0.0.0",
            "169.254.169.254",
            "10.0.0.1",
            "0x7f000001",
            "2130706433",
            "0177.0.0.1",
            "127.1",
            "127.0.0.2",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "0:0:0:0:0:0:0:1",
            "[127.0.0.1]",
            "[::ffff:127.0.0.1]",
            "[[::1]]",
            "[::1]junk",
            "[::1",
            "::1]",
        ] {
            assert!(validate_preview_target(Some(host), 8080).is_err(), "{host}");
        }
    }

}
