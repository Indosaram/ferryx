//! Thin [`RemoteGatewayState`] adapter over [`ferryx_remote_ssh_server`].

use std::sync::Arc;

use axum::extract::{Query, State, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use ferryx_remote_core::auth::DeviceInfo;

use crate::remote::state::RemoteGatewayState;

pub use ferryx_remote_ssh_server::*;

#[async_trait::async_trait]
impl SshGatewayContext for RemoteGatewayState {
    async fn machine_socket_device(
        &self,
        headers: &HeaderMap,
        ticket: Option<&str>,
        token: Option<&str>,
        target: &str,
    ) -> Result<DeviceInfo, (StatusCode, String)> {
        super::server::machine_socket_device(self, headers, ticket, token, target).await
    }

    fn device_revocation(
        &self,
        device_id: &str,
    ) -> Result<tokio::sync::watch::Receiver<bool>, (StatusCode, String)> {
        self.auth_manager
            .device_revocation(device_id)
            .map_err(|_| (StatusCode::UNAUTHORIZED, "Invalid or revoked token".into()))
    }
}

pub(super) async fn ws_ssh_handler(
    ws: WebSocketUpgrade,
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    Query(query): Query<SshSocketQuery>,
) -> Result<Response, (StatusCode, String)> {
    ferryx_remote_ssh_server::ws_ssh_handler_with_context(ws, state, headers, query).await
}
