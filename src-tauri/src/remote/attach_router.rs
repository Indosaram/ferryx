use std::net::SocketAddr;
use std::sync::Arc;

use axum::{
    extract::{ConnectInfo, State, WebSocketUpgrade},
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};

use crate::remote::discovery::tailscale::{is_tailnet_ip, verify_tailscale_peer};
use crate::remote::relay_client::DATA_HANDSHAKE_TIMEOUT;
use crate::remote::resume_pipe::ResumeOwner;
use crate::remote::session_transport::{
    connect_registered_gateway, establish_session, serve_resumable_gateway, AttachPeerRegistry,
    SessionTransport,
};

pub type AttachAuthorizer = Arc<dyn Fn(&[u8]) -> bool + Send + Sync>;

pub struct AttachRouterDeps {
    pub gateway_addr: String,
    pub authorize: AttachAuthorizer,
    /// Where each attach session's gateway connections are registered with its device key.
    pub attach_peers: Arc<AttachPeerRegistry>,
    /// When `true`, inbound Tailscale peers that are relayed over DERP are rejected.
    pub require_direct_tailscale: bool,
}

pub fn attach_router(deps: Arc<AttachRouterDeps>) -> Router {
    Router::new()
        .route("/api/v1/attach", get(attach_ws))
        .with_state(deps)
}

async fn attach_ws(
    ws: WebSocketUpgrade,
    State(deps): State<Arc<AttachRouterDeps>>,
    req: Request<axum::body::Body>,
) -> Response {
    if let Some(ConnectInfo(peer_addr)) = req.extensions().get::<ConnectInfo<SocketAddr>>() {
        if is_tailnet_ip(peer_addr.ip()) {
            if let Err(err) = verify_tailscale_peer(*peer_addr, deps.require_direct_tailscale).await
            {
                tracing::warn!(%peer_addr, "tailscale attach peer rejected: {err}");
                return (
                    StatusCode::FORBIDDEN,
                    format!("tailscale peer rejected: {err}"),
                )
                    .into_response();
            }
        }
    }
    ws.on_upgrade(move |socket| serve_direct_attach(socket, deps))
}

async fn serve_direct_attach(socket: axum::extract::ws::WebSocket, deps: Arc<AttachRouterDeps>) {
    let loaded = ferryx_foundation::blocking::run_blocking(|| {
        let attach = crate::remote::attach_identity::load_or_generate_canonical_attach_identity();
        let machine_id = crate::remote::auth::canonical_identity_dir()
            .ok()
            .and_then(|dir| crate::remote::auth::load_or_generate_machine_identity(&dir).ok())
            .map(|identity| identity.machine_id)
            .unwrap_or_default();
        let enrollment_epoch = crate::account::enroll_client::load_enrollment_record()
            .map(|record| record.enrollment_epoch)
            .unwrap_or_default();
        Ok((attach, machine_id, enrollment_epoch))
    })
    .await;
    let (attach, machine_id, enrollment_epoch) = match loaded {
        Ok((Ok(attach), machine_id, enrollment_epoch)) => (attach, machine_id, enrollment_epoch),
        Ok((Err(error), _, _)) => {
            tracing::warn!("direct attach refused: no machine attach identity: {error}");
            return;
        }
        Err(error) => {
            tracing::warn!("direct attach refused: identity load failed: {error}");
            return;
        }
    };
    let stream = AxumWebSocketStream::new(socket);
    // A peer that never finishes the handshake must not hold this connection open.
    let opened = tokio::time::timeout(
        DATA_HANDSHAKE_TIMEOUT,
        establish_session(
            stream,
            true,
            Some(&attach),
            &machine_id,
            "direct",
            &enrollment_epoch,
            {
                let authorize = Arc::clone(&deps.authorize);
                move |key| authorize(key)
            },
        ),
    )
    .await;
    let (secure, device_key) = match opened {
        Ok(Ok(SessionTransport::Attached { secure, device_key })) => (secure, device_key),
        // Asked for an opaque session, the handshake never answers plaintext.
        Ok(Ok(SessionTransport::Plain(_))) => return,
        Ok(Err(error)) => {
            tracing::debug!("direct attach handshake failed: {error}");
            return;
        }
        Err(_) => {
            tracing::debug!("direct attach handshake timed out");
            return;
        }
    };
    let gateway_addr = deps.gateway_addr.clone();
    let registry = Arc::clone(&deps.attach_peers);
    let owner = ResumeOwner {
        device_key,
        enrollment_epoch,
    };
    let _ = serve_resumable_gateway(secure, owner, move || {
        let gateway_addr = gateway_addr.clone();
        let registry = Arc::clone(&registry);
        async move { connect_registered_gateway(gateway_addr, device_key, &registry).await }
    })
    .await;
}

pub(crate) use ferryx_remote_core::axum_ws::AxumWebSocketStream;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::attach_client::{
        attach_opaque_session, load_or_generate_client_attach_identity,
    };
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    use tokio::io::AsyncReadExt;

    #[tokio::test]
    async fn a_lan_attach_reaches_the_local_gateway_decrypted() {
        let client_dir = tempfile::tempdir().unwrap();
        let client_identity =
            load_or_generate_client_attach_identity(client_dir.path()).expect("client identity");
        let client_public = STANDARD
            .decode(&client_identity.public_key)
            .expect("client key bytes");
        let attach = crate::remote::attach_identity::load_or_generate_canonical_attach_identity()
            .expect("machine attach identity");
        let machine_public = attach.public_key.clone();
        let machine_id = crate::remote::auth::canonical_identity_dir()
            .ok()
            .and_then(|dir| crate::remote::auth::load_or_generate_machine_identity(&dir).ok())
            .map(|identity| identity.machine_id)
            .expect("machine identity");
        let enrollment_epoch = crate::account::enroll_client::load_enrollment_record()
            .map(|record| record.enrollment_epoch)
            .unwrap_or_default();

        let gateway_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gateway_addr = gateway_listener.local_addr().unwrap().to_string();
        let (seen_tx, gateway_seen) = tokio::sync::oneshot::channel::<Vec<u8>>();
        tokio::spawn(async move {
            let (mut socket, _) = gateway_listener.accept().await.unwrap();
            let mut received = vec![0u8; 8];
            socket.read_exact(&mut received).await.unwrap();
            let _ = seen_tx.send(received);
        });

        let deps = Arc::new(AttachRouterDeps {
            gateway_addr: gateway_addr.clone(),
            authorize: Arc::new(move |key| key == client_public),
            attach_peers: Arc::default(),
            require_direct_tailscale: false,
        });
        let app = attach_router(deps);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = listener.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let url = format!("ws://{origin}/api/v1/attach");
        let (ws, _) = tokio_tungstenite::connect_async(url).await.unwrap();
        let mut secure = attach_opaque_session(
            ws,
            &client_identity,
            &machine_public,
            &machine_id,
            "direct",
            &enrollment_epoch,
        )
        .await
        .expect("direct attach handshake");

        secure.send_frame(b"sentinel").await.expect("send sentinel");

        let seen = tokio::time::timeout(std::time::Duration::from_secs(5), gateway_seen)
            .await
            .expect("gateway received bytes in time");
        assert_eq!(seen.expect("gateway read"), b"sentinel".to_vec());
    }
}
