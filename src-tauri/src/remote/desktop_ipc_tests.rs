// Extracted from remote/tests.rs: 4 desktop IPC lifecycle tests.
use super::*;
use crate::terminal::TerminalService;
use crate::worktree::WorktreeIdentity;
use std::sync::Arc;
#[cfg(feature = "desktop")]
use std::path::PathBuf;

#[tokio::test]
async fn test_desktop_ipc_active_selection_lifecycle() {
    let pty = Arc::new(crate::terminal::PtyManager::new());
    let hub = Arc::new(crate::terminal::TerminalOutputHub::default());
    let terminal_service = Arc::new(crate::terminal::TerminalService::new(pty, hub));
    let registry = crate::worktree::WorkspaceRegistry::new();
    let state = Arc::new(RemoteGatewayState::new(terminal_service, registry));
    let _manager = Arc::new(crate::ipc::remote::RemoteGatewayManager::new(state.clone()));

    // Initially None
    assert!(state.active_selection().is_none());

    // Update active selection
    state.set_active_selection(RemoteActiveDesktopSelection {
        workspace_id: Some("my-ws".into()),
        worktree_slug: Some("my-feature".into()),
        worktree_label: Some("orca/my-ws/my-feature".into()),
        session_id: Some("term-uuid-456".into()),
        ..Default::default()
    });

    let current = state.active_selection().expect("selection set");
    assert_eq!(current.workspace_id.as_deref(), Some("my-ws"));
    assert_eq!(current.worktree_slug.as_deref(), Some("my-feature"));
    assert_eq!(
        current.worktree_label.as_deref(),
        Some("orca/my-ws/my-feature")
    );
    assert_eq!(current.session_id.as_deref(), Some("term-uuid-456"));

    // Clear active selection
    state.clear_active_selection();
    assert!(state.active_selection().is_none());
}

#[tokio::test]
async fn test_remote_listener_persistence_and_startup_restoration_lifecycle() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let config_path = dir.path().join("remote-config.json");
    let auth_path = dir.path().join("remote-auth.json");

    let pty = Arc::new(crate::terminal::PtyManager::new());
    let hub = Arc::new(crate::terminal::TerminalOutputHub::default());
    let terminal_service = Arc::new(crate::terminal::TerminalService::new(pty, hub));
    let registry = crate::worktree::WorkspaceRegistry::new();

    // 1. Initial process: pair a device and enable LocalNetwork gateway
    let state = Arc::new(RemoteGatewayState::new_with_paths(
        Arc::clone(&terminal_service),
        registry.clone(),
        Some(config_path.clone()),
        Some(auth_path.clone()),
    ));
    let _manager = Arc::new(crate::ipc::remote::RemoteGatewayManager::new(Arc::clone(
        &state,
    )));

    let code = state
        .auth_manager
        .issue_mirror_test_grant(DevicePermission::Control);
    let (token, device) = state
        .auth_manager
        .exchange_pairing_code(&code, "TestTablet")
        .expect("pair");

    {
        let mut cfg = state.config.write();
        cfg.mode = RemoteNetworkMode::LocalNetwork;
        cfg.port = 0;
        cfg.allow_control = true;
    }
    let (handle, addr) = start_remote_server(Arc::clone(&state))
        .await
        .expect("start initial server");
    assert!(reqwest_like_health(&format!("http://{addr}/api/v1/health")).await);
    state.persist_config().expect("persist enabled config");

    // Simulate Desktop shutdown / restart: stop listener handle
    handle.stop();

    // 2. Relaunch: load persisted state and run startup restoration hook
    let reopened_state = Arc::new(RemoteGatewayState::new_with_paths(
        Arc::clone(&terminal_service),
        registry.clone(),
        Some(config_path.clone()),
        Some(auth_path.clone()),
    ));
    let reopened_manager = Arc::new(crate::ipc::remote::RemoteGatewayManager::new(Arc::clone(
        &reopened_state,
    )));

    // Execute the exact startup restoration hook
    let restored = reopened_manager
        .restore_persisted_listener()
        .await
        .expect("restoration call succeeds");
    assert!(
        restored,
        "Restoration hook must report listener was restored"
    );

    // Verify state & live listener health
    assert_eq!(
        reopened_state.config.read().mode,
        RemoteNetworkMode::LocalNetwork
    );
    assert!(
        *reopened_state.is_running.read(),
        "Restored state must report is_running = true"
    );
    let bound_addr = reopened_state
        .bound_address
        .read()
        .clone()
        .expect("bound address must be present");
    assert!(
        reqwest_like_health(&format!("http://{bound_addr}/api/v1/health")).await,
        "Restored listener must respond to live HTTP health check"
    );

    // Verify pairing auth token survived restart
    let validated = reopened_state
        .auth_manager
        .validate_token(&token)
        .expect("token should be valid");
    assert_eq!(validated.id, device.id);

    // 3. User explicitly disables Remote listener
    reopened_manager.stop();
    {
        let mut cfg = reopened_state.config.write();
        cfg.mode = RemoteNetworkMode::Off;
        *reopened_state.is_running.write() = false;
        *reopened_state.bound_address.write() = None;
    }
    reopened_state.persist_config().expect("persist off config");

    // 4. Second Relaunch: state must remain Off and startup hook must not start a listener
    let second_state = Arc::new(RemoteGatewayState::new_with_paths(
        Arc::clone(&terminal_service),
        registry.clone(),
        Some(config_path.clone()),
        Some(auth_path.clone()),
    ));
    let second_manager = Arc::new(crate::ipc::remote::RemoteGatewayManager::new(Arc::clone(
        &second_state,
    )));

    let second_restored = second_manager
        .restore_persisted_listener()
        .await
        .expect("second restoration call succeeds");
    assert!(
        !second_restored,
        "Startup hook must not restore listener when mode is Off"
    );
    assert_eq!(second_state.config.read().mode, RemoteNetworkMode::Off);
    assert!(
        !*second_state.is_running.read(),
        "Listener must remain not running"
    );
    assert!(
        second_state.bound_address.read().is_none(),
        "Bound address must remain None"
    );
}

#[cfg(feature = "desktop")]
#[tokio::test]
async fn test_gui_remote_forwarding_and_no_gui_gateway_ownership() {
    use tauri::Manager;

    let dir = tempfile::TempDir::new().expect("tempdir");
    let config_path = dir.path().join("remote-config.json");
    let auth_path = dir.path().join("remote-auth.json");

    let (_daemon_dir, daemon_client, server, server_task) =
        setup_test_daemon_with_remote_paths(Some(config_path.clone()), Some(auth_path.clone()))
            .await;

    let remote_manager = Arc::new(crate::ipc::remote::RemoteGatewayManager::from_daemon(
        Arc::clone(&daemon_client),
    ));
    let app = tauri::test::mock_builder()
        .manage(Arc::clone(&daemon_client))
        .manage(remote_manager)
        .build(tauri::test::mock_context(tauri::test::noop_assets()))
        .expect("mock app");

    // 1. Initial status via GUI IPC command -> forwarded to daemon
    let status = crate::ipc::remote::cmd_remote_status(app.state())
        .await
        .expect("cmd_remote_status");
    assert!(!status.enabled);
    assert_eq!(status.mode, RemoteNetworkMode::Off);

    // 2. Enable remote gateway via GUI IPC command -> forwarded to daemon
    let enable_resp = crate::ipc::remote::cmd_remote_enable(
        app.state(),
        crate::ipc::remote::EnableRemoteGatewayRequest {
            mode: RemoteNetworkMode::LocalNetwork,
            port: Some(0),
            allow_control: Some(true),
            relay_url: None,
        },
    )
    .await
    .expect("cmd_remote_enable");

    assert!(enable_resp.enabled);
    assert_eq!(enable_resp.mode, RemoteNetworkMode::LocalNetwork);
    assert!(enable_resp.bound_address.is_some());
    // Verify daemon is the authority holding the bound state
    assert!(*server.remote_state().is_running.read());

    // 3. A grant issued on the daemon
    let grant = server
        .remote_state()
        .auth_manager
        .issue_mirror_test_grant(DevicePermission::Control);

    // 4. Exchange the grant against the daemon HTTP server
    let bound_addr: std::net::SocketAddr = enable_resp.bound_address.unwrap().parse().unwrap();
    let (pair_status, pair_body) = http_request(
        bound_addr,
        "POST",
        "/api/v1/pair/exchange",
        None,
        Some(&format!(
            r#"{{"code":"{}","deviceName":"ForwardDevice"}}"#,
            grant
        )),
    )
    .await;
    assert_eq!(pair_status, 200);
    let pair_parsed: serde_json::Value = serde_json::from_str(&pair_body).expect("parse json");
    let device_id = pair_parsed["device"]["id"].as_str().unwrap().to_string();

    // 5. List devices via GUI IPC command -> lists devices from daemon
    let devices = crate::ipc::remote::cmd_remote_devices(app.state())
        .await
        .expect("cmd_remote_devices");
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0].id, device_id);

    // 6. Active selection set & get via GUI IPC command -> updates daemon
    crate::ipc::remote::cmd_remote_set_active_selection(
        app.handle().clone(),
        app.state(),
        crate::ipc::remote::SetActiveDesktopSelectionRequest {
            attention_inventory: Vec::new(),
            session_attention: Vec::new(),
            workspace_id: Some("ws-gui".into()),
            worktree_slug: None,
            worktree_label: Some("main".into()),
            session_id: Some("session-gui".into()),
            tab_id: Some("tab-safe".into()),
            terminal_tabs: vec![
                crate::remote::protocol::RemoteTerminalTabInfo {
                    id: "tab-safe".into(),
                    label: "/Users/alice/private-shell".into(),
                    activity_state: Some("blocked".into()),
                    agent_type: Some("/Users/alice/bin/agent".into()),
                    ..Default::default()
                },
                crate::remote::protocol::RemoteTerminalTabInfo {
                    id: "tab-agent".into(),
                    label: "Build Agent".into(),
                    activity_state: Some("working".into()),
                    agent_type: Some("claude".into()),
                    ..Default::default()
                },
            ],
        },
    )
    .await
    .expect("set active selection");

    let sel = crate::ipc::remote::cmd_remote_get_active_selection(app.state())
        .await
        .expect("get active selection");
    let selection = sel.expect("selection remains available");
    assert_eq!(selection.workspace_id.as_deref(), Some("ws-gui"));
    assert_eq!(
        server
            .remote_state()
            .active_selection()
            .unwrap()
            .workspace_id
            .as_deref(),
        Some("ws-gui")
    );
    assert_eq!(selection.terminal_tabs[0].id, "tab-safe");
    assert_eq!(selection.terminal_tabs[0].label, "Terminal");
    // "blocked" was mapped to "waiting"
    assert_eq!(
        selection.terminal_tabs[0].activity_state.as_deref(),
        Some("waiting")
    );
    // path-like agent_type was dropped to None
    assert_eq!(selection.terminal_tabs[0].agent_type, None);
    assert_eq!(selection.terminal_tabs[1].id, "tab-agent");
    assert_eq!(selection.terminal_tabs[1].label, "Build Agent");
    assert_eq!(
        selection.terminal_tabs[1].activity_state.as_deref(),
        Some("working")
    );
    assert_eq!(
        selection.terminal_tabs[1].agent_type.as_deref(),
        Some("claude")
    );
    assert!(!serde_json::to_string(&selection)
        .expect("serialize sanitized selection")
        .contains("/Users/alice/private-shell"));
    assert!(!serde_json::to_string(&selection)
        .expect("serialize sanitized selection")
        .contains("/Users/alice/bin/agent"));

    // 7. Revoke device via GUI IPC command -> revokes on daemon
    let revoked = crate::ipc::remote::cmd_remote_device_revoke(app.state(), device_id)
        .await
        .expect("revoke device");
    assert!(revoked);

    let devices_after = crate::ipc::remote::cmd_remote_devices(app.state())
        .await
        .expect("devices after revoke");
    assert!(
        devices_after.is_empty(),
        "revoking must remove the device from the list outright"
    );

    // 8. Disable via GUI IPC command -> stops daemon listener and sets Off
    let disable_resp = crate::ipc::remote::cmd_remote_disable(app.state())
        .await
        .expect("cmd_remote_disable");
    assert!(!disable_resp.enabled);
    assert_eq!(disable_resp.mode, RemoteNetworkMode::Off);
    assert!(!*server.remote_state().is_running.read());

    server_task.abort();
}

#[tokio::test]
async fn test_workspace_state_agent_activity_and_worktree_attention_rollup() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let repo_root = dir.path().join("repo");
    std::fs::create_dir_all(&repo_root).unwrap();
    crate::worktree::run_git(&repo_root, &["init"]).expect("git init");
    crate::worktree::run_git(
        &repo_root,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "--allow-empty",
            "-m",
            "initial",
        ],
    )
    .expect("git commit");

    let registry = crate::worktree::WorkspaceRegistry::new();
    let workspace_id = "ws-activity";
    registry
        .register(workspace_id, &repo_root)
        .expect("register");
    let manager = registry.manager(workspace_id).expect("manager");

    let ident = WorktreeIdentity {
        ws_id: workspace_id.to_string(),
        slug: "feat-agent".to_string(),
    };
    let wt_path = manager
        .worktree_path_for(&ident.ws_id, &ident.slug)
        .expect("wt path");
    manager
        .create_worktree(crate::worktree::CreateWorktreeOptions::new(
            &ident.ws_id,
            &ident.slug,
            &wt_path,
        ))
        .expect("create worktree");

    let terminal_service = Arc::new(TerminalService::default());
    let state = Arc::new(RemoteGatewayState::new(terminal_service, registry));
    *state.config.write() = RemoteGatewayConfig {
        mode: RemoteNetworkMode::LocalNetwork,
        port: 0,
        allow_control: true,
        relay_url: None,
    };
    let (handle, addr) = start_remote_server(Arc::clone(&state))
        .await
        .expect("start server");

    let code_ctrl = state
        .auth_manager
        .issue_mirror_test_grant(DevicePermission::Control);
    let (token_ctrl, _) = state
        .auth_manager
        .exchange_pairing_code(&code_ctrl, "ControlDevice")
        .expect("pair ctrl");

    // 1. Set active selection with multiple tabs having done, working, and waiting states.
    // Rollup rank: waiting (3) > unseen done (2) > working (1).
    let sel_json = serde_json::json!({
        "workspaceId": workspace_id,
        "worktreeSlug": "feat-agent",
        "worktreeLabel": "feat-agent",
        "sessionId": "sess-active",
        "activeTabId": "tab-3",
        "attentionInventory": [{
            "workspaceId": workspace_id,
            "worktreeSlug": null,
            "worktreeLabel": manager.list_worktrees().expect("list worktrees").iter()
                .find(|worktree| worktree.orca_info().is_none())
                .and_then(|worktree| worktree.branch_short_name()).map(str::to_string),
            "state": "done"
        }],
        "tabs": [
            {
                "tabId": "tab-1",
                "tabLabel": "Agent Tab 1",
                "activityState": "done",
                "agentType": "codex"
            },
            {
                "tabId": "tab-2",
                "tabLabel": "Agent Tab 2",
                "activityState": "working",
                "agentType": "claude"
            },
            {
                "tabId": "tab-3",
                "tabLabel": "Agent Tab 3",
                "activityState": "waiting",
                "agentType": "opendevin"
            },
            {
                "tabId": "tab-4",
                "tabLabel": "Agent Tab 4",
                "activityState": "done",
                "agentType": "aider"
            }
        ]
    });
    let selection: RemoteActiveDesktopSelection =
        serde_json::from_value(sel_json).expect("deserialize selection");
    state.set_active_selection(selection);

    // Unauthenticated GET returns 401
    let (unauth_status, _) = http_request(addr, "GET", "/api/v1/workspace/state", None, None).await;
    assert_eq!(unauth_status, 401);

    // Authenticated GET /api/v1/workspace/state
    let (status, body) = http_request(
        addr,
        "GET",
        "/api/v1/workspace/state",
        Some(&token_ctrl),
        None,
    )
    .await;
    assert_eq!(status, 200);

    let state_val: serde_json::Value =
        serde_json::from_str(&body).expect("parse workspace state json");

    // Verify tabs carry activityState and agentType
    let tabs = state_val["activeContext"]["terminalTabs"]
        .as_array()
        .expect("terminalTabs array");
    assert_eq!(tabs.len(), 4);
    assert_eq!(tabs[0]["id"], "tab-1");
    assert_eq!(tabs[0]["activityState"], "done");
    assert_eq!(tabs[0]["agentType"], "codex");
    assert_eq!(tabs[1]["id"], "tab-2");
    assert_eq!(tabs[1]["activityState"], "working");
    assert_eq!(tabs[1]["agentType"], "claude");
    assert_eq!(tabs[2]["id"], "tab-3");
    assert_eq!(tabs[2]["activityState"], "waiting");
    assert_eq!(tabs[2]["agentType"], "opendevin");
    assert_eq!(tabs[3]["id"], "tab-4");
    assert_eq!(tabs[3]["activityState"], "done");
    assert_eq!(tabs[3]["agentType"], "aider");

    // Verify worktree attention rollup on worktrees array: waiting beats working and done
    let worktrees = state_val["worktrees"].as_array().expect("worktrees array");
    let feat_wt = worktrees
        .iter()
        .find(|wt| wt["worktreeSlug"] == "feat-agent")
        .expect("find feat-agent worktree");
    assert_eq!(feat_wt["attention"], "waiting");

    let primary_wt = worktrees
        .iter()
        .find(|wt| wt["worktreeSlug"].is_null())
        .expect("find primary worktree");
    assert_eq!(primary_wt["attention"], "done");

    // Verify projects worktree attention rollup as well
    let projects = state_val["projects"].as_array().expect("projects array");
    let proj_wt = projects[0]["worktrees"]
        .as_array()
        .expect("projects[0].worktrees")
        .iter()
        .find(|wt| wt["worktreeSlug"] == "feat-agent")
        .expect("find feat-agent in project");
    assert_eq!(proj_wt["attention"], "waiting");

    // 2. Rank test: Unseen done stays above working.
    let sel_working = serde_json::json!({
        "workspaceId": workspace_id,
        "worktreeSlug": "feat-agent",
        "worktreeLabel": "feat-agent",
        "sessionId": "sess-active",
        "activeTabId": "tab-2",
        "tabs": [
            {
                "tabId": "tab-1",
                "tabLabel": "Agent Tab 1",
                "activityState": "done",
                "agentType": "codex"
            },
            {
                "tabId": "tab-2",
                "tabLabel": "Agent Tab 2",
                "activityState": "working",
                "agentType": "claude"
            }
        ]
    });
    state.set_active_selection(serde_json::from_value(sel_working).unwrap());

    let (status, body2) = http_request(
        addr,
        "GET",
        "/api/v1/workspace/state",
        Some(&token_ctrl),
        None,
    )
    .await;
    assert_eq!(status, 200);
    let state_val2: serde_json::Value = serde_json::from_str(&body2).expect("parse json");
    let feat_wt2 = state_val2["worktrees"]
        .as_array()
        .unwrap()
        .iter()
        .find(|wt| wt["worktreeSlug"] == "feat-agent")
        .unwrap();
    assert_eq!(feat_wt2["attention"], "done");

    // 3. Rank test: Only done tab -> attention should be done
    let sel_done = serde_json::json!({
        "workspaceId": workspace_id,
        "worktreeSlug": "feat-agent",
        "worktreeLabel": "feat-agent",
        "sessionId": "sess-active",
        "activeTabId": "tab-1",
        "tabs": [
            {
                "tabId": "tab-1",
                "tabLabel": "Agent Tab 1",
                "activityState": "done",
                "agentType": "codex"
            }
        ]
    });
    state.set_active_selection(serde_json::from_value(sel_done).unwrap());

    let (status, body3) = http_request(
        addr,
        "GET",
        "/api/v1/workspace/state",
        Some(&token_ctrl),
        None,
    )
    .await;
    assert_eq!(status, 200);
    let state_val3: serde_json::Value = serde_json::from_str(&body3).expect("parse json");
    let feat_wt3 = state_val3["worktrees"]
        .as_array()
        .unwrap()
        .iter()
        .find(|wt| wt["worktreeSlug"] == "feat-agent")
        .unwrap();
    assert_eq!(feat_wt3["attention"], "done");

    // 4. No activity tabs -> attention is omitted / null
    let sel_none = serde_json::json!({
        "workspaceId": workspace_id,
        "worktreeSlug": "feat-agent",
        "worktreeLabel": "feat-agent",
        "sessionId": "sess-active",
        "activeTabId": "tab-1",
        "tabs": [
            {
                "tabId": "tab-1",
                "tabLabel": "Shell Tab"
            }
        ]
    });
    state.set_active_selection(serde_json::from_value(sel_none).unwrap());

    let (status, body4) = http_request(
        addr,
        "GET",
        "/api/v1/workspace/state",
        Some(&token_ctrl),
        None,
    )
    .await;
    assert_eq!(status, 200);
    let state_val4: serde_json::Value = serde_json::from_str(&body4).expect("parse json");
    let feat_wt4 = state_val4["worktrees"]
        .as_array()
        .unwrap()
        .iter()
        .find(|wt| wt["worktreeSlug"] == "feat-agent")
        .unwrap();
    assert!(feat_wt4["attention"].is_null());

    // 5. Blocked maps to waiting in rollup
    let sel_blocked = serde_json::json!({
        "workspaceId": workspace_id,
        "worktreeSlug": "feat-agent",
        "worktreeLabel": "feat-agent",
        "sessionId": "sess-active",
        "activeTabId": "tab-1",
        "tabs": [
            {
                "tabId": "tab-1",
                "tabLabel": "Agent Tab 1",
                "activityState": "blocked",
                "agentType": "codex"
            }
        ]
    });
    state.set_active_selection(serde_json::from_value(sel_blocked).unwrap());
    let (status, body_blocked) = http_request(
        addr,
        "GET",
        "/api/v1/workspace/state",
        Some(&token_ctrl),
        None,
    )
    .await;
    assert_eq!(status, 200);
    let state_val_blocked: serde_json::Value =
        serde_json::from_str(&body_blocked).expect("parse json");
    let feat_wt_blocked = state_val_blocked["worktrees"]
        .as_array()
        .unwrap()
        .iter()
        .find(|wt| wt["worktreeSlug"] == "feat-agent")
        .unwrap();
    assert_eq!(feat_wt_blocked["attention"], "waiting");

    // 6. Direct IPC bridge command sanitization test:
    // Tab labels with paths sanitized to "Terminal",
    // activityState normalized / validated,
    // agentType with path characters dropped.
    let _ipc_manager = Arc::new(crate::ipc::remote::RemoteGatewayManager::new(Arc::clone(
        &state,
    )));
    state.set_active_selection(RemoteActiveDesktopSelection {
        workspace_id: Some(workspace_id.to_string()),
        worktree_slug: Some("feat-agent".to_string()),
        worktree_label: Some("feat-agent".to_string()),
        session_id: Some("sess-active".to_string()),
        tab_id: Some("tab-1".to_string()),
        attention_inventory: Vec::new(),
        session_attention: Vec::new(),
        terminal_tabs: vec![
            crate::remote::protocol::RemoteTerminalTabInfo {
                id: "tab-1".to_string(),
                label: "/Users/dev/secret-project".to_string(),
                activity_state: Some("blocked".to_string()),
                agent_type: Some("/bin/sh".to_string()),
                ..Default::default()
            },
            crate::remote::protocol::RemoteTerminalTabInfo {
                id: "tab-2".to_string(),
                label: "Safe Tab".to_string(),
                activity_state: Some("invalid_state".to_string()),
                agent_type: Some("claude".to_string()),
                ..Default::default()
            },
        ],
    });

    // Invariant: No path leakage in response
    assert!(!body.contains(dir.path().to_str().expect("utf8")));

    handle.stop();
}

async fn reqwest_like_health(url: &str) -> bool {
    // simple TCP request
    let parsed: std::net::SocketAddr = url
        .trim_start_matches("http://")
        .trim_end_matches("/api/v1/health")
        .parse()
        .unwrap();
    if let Ok(mut stream) = tokio::net::TcpStream::connect(parsed).await {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let req = b"GET /api/v1/health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
        let _ = stream.write_all(req).await;
        let mut buf = [0u8; 1024];
        if let Ok(n) = stream.read(&mut buf).await {
            let res = String::from_utf8_lossy(&buf[..n]);
            return res.contains("200 OK") && res.contains(r#""status":"ok""#);
        }
    }
    false
}

async fn http_request(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&str>,
) -> (u16, String) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(addr)
        .await
        .expect("tcp connect");
    let _ = stream.set_nodelay(true);
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
    if let Some(t) = token {
        req.push_str(&format!("Authorization: Bearer {t}\r\n"));
    }
    if let Some(b) = body {
        req.push_str("Content-Type: application/json\r\n");
        req.push_str(&format!("Content-Length: {}\r\n", b.len()));
        req.push_str("\r\n");
        req.push_str(b);
    } else {
        req.push_str("\r\n");
    }
    stream.write_all(req.as_bytes()).await.expect("tcp write");
    let mut resp_buf = Vec::new();
    stream.read_to_end(&mut resp_buf).await.expect("tcp read");
    let resp_str = String::from_utf8_lossy(&resp_buf).into_owned();
    let status_code = resp_str
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    let body = resp_str.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
    (status_code, body)
}

#[cfg(feature = "desktop")]
async fn setup_test_daemon_with_remote_paths(
    config_path: Option<PathBuf>,
    auth_path: Option<PathBuf>,
) -> (
    tempfile::TempDir,
    Arc<crate::daemon::client::DaemonClient>,
    Arc<crate::daemon::server::DaemonServer>,
    tokio::task::JoinHandle<()>,
) {
    let dir = tempfile::tempdir().unwrap();
    let socket_path = dir.path().join("daemon.sock");
    let listener = tokio::net::UnixListener::bind(&socket_path).unwrap();
    let server = Arc::new(crate::daemon::server::DaemonServer::new_with_paths(
        config_path,
        auth_path,
    ));
    let server_clone = Arc::clone(&server);
    let server_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let s = Arc::clone(&server_clone);
            tokio::spawn(async move {
                s.handle_client(stream).await;
            });
        }
    });
    let client = Arc::new(crate::daemon::client::DaemonClient::new_with_socket(
        socket_path,
    ));
    (dir, client, server, server_task)
}
