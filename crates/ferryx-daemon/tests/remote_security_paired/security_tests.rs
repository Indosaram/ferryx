use super::*;
use std::time::Duration;

const DEADLINE: Duration = Duration::from_secs(15);

#[path = "security_socket_tests.rs"]
mod sockets;

#[path = "resize_security_tests.rs"]
mod resize;

#[path = "ssh_exposure_security_tests.rs"]
mod ssh_exposure;

#[path = "continuity_security_tests.rs"]
mod continuity;

struct SecurityServer {
    addr: std::net::SocketAddr,
    tasks: tokio::task::JoinSet<()>,
}

impl SecurityServer {
    async fn start(state: Arc<RemoteGatewayState>) -> Self {
        Self::start_router(create_remote_router(state)).await
    }

    async fn start_router(router: axum::Router) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut tasks = tokio::task::JoinSet::new();
        tasks.spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        Self { addr, tasks }
    }

    async fn request(
        &self,
        method: &str,
        path: &str,
        token: Option<&str>,
        body: Option<&str>,
    ) -> (u16, String) {
        tokio::time::timeout(DEADLINE, http_request(self.addr, method, path, token, body))
            .await
            .expect("bounded HTTP response")
    }

    async fn stop(mut self) {
        self.tasks.shutdown().await;
    }
}

fn state() -> Arc<RemoteGatewayState> {
    Arc::new(RemoteGatewayState::new(
        Arc::new(TerminalService::default()),
        crate::worktree::WorkspaceRegistry::new(),
    ))
}

fn pair(
    state: &RemoteGatewayState,
    permission: DevicePermission,
) -> (String, crate::remote::auth::DeviceInfo) {
    let code = state.auth_manager.issue_mirror_test_grant(permission);
    let (token, device) = state
        .auth_manager
        .exchange_pairing_code(&code, "Security fixture")
        .unwrap();
    // Per-device grant (todo 9): under the retired single-desktop-selection lock
    // a paired device attached whatever the desktop focused; the grant model
    // refuses any attach outside the device's grant, so pairing against a
    // desktop that already focuses a workspace grants the device that
    // workspace's sessions (the exact behavior the fixtures exercise).
    if let Some(workspace_id) = state
        .active_selection
        .read()
        .as_ref()
        .and_then(|selection| selection.workspace_id.clone())
        .filter(|id| !id.is_empty())
    {
        state
            .device_grants
            .grant(ferryx_remote_gateway::remote::device_grants::DeviceGrant {
                device_id: device.id.clone(),
                allowed_workspaces: vec![workspace_id],
                allowed_sessions: None,
                extra_sessions: Vec::new(),
                seeded: true,
                epoch: 0,
            })
            .expect("grant paired device the focused workspace");
    }
    (token, device)
}
/// Grants `device` every session inside `workspace_id` (no session pin, todo 9
/// per-device grant). Under the retired single-desktop-selection lock a paired
/// device attached whatever the desktop focused; under the grant model the
/// admission gate refuses any attach outside the device's grant, so a fixture
/// stages the grant it means to exercise.
fn grant_workspace(state: &RemoteGatewayState, device_id: &str, workspace_id: &str) {
    state
        .device_grants
        .grant(ferryx_remote_gateway::remote::device_grants::DeviceGrant {
            device_id: device_id.to_string(),
            allowed_workspaces: vec![workspace_id.to_string()],
            allowed_sessions: None,
            extra_sessions: Vec::new(),
            seeded: true,
            epoch: 0,
        })
        .expect("grant device workspace");
}

#[tokio::test]
async fn view_cannot_revoke_another_device() {
    let state = state();
    let (view_token, _) = pair(&state, DevicePermission::View);
    let (control_token, control) = pair(&state, DevicePermission::Control);
    let server = SecurityServer::start(Arc::clone(&state)).await;
    let (status, _) = server
        .request(
            "POST",
            &format!("/api/v1/devices/{}/revoke", control.id),
            Some(&view_token),
            None,
        )
        .await;
    server.stop().await;
    assert_eq!(status, 403);
    assert!(state.auth_manager.validate_token(&control_token).is_ok());
}

#[tokio::test]
async fn revoke_self_and_control_management_keep_status_contract() {
    let state = state();
    let (view_token, view) = pair(&state, DevicePermission::View);
    let (control_token, _) = pair(&state, DevicePermission::Control);
    let server = SecurityServer::start(Arc::clone(&state)).await;
    assert_eq!(
        server
            .request(
                "POST",
                "/api/v1/devices/unknown/revoke",
                Some(&view_token),
                None
            )
            .await
            .0,
        403
    );
    assert_eq!(
        server
            .request(
                "POST",
                "/api/v1/devices/unknown/revoke",
                Some(&control_token),
                None
            )
            .await
            .0,
        404
    );
    assert_eq!(
        server
            .request(
                "POST",
                &format!("/api/v1/devices/{}/revoke", view.id),
                Some(&view_token),
                None
            )
            .await
            .0,
        204
    );
    assert!(state.auth_manager.validate_token(&view_token).is_err());
    let (_, target) = pair(&state, DevicePermission::View);
    assert_eq!(
        server
            .request(
                "POST",
                &format!("/api/v1/devices/{}/revoke", target.id),
                Some(&control_token),
                None
            )
            .await
            .0,
        204
    );
    server.stop().await;
}

#[tokio::test]
async fn an_unknown_grant_is_refused_with_its_code() {
    let state = state();
    state
        .auth_manager
        .issue_mirror_test_grant(DevicePermission::View);
    let server = SecurityServer::start(Arc::clone(&state)).await;
    let (status, body) = server
        .request(
            "POST",
            "/api/v1/pair/exchange",
            None,
            Some(r#"{"code":"000000","deviceName":"guess"}"#),
        )
        .await;
    assert_eq!(status, 400);
    let body = serde_json::from_str::<serde_json::Value>(&body).unwrap();
    assert_eq!(body["code"], "INVALID_GRANT");
    server.stop().await;
}

#[tokio::test]
async fn pairing_budget_is_global_atomic_and_rotation_cannot_reset_it() {
    let state = state();
    let code = state
        .auth_manager
        .issue_mirror_test_grant(DevicePermission::View);
    let server = SecurityServer::start(Arc::clone(&state)).await;
    // All requests run concurrently through the real unauthenticated route.
    let responses = futures_util::future::join_all((0..20).map(|_| {
        server.request(
            "POST",
            "/api/v1/pair/exchange",
            None,
            Some(r#"{"code":"000000","deviceName":"guess"}"#),
        )
    }))
    .await;
    assert_eq!(responses.iter().filter(|(s, _)| *s == 400).count(), 5);
    assert_eq!(responses.iter().filter(|(s, _)| *s == 429).count(), 15);
    for (_, body) in responses.iter().filter(|(s, _)| *s == 429) {
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(body).unwrap()["code"],
            "pairing_rate_limited"
        );
    }
    let rotated = state
        .auth_manager
        .issue_mirror_test_grant(DevicePermission::Control);
    for pin in [code, rotated] {
        let body = serde_json::json!({"code":pin,"deviceName":"after exhaustion"}).to_string();
        assert_eq!(
            server
                .request("POST", "/api/v1/pair/exchange", None, Some(&body))
                .await
                .0,
            429
        );
    }
    assert!(state.auth_manager.list_devices().is_empty());
    server.stop().await;
}

#[tokio::test]
async fn view_device_cannot_raise_its_own_permission() {
    let state = state();
    let (view_token, view) = pair(&state, DevicePermission::View);
    let server = SecurityServer::start(Arc::clone(&state)).await;
    let (status, body) = server
        .request(
            "POST",
            &format!("/api/v1/devices/{}/permission", view.id),
            Some(&view_token),
            Some(r#"{"permission":"control"}"#),
        )
        .await;
    server.stop().await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(
        state
            .auth_manager
            .validate_token(&view_token)
            .unwrap()
            .permission,
        DevicePermission::View
    );
}

#[tokio::test]
async fn control_device_changes_another_device_role() {
    let state = state();
    let (control_token, _) = pair(&state, DevicePermission::Control);
    let (target_token, target) = pair(&state, DevicePermission::Control);
    let server = SecurityServer::start(Arc::clone(&state)).await;
    let (status, body) = server
        .request(
            "POST",
            &format!("/api/v1/devices/{}/permission", target.id),
            Some(&control_token),
            Some(r#"{"permission":"view"}"#),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let (missing, _) = server
        .request(
            "POST",
            "/api/v1/devices/unknown/permission",
            Some(&control_token),
            Some(r#"{"permission":"view"}"#),
        )
        .await;
    server.stop().await;
    assert_eq!(missing, 404);
    assert_eq!(
        state
            .auth_manager
            .validate_token(&target_token)
            .unwrap()
            .permission,
        DevicePermission::View
    );
}

#[tokio::test]
async fn control_device_cannot_promote_another_device_over_http() {
    let state = state();
    let (control_token, _) = pair(&state, DevicePermission::Control);
    let (target_token, target) = pair(&state, DevicePermission::View);
    let server = SecurityServer::start(Arc::clone(&state)).await;
    let (status, body) = server
        .request(
            "POST",
            &format!("/api/v1/devices/{}/permission", target.id),
            Some(&control_token),
            Some(r#"{"permission":"control"}"#),
        )
        .await;
    server.stop().await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(
        state
            .auth_manager
            .validate_token(&target_token)
            .unwrap()
            .permission,
        DevicePermission::View
    );
}
