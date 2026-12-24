use super::*;
use crate::remote::browser_backend::BrowserCommandContext;

fn device(permission: DevicePermission) -> DeviceInfo {
    DeviceInfo {
        id: "dev-real".into(),
        name: "paired".into(),
        permission,
        access_scope: DeviceAccessScope::Machine,
        created_at: 0,
        last_seen_at: 0,
        revoked: false,
        installation_id: None,
        attach_public_key: None,
        account_machine_id: None,
        ssh_login_grant: false,
    }
}

fn ctx(command: &str) -> BrowserCommandContext {
    BrowserCommandContext {
        browser_id: "b1".into(),
        command: command.into(),
        device_id: Some("dev-spoofed".into()),
        ..BrowserCommandContext::default()
    }
}

#[test]
fn a_view_device_cannot_make_driver_lease_calls() {
    for command in ["driverClaim", "driverRelease", "driverHeartbeat"] {
        let refused = admit_paired_browser_command(
            &device(DevicePermission::View),
            true,
            &mut ctx(command),
        );
        assert_eq!(refused.unwrap_err().0, StatusCode::FORBIDDEN, "{command}");
    }
}

#[test]
fn a_device_without_agent_access_cannot_claim() {
    let refused = admit_paired_browser_command(
        &device(DevicePermission::Control),
        false,
        &mut ctx("driverClaim"),
    );
    let (status, message) = refused.unwrap_err();
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(message.starts_with("BROWSER_FORBIDDEN"));
}

#[test]
fn a_same_account_machine_peer_is_refused_only_by_an_exclusion() {
    let policy = crate::agent_control::policy::AgentControlPolicy::default();
    let mut peer = device(DevicePermission::Control);
    peer.account_machine_id = Some("machine-1".into());
    // The switch is off: a plain grant is refused, a same-account peer is not.
    let permits = agent_control_service::machine_peer_permitted;
    assert!(!permits(&policy, &device(DevicePermission::Control)));
    assert!(permits(&policy, &peer));
    policy.exclude(["dev-real"]);
    assert!(!permits(&policy, &peer));
}

#[test]
fn a_busy_or_rate_limited_lease_is_a_typed_retryable_status() {
    let (status, body) = browser_http_error(RemoteBrowserError::DriverBusy("held".into()));
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(body.starts_with("BROWSER_DRIVER_BUSY:"), "{body}");
    let (status, body) = browser_http_error(RemoteBrowserError::RateLimited("slow".into()));
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert!(body.starts_with("RATE_LIMITED:"), "{body}");
    let (status, body) =
        browser_http_error(RemoteBrowserError::StaleIdentity("recreated".into()));
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(body.starts_with("BROWSER_STALE_IDENTITY:"), "{body}");
    let (status, body) =
        browser_http_error(RemoteBrowserError::StaleGeneration("navigated".into()));
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(body.starts_with("BROWSER_STALE_GENERATION:"), "{body}");
    let (status, body) = browser_http_error(RemoteBrowserError::StaleRef("changed".into()));
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(body.starts_with("BROWSER_STALE_REF:"), "{body}");
    let (status, body) = browser_http_error(RemoteBrowserError::SchemeDenied("file:".into()));
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(body.starts_with("BROWSER_URL_SCHEME_DENIED:"), "{body}");
    let (status, body) = browser_http_error(RemoteBrowserError::DialogBlocking {
        kind: "confirm".into(),
        message: "Leave?".into(),
    });
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body, "BROWSER_DIALOG_BLOCKING: confirm: Leave?");
}

/// A paired command may only reach a browser in the desktop's shared inventory: a claim on
/// a tab outside it (another workspace, a private tab, a made-up id) is refused before the
/// backend runs it.
#[tokio::test]
async fn a_command_outside_the_shared_inventory_is_refused() {
    let state = Arc::new(RemoteGatewayState::new(
        Arc::new(crate::terminal::TerminalService::default()),
        crate::worktree::WorkspaceRegistry::new(),
    ));
    let pin = state
        .auth_manager
        .create_pairing_code(DevicePermission::Control);
    let (token, _) = state
        .auth_manager
        .exchange_pairing_code(&pin, "peer")
        .unwrap();
    let backend = Arc::new(crate::remote::browser_backend::InProcessTestBackend::new());
    backend.sessions.lock().await.push(
        crate::remote::browser_backend::RemoteBrowserSessionSummary {
            browser_id: "b-shared".into(),
            title: None,
            url: None,
            visible: true,
        },
    );
    state.set_browser_backend(backend);
    state.set_active_selection(RemoteActiveDesktopSelection {
        workspace_id: Some("ws-1".into()),
        worktree_slug: Some("main".into()),
        ..Default::default()
    });
    let call = |browser_id: &str| {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
        let body = BrowserCommandBody {
            browser_id: browser_id.into(),
            command: "getState".into(),
            params: None,
            document_generation: None,
            browser_instance_id: None,
            desktop_epoch: None,
            lease_epoch: None,
            device_id: None,
            connection_id: None,
        };
        browser_command(State(Arc::clone(&state)), headers, Json(body))
    };
    let (status, message) = call("b-other").await.unwrap_err();
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(message.starts_with("BROWSER_NOT_FOUND"), "{message}");
    assert!(call("b-shared").await.is_ok());
}

#[test]
fn the_body_device_id_is_replaced_by_the_authenticated_device() {
    let mut claim = ctx("driverClaim");
    admit_paired_browser_command(&device(DevicePermission::Control), true, &mut claim).unwrap();
    assert_eq!(claim.device_id.as_deref(), Some("dev-real"));
    // Ordinary commands keep their own gates but also run as the real device.
    let mut reload = ctx("reload");
    admit_paired_browser_command(&device(DevicePermission::View), false, &mut reload).unwrap();
    assert_eq!(reload.device_id.as_deref(), Some("dev-real"));
}
