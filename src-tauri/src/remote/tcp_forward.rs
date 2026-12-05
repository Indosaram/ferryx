//! Authenticated generic TCP port forwarding (`ssh -L` equivalent) over the remote gateway.
//!
//! `GET /api/v1/tunnel/tcp?host=<target>&port=<port>` upgrades over the paired E2E Noise
//! tunnel (or direct adapter), authorizes `Machine` + `Control` + active revocation,
//! connects to the target TCP endpoint from the host, and copies bytes bidirectionally.

use std::sync::Arc;

use axum::extract::ws::WebSocket;
use axum::extract::{Query, State, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use serde::Deserialize;

use super::auth::{DeviceAccessScope, DevicePermission};
use super::state::RemoteGatewayState;

pub const TCP_FORWARD_CAPABILITY: &str = "tcp_forward_v1";
pub const TCP_FORWARD_TARGET: &str = "/api/v1/tunnel/tcp";

#[derive(Debug, Deserialize)]
pub(super) struct TcpForwardQuery {
    #[serde(default)]
    host: Option<String>,
    port: u16,
    #[serde(default)]
    ticket: Option<String>,
    #[serde(default)]
    token: Option<String>,
}

fn is_loopback_host(host: &str) -> bool {
    let normalized = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    if normalized == "localhost" {
        return true;
    }
    normalized
        .parse::<std::net::IpAddr>()
        .map_or(false, |ip| ip.is_loopback())
}

fn allow_non_loopback_forward() -> bool {
    matches!(
        std::env::var("FERRYX_ALLOW_NON_LOOPBACK_TCP_FORWARD")
            .ok()
            .as_deref(),
        Some("1") | Some("true")
    )
}

pub fn validate_forward_target(host: Option<&str>, port: u16) -> Result<(String, u16), &'static str> {
    if port == 0 {
        return Err("Target port must be between 1 and 65535");
    }
    let trimmed = host.map(str::trim).filter(|s| !s.is_empty()).unwrap_or("127.0.0.1");
    if trimmed.len() > 255 || trimmed.bytes().any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return Err("Invalid target host");
    }
    Ok((trimmed.to_owned(), port))
}

fn validate_server_forward_policy(host: &str) -> Result<(), &'static str> {
    if !is_loopback_host(host) && !allow_non_loopback_forward() {
        return Err("Only loopback targets are allowed for TCP forwarding by default");
    }
    Ok(())
}

pub(super) async fn ws_tcp_forward_handler(
    ws: WebSocketUpgrade,
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    Query(query): Query<TcpForwardQuery>,
) -> Result<Response, (StatusCode, String)> {
    let token = match query.ticket.as_deref() {
        Some(ticket) => super::server::consume_socket_ticket(&state, ticket, TCP_FORWARD_TARGET),
        None => super::server::extract_token(&headers).or_else(|| query.token.clone()),
    }
    .ok_or((StatusCode::UNAUTHORIZED, "Missing auth token".into()))?;
    let device = state
        .auth_manager
        .validate_token(&token)
        .map_err(|_| (StatusCode::UNAUTHORIZED, "Invalid or revoked token".into()))?;
    if device.access_scope != DeviceAccessScope::Machine
        || device.permission != DevicePermission::Control
    {
        return Err((StatusCode::FORBIDDEN, "MACHINE_ACCESS_REQUIRED".into()));
    }
    let mut revocation = state
        .auth_manager
        .device_revocation(&device.id)
        .map_err(|_| (StatusCode::UNAUTHORIZED, "Invalid or revoked token".into()))?;
    let (target_host, target_port) = validate_forward_target(query.host.as_deref(), query.port)
        .map_err(|msg| (StatusCode::BAD_REQUEST, msg.into()))?;
    validate_server_forward_policy(&target_host)
        .map_err(|msg| (StatusCode::FORBIDDEN, msg.into()))?;

    let tcp_stream = match tokio::time::timeout(
        std::time::Duration::from_secs(10),
        tokio::net::TcpStream::connect((target_host.as_str(), target_port)),
    )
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
    use crate::remote::server::machine_input_fixture::{Fixture, DEADLINE};
    use futures_util::{SinkExt, StreamExt};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Error as WsError, Message};

    #[tokio::test]
    async fn tcp_forward_validates_auth_and_bridges_bidirectional_bytes() {
        assert!(validate_forward_target(Some("127.0.0.1"), 0).is_err());
        assert!(validate_forward_target(Some("bad host"), 8080).is_err());
        assert!(validate_server_forward_policy("169.254.169.254").is_err());
        assert!(validate_server_forward_policy("10.0.0.1").is_err());
        assert!(validate_server_forward_policy("127.0.0.1").is_ok());
        assert!(validate_server_forward_policy("localhost").is_ok());
        assert!(validate_server_forward_policy("::1").is_ok());
        assert_eq!(
            validate_forward_target(None, 5432).unwrap(),
            ("127.0.0.1".into(), 5432)
        );

        let fixture = Fixture::new().await;
        let view_pin = fixture.state.auth_manager.create_pairing_code(DevicePermission::View);
        let (view_token, _) = fixture
            .state
            .auth_manager
            .exchange_pairing_code(&view_pin, "viewer")
            .unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let echo_task = tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 64];
                if let Ok(n) = stream.read(&mut buf).await {
                    let _ = stream.write_all(&buf[..n]).await;
                    let _ = stream.shutdown().await;
                }
            }
        });

        let mut bad_req = format!(
            "{}{}?host=127.0.0.1&port={port}",
            fixture.base.replace("http:", "ws:"),
            TCP_FORWARD_TARGET
        )
        .into_client_request()
        .unwrap();
        bad_req
            .headers_mut()
            .insert("authorization", format!("Bearer {view_token}").parse().unwrap());
        let Err(WsError::Http(resp)) =
            tokio::time::timeout(DEADLINE, tokio_tungstenite::connect_async(bad_req))
                .await
                .unwrap()
        else {
            panic!("view permission must be refused");
        };
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        let mut req = format!(
            "{}{}?host=127.0.0.1&port={port}",
            fixture.base.replace("http:", "ws:"),
            TCP_FORWARD_TARGET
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
        ws.send(Message::Binary(b"ping-relay-tcp".to_vec().into()))
            .await
            .unwrap();
        let echoed = loop {
            match tokio::time::timeout(DEADLINE, ws.next()).await.unwrap().unwrap().unwrap() {
                Message::Binary(b) if !b.is_empty() => break b,
                Message::Close(_) => panic!("closed before echo"),
                _ => {}
            }
        };
        assert_eq!(echoed.as_ref(), b"ping-relay-tcp");
        let _ = ws.close(None).await;
        let _ = echo_task.await;
        fixture.cleanup().await;
    }
}
