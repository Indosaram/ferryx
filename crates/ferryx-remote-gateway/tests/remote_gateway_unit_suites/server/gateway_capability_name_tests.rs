use super::gateway_capability_names;
use crate::remote::reference_chat::control::REFERENCE_COMPOSER_CONTROL_CAPABILITY;
use crate::remote::reference_chat::types::{
    REFERENCE_HISTORY_DELTA_V1, REFERENCE_IMAGE_V1_CAPABILITY, REFERENCE_PAYLOAD_V1,
    REFERENCE_SEND_QUEUE_V1, REFERENCE_WORKSPACE_FILES_V1_CAPABILITY,
};
use crate::remote::worktree_file_read::WORKTREE_FILE_READ_V2_CAPABILITY;
use crate::remote::worktree_file_stream::WORKTREE_FILE_STREAM_CAPABILITY;

#[test]
fn mirror_control_sees_reference_chat_and_not_machine_powers() {
    let names = gateway_capability_names(true, false, true, true, true, true);
    assert_eq!(
        names,
        vec![
            REFERENCE_HISTORY_DELTA_V1,
            REFERENCE_PAYLOAD_V1,
            REFERENCE_IMAGE_V1_CAPABILITY,
            REFERENCE_WORKSPACE_FILES_V1_CAPABILITY,
            WORKTREE_FILE_READ_V2_CAPABILITY,
            WORKTREE_FILE_STREAM_CAPABILITY,
            REFERENCE_COMPOSER_CONTROL_CAPABILITY,
            REFERENCE_SEND_QUEUE_V1,
        ]
    );
}

#[test]
fn mirror_without_a_ready_terminal_sees_nothing() {
    assert!(gateway_capability_names(true, false, true, false, true, false).is_empty());
}

#[test]
fn a_view_device_sees_the_two_read_caps_when_the_terminal_is_ready() {
    let expected = vec![
        REFERENCE_HISTORY_DELTA_V1,
        REFERENCE_PAYLOAD_V1,
        REFERENCE_IMAGE_V1_CAPABILITY,
        REFERENCE_WORKSPACE_FILES_V1_CAPABILITY,
        WORKTREE_FILE_READ_V2_CAPABILITY,
        WORKTREE_FILE_STREAM_CAPABILITY,
    ];
    assert_eq!(
        gateway_capability_names(true, false, false, true, true, true),
        expected,
        "a mirror view device"
    );
    assert_eq!(
        gateway_capability_names(true, true, false, true, true, true),
        expected,
        "a machine view device"
    );
    assert!(!expected.contains(&REFERENCE_COMPOSER_CONTROL_CAPABILITY));
    assert!(gateway_capability_names(true, false, false, false, true, true).is_empty());
    assert!(gateway_capability_names(true, true, false, false, true, false).is_empty());
    assert!(gateway_capability_names(false, true, false, false, false, false).is_empty());
}

#[test]
fn machine_control_keeps_continuation_beside_reference_chat() {
    let names = gateway_capability_names(true, true, true, true, false, false);
    assert!(names.contains(&"directoryBrowseV1"));
    assert!(names.contains(&"terminalContinueV1"));
    assert!(names.contains(&"sessionAgentLaunchV1"));
    assert!(names.contains(&REFERENCE_HISTORY_DELTA_V1));
    assert_eq!(
        names
            .iter()
            .filter(|name| **name == REFERENCE_HISTORY_DELTA_V1)
            .count(),
        1
    );
}

#[test]
fn machine_control_advertises_exec_and_tcp_forward() {
    let names = gateway_capability_names(true, true, true, true, false, false);
    assert!(names.contains(&crate::remote::exec_api::EXEC_CAPABILITY));
    assert!(names.contains(&crate::remote::tcp_forward::TCP_FORWARD_CAPABILITY));
    assert!(names.contains(&crate::remote::ssh_server::SSH_CAPABILITY));
}

#[test]
fn only_machine_control_is_told_the_event_socket_carries_panel_sessions() {
    let capability = crate::remote::machine_protocol::PANEL_SESSION_EVENTS_CAPABILITY;
    assert!(gateway_capability_names(true, true, true, true, false, false).contains(&capability));
    assert!(!gateway_capability_names(true, true, false, true, false, false).contains(&capability));
    assert!(!gateway_capability_names(true, false, true, true, true, true).contains(&capability));
}

#[test]
fn a_view_device_is_never_offered_exec_or_tcp_forward() {
    assert!(
        !gateway_capability_names(true, true, false, true, true, true)
            .contains(&crate::agent_control::fence::SUPERVISOR_BOTS_CAPABILITY)
    );
    assert!(
        gateway_capability_names(true, true, true, false, false, false)
            .contains(&crate::agent_control::fence::SUPERVISOR_BOTS_CAPABILITY)
    );
    assert!(
        !gateway_capability_names(true, false, true, true, true, true)
            .contains(&crate::agent_control::fence::SUPERVISOR_BOTS_CAPABILITY)
    );
    let names = gateway_capability_names(true, true, false, true, false, false);
    assert!(!names.contains(&crate::remote::exec_api::EXEC_CAPABILITY));
    assert!(!names.contains(&crate::remote::tcp_forward::TCP_FORWARD_CAPABILITY));
    assert!(!names.contains(&crate::remote::ssh_server::SSH_CAPABILITY));
}

#[test]
fn vault_causal_capability_is_advertised_beside_vault_sync_for_machine_control_only() {
    let machine_control = gateway_capability_names(true, true, true, false, false, false);
    assert!(machine_control.contains(&crate::vault::VAULT_SYNC_CAPABILITY));
    assert!(machine_control.contains(&crate::vault::VAULT_CAUSAL_CAPABILITY));
    assert!(
        !gateway_capability_names(true, true, false, true, true, true)
            .contains(&crate::vault::VAULT_CAUSAL_CAPABILITY)
    );
    assert!(
        !gateway_capability_names(true, false, true, true, true, true)
            .contains(&crate::vault::VAULT_CAUSAL_CAPABILITY)
    );
}

#[test]
fn browser_agent_capability_is_advertised_only_for_machine_control() {
    let cap = crate::remote::server::BROWSER_AGENT_CAPABILITY;
    assert_eq!(cap, "browserAgentV1");
    let machine_control = gateway_capability_names(true, true, true, false, false, false);
    assert!(machine_control.contains(&cap));
    // View-only (machine or mirror) and non-machine/phone devices must never see browserAgentV1.
    assert!(!gateway_capability_names(true, true, false, true, true, true).contains(&cap));
    assert!(!gateway_capability_names(true, false, true, true, true, true).contains(&cap));
    assert!(!gateway_capability_names(true, false, false, true, true, true).contains(&cap));
    assert!(!gateway_capability_names(false, true, true, true, true, true).contains(&cap));
}

#[test]
fn remote_approval_capability_is_advertised_only_for_machine_control() {
    let cap = crate::vault::REMOTE_APPROVAL_CAPABILITY;
    assert_eq!(cap, "remoteApprovalV1");
    let machine_control = gateway_capability_names(true, true, true, false, false, false);
    assert!(machine_control.contains(&cap));
    assert!(!gateway_capability_names(true, true, false, true, true, true).contains(&cap));
    assert!(!gateway_capability_names(true, false, true, true, true, true).contains(&cap));
    assert!(!gateway_capability_names(true, false, false, true, true, true).contains(&cap));
    assert!(!gateway_capability_names(false, true, true, true, true, true).contains(&cap));
}

#[test]
fn browser_login_handoff_capability_is_advertised_only_for_machine_control() {
    let cap = crate::remote::server::BROWSER_LOGIN_HANDOFF_CAPABILITY;
    assert_eq!(cap, "browserLoginHandoffV1");
    let machine_control = gateway_capability_names(true, true, true, false, false, false);
    assert!(machine_control.contains(&cap));
    assert!(!gateway_capability_names(true, true, false, true, true, true).contains(&cap));
    assert!(!gateway_capability_names(true, false, true, true, true, true).contains(&cap));
    assert!(!gateway_capability_names(true, false, false, true, true, true).contains(&cap));
    assert!(!gateway_capability_names(false, true, true, true, true, true).contains(&cap));
}

#[test]
fn a_decision_reply_is_advertised_only_where_the_supervisor_routes_are() {
    let cap = crate::remote::server::agent_control_service::SUPERVISOR_DECISION_REPLY_CAPABILITY;
    assert!(gateway_capability_names(true, true, true, false, false, true).contains(&cap));
    assert!(!gateway_capability_names(true, true, true, false, false, false).contains(&cap));
    assert!(!gateway_capability_names(true, false, true, true, true, true).contains(&cap));
    assert!(!gateway_capability_names(true, true, false, true, true, true).contains(&cap));
}

#[test]
fn pane_continuity_capability_is_advertised_only_for_machine_control() {
    let cap = ferryx_daemon_client::daemon::protocol::PANE_CONTINUITY_CAPABILITY;
    assert!(gateway_capability_names(true, true, true, false, false, false).contains(&cap));
    assert!(!gateway_capability_names(true, true, false, true, true, true).contains(&cap));
    assert!(!gateway_capability_names(false, true, true, true, true, true).contains(&cap));
}

#[tokio::test]
async fn retry_pane_restore_capability_refuses_an_unauthorized_device_like_session_create() {
    use crate::remote::auth::{DeviceAccessScope, DevicePermission};

    let root = tempfile::tempdir().unwrap();
    let state = std::sync::Arc::new(crate::remote::state::RemoteGatewayState::new_with_paths(
        std::sync::Arc::new(crate::terminal::TerminalService::default()),
        crate::worktree::WorkspaceRegistry::new(),
        Some(root.path().join("gateway.json")),
        Some(root.path().join("auth.json")),
    ));
    let mut tokens = vec![None];
    for permission in [DevicePermission::View, DevicePermission::Control] {
        let pin = state
            .auth_manager
            .issue_test_grant(permission, DeviceAccessScope::Mirror)
            .unwrap();
        let (token, _) = state
            .auth_manager
            .exchange_pairing_code(&pin, "continuity")
            .unwrap();
        tokens.push(Some(token));
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let router = crate::remote::server::create_remote_router(state);
    let server = tokio::spawn(async move { axum::serve(listener, router).await });
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .unwrap();

    for token in tokens {
        let mut answers = Vec::new();
        for path in ["/api/v1/sessions", "/api/v1/sessions/s/restore"] {
            let mut request = client.post(format!("{origin}{path}"));
            if let Some(token) = &token {
                request = request.bearer_auth(token);
            }
            let response = request.send().await.unwrap();
            let status = response.status().as_u16();
            let body: serde_json::Value =
                serde_json::from_str(&response.text().await.unwrap()).unwrap();
            answers.push((status, body["error"]["code"].clone()));
        }
        let expected = if token.is_some() {
            (403, serde_json::json!("MACHINE_ACCESS_REQUIRED"))
        } else {
            (401, serde_json::json!("UNAUTHORIZED"))
        };
        assert_eq!(answers, vec![expected.clone(), expected]);
    }
    server.abort();
}

#[test]
fn worktree_retirement_and_agent_reset_are_advertised_only_for_machine_control() {
    for cap in [
        "worktreeRetireV1",
        "agentStateResetV1",
        "sshWorktreeDeleteV1",
        "sshWorktreeDeletePanesV1",
    ] {
        assert!(gateway_capability_names(true, true, true, false, false, false).contains(&cap));
        assert!(!gateway_capability_names(true, true, false, true, true, true).contains(&cap));
        assert!(!gateway_capability_names(true, false, true, true, true, true).contains(&cap));
        assert!(!gateway_capability_names(false, true, true, true, true, true).contains(&cap));
    }
}
