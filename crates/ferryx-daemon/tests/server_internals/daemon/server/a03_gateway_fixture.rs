//! In-crate gateway surface fixture. Wire under daemon::server with cfg(test, unix).
//! The outer test launches a dedicated test-binary process with private roots; no canonical
//! daemon discovery is permitted.
use super::*;
use anyhow::{ensure, Context};
use serde::Deserialize;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Exchange {
    token: String,
    device: crate::remote::auth::DeviceInfo,
    machine_id: String,
}

// `kill` lives at `/bin/kill` on macOS and `/usr/bin/kill` on Linux
// distributions, so probe both and fall back to PATH resolution.
fn kill_binary() -> PathBuf {
    let candidates = ["/bin/kill", "/usr/bin/kill"];
    for candidate in candidates {
        let candidate = PathBuf::from(candidate);
        if candidate.is_file() {
            return candidate;
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        for directory in std::env::split_paths(&path) {
            let candidate = directory.join("kill");
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    PathBuf::from(candidates[0])
}

// Owned by the outer process, so inner runtime failure cannot strand a CLI.
struct OwnedGroup(u32);
impl OwnedGroup {
    fn cleanup(&self) -> std::io::Result<()> {
        let group = format!("-{}", self.0);
        let kill = kill_binary();
        let alive = std::process::Command::new(&kill)
            .args(["-0", "--", &group])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        if alive.success() {
            let killed = std::process::Command::new(&kill)
                .args(["-KILL", "--", &group])
                .status()?;
            if !killed.success() {
                return Err(std::io::Error::other("owned group cleanup failed"));
            }
        }
        Ok(())
    }
}
impl Drop for OwnedGroup {
    fn drop(&mut self) {
        if let Err(error) = self.cleanup() {
            eprintln!("A03 CLEANUP ERROR: {error}");
        }
    }
}

async fn handshake(socket: &Path, expected_capabilities: &[&str]) -> anyhow::Result<()> {
    let stream = tokio::net::UnixStream::connect(socket).await?;
    let (read, mut write) = stream.into_split();
    write
        .write_all(
            format!(
                "{{\"type\":\"handshake\",\"version\":{}}}\n",
                DAEMON_PROTOCOL_VERSION
            )
            .as_bytes(),
        )
        .await?;
    let mut reader = tokio::io::BufReader::new(read);
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line)).await??;
    let response: DaemonResponse = serde_json::from_str(&line)?;
    ensure!(
        matches!(response, DaemonResponse::HandshakeOk { version: DAEMON_PROTOCOL_VERSION, pid, .. }
        if pid == std::process::id()),
        "fixture PID handshake mismatch"
    );
    write.write_all(b"{\"type\":\"getCapabilities\"}\n").await?;
    line.clear();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line)).await??;
    let response: DaemonResponse = serde_json::from_str(&line)?;
    ensure!(
        matches!(response, DaemonResponse::CapabilitiesOk { ref capabilities }
        if capabilities.as_slice() == expected_capabilities),
        "local capabilities mismatch: expected {expected_capabilities:?}, got {response:?}"
    );
    write.write_all(b"{\"type\":\"ping\"}\n").await?;
    line.clear();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line)).await??;
    let response: DaemonResponse = serde_json::from_str(&line)?;
    ensure!(
        matches!(response, DaemonResponse::Pong),
        "legacy ping refused"
    );
    println!("A03 UDS protocol={DAEMON_PROTOCOL_VERSION} exact_owner_pid={} capabilities={} legacy_ping=pong", std::process::id(), expected_capabilities.join(","));
    Ok(())
}

async fn expected_local_capabilities(server: &DaemonServer) -> Vec<&'static str> {
    let mut capabilities = vec![
        "sshPasswordV1",
        "dagStreamingV1",
        crate::daemon::protocol::BINARY_STREAM_CAPABILITY,
        crate::daemon::protocol::SSH_TUNNEL_CAPABILITY,
    ];
    if server.paired_hosts.available().await {
        capabilities.push("pairedHostInventoryV1");
        capabilities.push(crate::paired_host::reachability::PAIRED_HOST_REACHABILITY_CAPABILITY);
        capabilities.push(crate::paired_host::platform_view::PAIRED_HOST_PLATFORM_CAPABILITY);
        capabilities.push(crate::paired_host::route_view::PAIRED_HOST_ROUTE_CAPABILITY);
        capabilities.push(crate::daemon::protocol::PAIRED_BROWSER_CAPABILITY);
        capabilities.push("pairedHostE2EV1");
    }
    capabilities.push(crate::paired_host::file_read::PAIRED_FILE_READ_PROXY_CAPABILITY);
    capabilities.push(crate::paired_host::file_write::PAIRED_FILE_WRITE_PROXY_CAPABILITY);
    capabilities.push(crate::paired_host::file_tree::PAIRED_FILE_LIST_PROXY_CAPABILITY);
    capabilities.push(crate::paired_host::file_tree::PAIRED_FILE_MKDIR_PROXY_CAPABILITY);
    capabilities.push(crate::daemon::protocol::WORKSPACE_VIEW_CAPABILITY);
    capabilities.push(crate::daemon::input_fencing::INPUT_FENCING_CAPABILITY);
    // Mirrors the daemon's GetCapabilities surface: handover advertises ownership transfer.
    #[cfg(unix)]
    capabilities.push("sessionOwnershipTransferV1");
    capabilities.push(ferryx_agent_control_proto::AGENT_CONTROL_CAPABILITY);
    capabilities.push(ferryx_agent_control_proto::AGENT_CONTROL_REMOTE_CAPABILITY);
    capabilities.push(ferryx_agent_control_proto::AGENT_CONTROL_EPOCH_CURSOR_CAPABILITY);
    capabilities.push(ferryx_agent_control_proto::AGENT_CONTROL_RECEIPTS_CAPABILITY);
    capabilities.push(ferryx_agent_control_proto::AGENT_CONTROL_ACK_CAPABILITY);
    capabilities.push(ferryx_agent_control_proto::AGENT_CONTROL_EPISODE_ACK_CAPABILITY);
    capabilities.push(ferryx_agent_control_proto::AGENT_CONTROL_CONVERSATION_GUARD_CAPABILITY);
    capabilities.push(ferryx_agent_control_proto::AGENT_CONTROL_SPAWN_CAPABILITY);
    capabilities.push(ferryx_agent_control_proto::AGENT_CONTROL_WAIT_MULTI_CAPABILITY);
    capabilities.push(ferryx_agent_control_proto::AGENT_CONTROL_CHILD_RESULT_CAPABILITY);
    capabilities.push(ferryx_agent_control_proto::AGENT_CONTROL_TURN_RESULT_CAPABILITY);
    #[cfg(feature = "hub")]
    {
        capabilities.push(crate::hub_runtime::SUPERVISOR_DISPATCH_CAPABILITY);
        capabilities.push(crate::hub_runtime::SUPERVISOR_GOAL_CAPABILITY);
        capabilities.push(crate::hub_runtime::SUPERVISOR_REQUEST_CAPABILITY);
        capabilities.push(crate::hub_runtime::SUPERVISOR_READ_CAPABILITY);
    }
    #[cfg(feature = "mail")]
    capabilities.push(crate::daemon::mail_service::MAIL_CAPABILITY);
    capabilities.push(crate::daemon::protocol::GRID_FRAMES_CAPABILITY);
    #[cfg(feature = "hub")]
    {
        capabilities.push(crate::daemon::protocol::LANE_LIFECYCLE_CAPABILITY);
        capabilities.push(crate::hub_runtime::SUPERVISOR_CONVERSE_CAPABILITY);
        capabilities.push(crate::daemon::protocol::SUPERVISOR_CHAT_CAPABILITY);
        capabilities.push(crate::hub_runtime::SUPERVISOR_SETUP_CAPABILITY);
    }
    capabilities.push(ferryx_agent_control_proto::fence::SUPERVISOR_BOTS_CAPABILITY);
    capabilities.push(crate::daemon::protocol::PASTE_CANCEL_CAPABILITY);
    #[cfg(feature = "hub")]
    {
        capabilities.push(crate::hub_runtime::SUPERVISOR_ENGINE_CAPABILITY);
        capabilities.push(crate::hub_runtime::SUPERVISOR_CONTROL_CAPABILITY);
    }
    capabilities.push(crate::daemon::protocol::AGENT_PROMPT_CAPABILITY);
    capabilities.push(crate::daemon::protocol::AGENT_PROMPT_RESOLVE_AMBIGUOUS_CAPABILITY);
    capabilities.push(crate::daemon::protocol::AGENT_LAUNCH_CAPABILITY);
    capabilities.push(crate::daemon::protocol::AGENT_LAUNCH_PROFILE_CAPABILITY);
    capabilities.push(crate::daemon::protocol::SETUP_COMMAND_CAPABILITY);
    capabilities.push(crate::daemon::protocol::SHELL_ENV_CAPABILITY);
    #[cfg(feature = "hub")]
    capabilities.push(crate::daemon::protocol::AGENT_MEMORY_BLOCK_CAPABILITY);
    capabilities.push(crate::daemon::protocol::TERMINAL_CONTINUE_CAPABILITY);
    capabilities.push(crate::daemon::protocol::CONTROL_STREAM_CAPABILITY);
    capabilities.push(crate::remote::reference_chat::REFERENCE_HISTORY_DELTA_V1);
    capabilities.push(crate::remote::reference_chat::REFERENCE_PAYLOAD_V1);
    capabilities.push(crate::remote::reference_chat::REFERENCE_SEND_QUEUE_V1);
    capabilities.push(crate::remote::reference_chat::REFERENCE_IMAGE_V1_CAPABILITY);
    capabilities.push(crate::remote::reference_chat::REFERENCE_WORKSPACE_FILES_V1_CAPABILITY);
    capabilities.push(crate::daemon::protocol::PANE_CHAT_FORWARD_CAPABILITY);
    capabilities.push(crate::daemon::protocol::DESKTOP_REFERENCE_CHAT_V2_CAPABILITY);
    capabilities.extend([
        crate::daemon::protocol::AGENT_GUARD_V1,
        crate::daemon::protocol::INBOX_ASK_V1,
        crate::daemon::protocol::SESSION_TRIAGE_V1,
        crate::daemon::protocol::SCHEDULED_SEND_V1,
        crate::daemon::protocol::INPUT_ACK_V1,
        crate::daemon::protocol::HISTORY_SEARCH_V1,
        crate::daemon::protocol::HISTORY_READ_V1,
        crate::daemon::protocol::COMMIT_ATTRIBUTION_V1,
        crate::daemon::protocol::ACCOUNT_PROFILES_V1,
        crate::daemon::protocol::RESOURCE_PRESSURE_V1,
    ]);
    #[cfg(feature = "remote-desktop")]
    capabilities.push(crate::daemon::protocol::REMOTE_DESKTOP_CAPABILITY);
    #[cfg(feature = "remote-desktop")]
    capabilities.push(crate::daemon::protocol::REMOTE_DESKTOP_MIC_CAPABILITY);
    #[cfg(feature = "remote-desktop")]
    capabilities.push(crate::daemon::protocol::REMOTE_DESKTOP_AGENT_CAPABILITY);
    capabilities.push(crate::daemon::protocol::REMOTE_DESKTOP_SHARE_CAPABILITY);
    // Mirrors GetCapabilities: vaultBrokerV1 is present when the broker holds its writer lock
    // (enabled via FERRYX_VAULT_HOME in tests) and absent when disabled or stopped.
    if server.vault.is_ready() {
        capabilities.push(crate::daemon::protocol::VAULT_BROKER_CAPABILITY);
    }
    if server.browser_registry.is_available() {
        capabilities.push(crate::daemon::protocol::BROWSER_REGISTRY_CAPABILITY);
    }
    capabilities.push(crate::daemon::protocol::BROWSER_PROFILE_HANDOVER_CAPABILITY);
    if server.browser_sync.is_available() {
        capabilities.push(crate::daemon::protocol::BROWSER_SYNC_CAPABILITY);
    }
    capabilities.push(crate::daemon::protocol::LIST_SESSION_SUMMARIES_CAPABILITY);
    capabilities.push(crate::daemon::protocol::RESOURCE_PROCESSES_CAPABILITY);
    capabilities.push(crate::daemon::protocol::DAEMON_PERMISSIONS_CAPABILITY);
    capabilities.push(crate::daemon::protocol::HANDSHAKE_FULL_CAPABILITIES_V1);
    capabilities.push(crate::daemon::protocol::LOCAL_SPLIT_LIFECYCLE_CAPABILITY);
    capabilities.push(crate::daemon::protocol::CLOSE_WORKSPACE_SESSIONS_CAPABILITY);
    capabilities.push(crate::daemon::control::CONTROL_CAPABILITY);
    capabilities.push(crate::daemon::protocol::PANE_CONTINUITY_CAPABILITY);
    capabilities.push(crate::daemon::protocol::PAIRED_CLOSE_INTENT_CAPABILITY);
    capabilities.push(crate::daemon::protocol::LAYOUT_CURRENT_READ_CAPABILITY);
    capabilities
}

async fn scenario(root: &Path, machine: bool) -> anyhow::Result<()> {
    use crate::remote::auth::{DeviceAccessScope, DevicePermission};
    let runtime = root.join("runtime");
    for path in [&runtime, &root.join("home"), &root.join("data/remote")] {
        std::fs::create_dir_all(path)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    let socket = runtime.join("daemon.sock");
    let listener = tokio::net::UnixListener::bind(&socket)?;
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
    let server = Arc::new(DaemonServer::new_with_paths(
        Some(root.join("data/remote/config.json")),
        Some(root.join("data/remote/remote-auth.json")),
    ));
    let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel();
    let owner = Arc::clone(&server);
    let uds = tokio::spawn(async move {
        let mut clients = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                _ = &mut stop_rx => break,
                accepted = listener.accept() => {
                    let (stream, _) = accepted?;
                    let owner = Arc::clone(&owner);
                    clients.spawn(async move { owner.handle_client(stream).await });
                }
            }
        }
        clients.shutdown().await;
        Ok::<_, std::io::Error>(())
    });
    let relay_state = ferryx_relay::relay_server::RelayState::new_with_key_store(
        vec![],
        root.join("relay-keys.json"),
    )
    .map_err(anyhow::Error::msg)?;
    let relay_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let relay_url = format!("http://{}", relay_listener.local_addr()?);
    let (relay_stop, relay_shutdown) = tokio::sync::oneshot::channel();
    let relay = tokio::spawn(async move {
        axum::serve(
            relay_listener,
            ferryx_relay::relay_server::relay_router(relay_state)
                .into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .with_graceful_shutdown(async {
            let _ = relay_shutdown.await;
        })
        .await
    });
    let result = async {
        let vault_enabled = crate::vault::broker_starts_in_this_process();
        if vault_enabled {
            server.vault.start(crate::vault::vault_home()).await;
            ensure!(
                server.vault.is_ready(),
                "vault broker enabled via FERRYX_VAULT_HOME did not become ready: {:?}",
                server.vault.status()
            );
        }
        server.configure_gateway(RemoteGatewayConfig {
            mode: RemoteNetworkMode::Relay, port: 0,
            relay_url: Some(relay_url.clone()), ..Default::default()
        }).await.map_err(anyhow::Error::msg)?;
        let local_capabilities = expected_local_capabilities(&server).await;
        ensure!(
            local_capabilities.contains(&crate::daemon::protocol::VAULT_BROKER_CAPABILITY)
                == (vault_enabled && server.vault.is_ready()),
            "vaultBrokerV1 expectation disagrees with broker readiness"
        );
        handshake(&socket, &local_capabilities).await?;
        let expected = if machine { DeviceAccessScope::Machine } else { DeviceAccessScope::Mirror };
        let grant = server.remote_state.auth_manager
            .issue_test_grant(DevicePermission::Control, expected)
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        let client = reqwest::Client::builder().no_proxy()
            .redirect(reqwest::redirect::Policy::none()).timeout(Duration::from_secs(8)).build()?;
        let address = server.remote_state.bound_address.read().clone().context("gateway bound address")?;
        let gateway = format!("http://{address}");
        let response = client.post(format!("{gateway}/api/v1/pair/exchange"))
            .header("content-type", "application/json")
            .body(serde_json::to_vec(&serde_json::json!({
                "code": grant,
                "deviceName": "A03 owner",
                "accessScope": "machine",
                "permission": "control",
                "clientType": "desktop"
            }))?)
            .send().await?;
        ensure!(response.status().is_success(), "gateway exchange failed");
        let exchange: Exchange = serde_json::from_slice(&response.bytes().await?)?;
        ensure!(exchange.device.access_scope == expected, "exchange scope upgraded");
        ensure!(exchange.device.permission == DevicePermission::Control, "permission mismatch");
        let capability_url = format!("{gateway}/api/v1/capabilities");
        ensure!(client.get(&capability_url).send().await?.status() == 401, "anonymous capability admitted");
        let caps = client.get(&capability_url).bearer_auth(&exchange.token).send().await?;
        ensure!(caps.status() == 200, "authenticated capability refused");
        ensure!(caps.headers().get("cache-control").is_some_and(|v| v == "no-store"), "capability cacheable");
        let value: serde_json::Value = serde_json::from_slice(&caps.bytes().await?)?;
        let _: crate::remote::machine_protocol::Capabilities = serde_json::from_value(value.clone())?;
        ensure!(value["machineId"] == exchange.machine_id, "machine identity changed");
        ensure!(value["accessScope"] == serde_json::to_value(expected)?, "capability scope mismatch");
        let machine_terminal_ready = server.remote_state.machine_services.as_ref().is_some_and(|services| services.workspaces.catalog().is_ok() && services.workspaces.journal.session_revision().is_ok());
        let expected_capabilities = if machine {
            let mut capabilities = vec!["directoryBrowseV1", "machineWorkspaceV1", "managedWorktreesV1", "worktreeRetireV1", "agentStateResetV1", "sshWorktreeDeleteV1", "sshWorktreeDeletePanesV1", "pairedPasteUploadV1", "pairedPasteUploadV2", "pairedFileReadV1", "pairedFileWriteV1", "vaultSyncV1", "vaultCausalV1", "remoteApprovalV1", "pairedFileListV1", "pairedFileMkdirV1", "layoutSyncV1", "workspaceViewV1", "paneContinuityV1"];
            capabilities.push(crate::remote::repo_discovery::REPO_DISCOVERY_CAPABILITY);
            capabilities.push(crate::remote::resources_api::RESOURCE_USAGE_CAPABILITY);
            capabilities.push(crate::remote::resources_api::RESOURCE_PROCESSES_CAPABILITY);
            if machine_terminal_ready { capabilities.push("terminalCreateV1"); capabilities.push("terminalStreamV1"); capabilities.push(crate::remote::machine_protocol::EXTERNAL_WORKTREE_SPAWN_CAPABILITY); capabilities.push(crate::daemon::protocol::TERMINAL_CONTINUE_CAPABILITY); capabilities.push(crate::remote::machine_protocol::SESSION_AGENT_LAUNCH_CAPABILITY); capabilities.push(crate::remote::machine_protocol::SHELL_PREFERENCE_CAPABILITY); capabilities.push(crate::remote::machine_protocol::SESSION_OPENER_CAPABILITY); capabilities.push(crate::remote::reference_chat::REFERENCE_HISTORY_DELTA_V1); capabilities.push(crate::remote::reference_chat::REFERENCE_PAYLOAD_V1); capabilities.push(crate::remote::reference_chat::REFERENCE_IMAGE_V1_CAPABILITY); capabilities.push(crate::remote::reference_chat::REFERENCE_WORKSPACE_FILES_V1_CAPABILITY); capabilities.push("worktreeFileReadV2"); capabilities.push(crate::remote::worktree_file_stream::WORKTREE_FILE_STREAM_CAPABILITY); capabilities.push(crate::remote::reference_chat::control::REFERENCE_COMPOSER_CONTROL_CAPABILITY); capabilities.push(crate::remote::reference_chat::REFERENCE_SEND_QUEUE_V1); }
            // DAG streaming is advertised whenever the catalog that resolves remote
            // roots is readable, independent of terminal readiness.
            if server.remote_state.machine_services.as_ref().is_some_and(|services| services.workspaces.catalog().is_ok()) {
                capabilities.push(crate::remote::dag_api::DAG_STREAM_CAPABILITY);
            }
            // The forwarded RPC socket needs only the machine Control scope this branch already
            // requires, so every machine-control host advertises it.
            capabilities.push(crate::remote::cloud_socket::SOCKET_FORWARD_CAPABILITY);
            capabilities.push(crate::remote::exec_api::EXEC_CAPABILITY);
            capabilities.push(crate::remote::exec_api::EXEC_JOBS_CAPABILITY);
            capabilities.push(crate::remote::tcp_forward::TCP_FORWARD_CAPABILITY);
            capabilities.push(crate::remote::ssh_server::SSH_CAPABILITY);
            capabilities.push(ferryx_agent_control_proto::AGENT_CONTROL_CAPABILITY);
            capabilities.push(ferryx_agent_control_proto::AGENT_CONTROL_REMOTE_CAPABILITY);
            capabilities.push(ferryx_agent_control_proto::AGENT_CONTROL_EPOCH_CURSOR_CAPABILITY);
            capabilities.push(ferryx_agent_control_proto::AGENT_CONTROL_RECEIPTS_CAPABILITY);
            capabilities.push(ferryx_agent_control_proto::AGENT_CONTROL_ACK_CAPABILITY);
            capabilities.push(ferryx_agent_control_proto::AGENT_CONTROL_EPISODE_ACK_CAPABILITY);
            capabilities.push(ferryx_agent_control_proto::AGENT_CONTROL_CONVERSATION_GUARD_CAPABILITY);
            capabilities.push(ferryx_agent_control_proto::fence::SUPERVISOR_FENCE_CAPABILITY);
            capabilities.push(ferryx_agent_control_proto::fence::SUPERVISOR_BOTS_CAPABILITY);
            capabilities.push(ferryx_agent_control_proto::AGENT_CONTROL_SPAWN_CAPABILITY);
            capabilities.push(ferryx_agent_control_proto::AGENT_CONTROL_WAIT_MULTI_CAPABILITY);
            capabilities.push(ferryx_agent_control_proto::AGENT_CONTROL_CHILD_RESULT_CAPABILITY);
            capabilities.push(ferryx_agent_control_proto::AGENT_CONTROL_TURN_RESULT_CAPABILITY);
            capabilities.push(crate::remote::machine_protocol::PANEL_SESSION_EVENTS_CAPABILITY);
            capabilities.push(crate::remote::machine_protocol::MACHINE_EVENTS_HEARTBEAT_CAPABILITY);
            // One browser command per request, on the same backend the remote UI drives.
            capabilities.push(crate::remote::server::BROWSER_REMOTE_CAPABILITY);
            // Full ticketed browser-agent WebSocket (`/api/v1/browser/agent`).
            capabilities.push(crate::remote::server::BROWSER_AGENT_CAPABILITY);
            // One-shot single-site login handoff (`/api/v1/browser/login-handoff`).
            capabilities.push(crate::remote::server::BROWSER_LOGIN_HANDOFF_CAPABILITY);
            // Dedicated browser handoff wire routes (`request-help`, `done-handoff`, `handoff-status`).
            capabilities.push(crate::remote::server::BROWSER_HANDOFF_CAPABILITY);
            #[cfg(feature = "hub")]
            if crate::hub_runtime::supervisor_available() {
                capabilities.push("worktreeLaneActionsV1");
                capabilities.push(crate::remote::server::supervisor_api::SUPERVISOR_CAPABILITY);
                capabilities.push(crate::remote::server::supervisor_api::SUPERVISOR_OBSERVE_CAPABILITY);
                capabilities.push(crate::remote::server::supervisor_api::SUPERVISOR_LANE_LIFECYCLE_CAPABILITY);
                capabilities.push(crate::remote::server::supervisor_api::SUPERVISOR_PEER_CAPABILITY);
                capabilities.push(
                    crate::remote::server::agent_control_service::SUPERVISOR_DECISION_REPLY_CAPABILITY,
                );
            }
            // get_capabilities appends these after the named set, for a machine Control device,
            // on the same predicates.
            #[cfg(feature = "remote-desktop")]
            if server.remote_state.remote_desktop.is_capable().await {
                capabilities.push(crate::daemon::protocol::REMOTE_DESKTOP_CAPABILITY);
                capabilities.push(crate::daemon::protocol::REMOTE_DESKTOP_AGENT_CAPABILITY);
            }
            capabilities.extend(crate::daemon::protocol::TEAM_MACHINE_CAPABILITIES);
            // The grant pairs the host owner (Machine+Control, no account machine id), so mail is offered.
            #[cfg(feature = "mail")]
            capabilities.push(crate::daemon::mail_service::MAIL_CAPABILITY);
            #[cfg(feature = "mail")]
            capabilities.push(crate::daemon::mail_service::MAIL_SCHEDULE_HANDOFF_CAPABILITY);
            serde_json::json!(capabilities)
        } else if machine_terminal_ready {
            serde_json::json!([
                crate::remote::reference_chat::REFERENCE_HISTORY_DELTA_V1,
                crate::remote::reference_chat::REFERENCE_PAYLOAD_V1,
                crate::remote::reference_chat::REFERENCE_IMAGE_V1_CAPABILITY,
                crate::remote::reference_chat::REFERENCE_WORKSPACE_FILES_V1_CAPABILITY,
                "worktreeFileReadV2",
                crate::remote::worktree_file_stream::WORKTREE_FILE_STREAM_CAPABILITY,
                crate::remote::reference_chat::control::REFERENCE_COMPOSER_CONTROL_CAPABILITY,
                crate::remote::reference_chat::REFERENCE_SEND_QUEUE_V1,
                crate::remote::server::BROWSER_HANDOFF_CAPABILITY,
            ])
        } else {
            serde_json::json!([crate::remote::server::BROWSER_HANDOFF_CAPABILITY])
        };
        ensure!(value["capabilities"] == expected_capabilities, "machine capability contract mismatch: expected {expected_capabilities}, got {}", value["capabilities"]);
        ensure!(!value.to_string().contains(&root.to_string_lossy().to_string()), "capability leaks private path");
        ensure!(client.get(&capability_url).bearer_auth("invalid-credential").send().await?.status() == 401,
            "malformed credential admitted");
        let browse_root = root.join("home/owner-browse");
        std::fs::create_dir_all(browse_root.join("visible"))?;
        std::fs::create_dir_all(browse_root.join(".hidden"))?;
        std::fs::write(browse_root.join("sentinel"), b"unchanged")?;
        let response = client.get(format!("{gateway}/api/v1/fs/directories"))
            .query(&[("path", browse_root.to_str().context("private path encoding")?)])
            .bearer_auth(&exchange.token).send().await?;
        ensure!(response.status().as_u16() == if machine { 200 } else { 403 }, "directory admission mismatch");
        ensure!(response.headers().get("cache-control").is_some_and(|v| v == "no-store"), "directory response cacheable");
        let bytes = response.bytes().await?;
        if machine {
            let listing: crate::remote::machine_protocol::Directories = serde_json::from_slice(&bytes)?;
            ensure!(Path::new(&listing.path) == browse_root.canonicalize()?, "directory root mismatch");
            ensure!(Path::new(&listing.home_path) == root.join("home").canonicalize()?, "directory home mismatch");
            ensure!(listing.parent_path.as_deref().map(Path::new) == Some(root.join("home").canonicalize()?.as_path()), "directory parent mismatch");
            ensure!(!listing.truncated && listing.entries.len() == 1, "directory projection incomplete");
            ensure!(listing.entries[0].name == "visible" && !listing.entries[0].hidden && Path::new(&listing.entries[0].path) == browse_root.join("visible").canonicalize()?, "directory entry mismatch");
        } else {
            let error: crate::remote::machine_protocol::ErrorEnvelope = serde_json::from_slice(&bytes)?;
            ensure!(error.error.code == "MACHINE_ACCESS_REQUIRED", "mirror directory scope refusal mismatch");
            ensure!(!String::from_utf8_lossy(&bytes).contains(browse_root.to_str().context("private path encoding")?), "mirror directory error leaks path");
        }
        ensure!(std::fs::read(browse_root.join("sentinel"))? == b"unchanged", "browse changed sentinel");
        let response = client.post(format!("{gateway}/api/v1/sessions"))
            .bearer_auth(&exchange.token).send().await?;
        ensure!(response.status().as_u16() == if machine { 400 } else { 403 }, "session admission mismatch");
        let error: crate::remote::machine_protocol::ErrorEnvelope = serde_json::from_slice(&response.bytes().await?)?;
        ensure!(error.error.code == if machine { "INVALID_REQUEST" } else { "MACHINE_ACCESS_REQUIRED" }, "session refusal mismatch");
        println!("A03 DIRECTORY scope={expected:?} status={} native_projection_verified={} sentinel_unchanged=true sessions_status={}", if machine {200} else {403}, machine, if machine {400} else {403});
        ensure!(server.remote_state.auth_manager.revoke_device(&exchange.device.id)?, "revoke failed");
        let probes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed = Arc::clone(&probes);
        *server.remote_state.identity_probe.write() = Some(Arc::new(move || {
            observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }));
        ensure!(client.get(&capability_url).bearer_auth(&exchange.token).send().await?.status() == 401,
            "revoked capability admitted");
        ensure!(probes.load(std::sync::atomic::Ordering::SeqCst) == 0, "revoked request probed identity");
        handshake(&socket, &local_capabilities).await?;
        println!("A03 CAPABILITIES {value}");
        println!("A03 SURFACE scope={expected:?} permission=Control relay_exchange=200 capabilities=200 anonymous=401 revoked=401 machine_capabilities={expected_capabilities}");
        Ok::<_, anyhow::Error>(())
    }.await;
    let stopped = server
        .configure_gateway(RemoteGatewayConfig::default())
        .await;
    server.vault.stop().await;
    let uds_signalled = stop_tx.send(());
    let relay_signalled = relay_stop.send(());
    let uds_joined = tokio::time::timeout(Duration::from_secs(5), uds).await;
    let relay_joined = tokio::time::timeout(Duration::from_secs(5), relay).await;
    stopped.map_err(anyhow::Error::msg)?;
    ensure!(
        uds_signalled.is_ok() && relay_signalled.is_ok(),
        "listener shutdown channel failed"
    );
    uds_joined???;
    relay_joined???;
    std::fs::remove_file(socket)?;
    result
}

#[test]
fn a03_private_gateway_surface() -> anyhow::Result<()> {
    // This entry must be explicitly invoked in an isolated process, not skipped
    // into a falsely green normal suite when fixture prerequisites are absent.
    let Some(root) = std::env::var_os("A03_PRIVATE_ROOT") else {
        let root = tempfile::Builder::new()
            .prefix("a03-gw-")
            .tempdir_in("/tmp")?;
        let private_root = root.path().canonicalize()?;
        for directory in [
            "home",
            "sessions",
            "runtime",
            "data",
            "xdg-config",
            "xdg-cache",
            "xdg-data",
            "tmp",
        ] {
            std::fs::create_dir(private_root.join(directory))?;
        }
        let exe = std::env::current_exe()?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let result = runtime.block_on(async {
            let mut command = tokio::process::Command::new(exe);
            command
                .args([
                    "daemon::server::a03_gateway_fixture::a03_private_gateway_surface",
                    "--exact",
                    "--nocapture",
                ])
                .env_clear()
                .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
                .env("A03_PRIVATE_ROOT", &private_root)
                .env(
                    crate::test_support::hermetic_home::ISOLATED_HOME_ENV,
                    private_root.join("home"),
                )
                .env("FERRYX_SESSION_DIR", private_root.join("sessions"))
                .env(
                    "FERRYX_AGENT_STATE_SOCKET",
                    private_root.join("runtime/agent.sock"),
                )
                .env("XDG_CONFIG_HOME", private_root.join("xdg-config"))
                .env("XDG_CACHE_HOME", private_root.join("xdg-cache"))
                .env("XDG_DATA_HOME", private_root.join("xdg-data"))
                .env("XDG_RUNTIME_DIR", private_root.join("runtime"))
                .env("TMPDIR", private_root.join("tmp"))
                .env("TMP", private_root.join("tmp"))
                .env("TEMP", private_root.join("tmp"))
                .env("HOME", private_root.join("home"))
                .env("FERRYX_DATA_DIR", private_root.join("data"))
                .env("FERRYX_RUNTIME_DIR", private_root.join("runtime"))
                .env_remove("FERRYX_MACHINE_TOKEN")
                .env_remove("FERRYX_RELAY_URL")
                .kill_on_drop(true);
            // Forward the platform dynamic-loader search path so the child test
            // binary resolves the same libraries: DYLD_* on macOS, LD_LIBRARY_PATH
            // on Linux distributions.
            let loader_path = if cfg!(target_os = "macos") {
                "DYLD_FALLBACK_LIBRARY_PATH"
            } else {
                "LD_LIBRARY_PATH"
            };
            if let Some(libraries) = std::env::var_os(loader_path) {
                command.env(loader_path, libraries);
            }
            command.as_std_mut().process_group(0);
            // Capture the child's output so a failure reports why the isolated
            // scenario failed instead of only its exit status.
            command.stdout(Stdio::piped()).stderr(Stdio::piped());
            let mut child = command.spawn()?;
            let pid = child.id().context("fixture child PID")?;
            let group = OwnedGroup(pid);
            let mut child_stdout = child.stdout.take().context("fixture child stdout")?;
            let mut child_stderr = child.stderr.take().context("fixture child stderr")?;
            let stdout_task = tokio::spawn(async move {
                let mut bytes = Vec::new();
                child_stdout.read_to_end(&mut bytes).await.map(|_| bytes)
            });
            let stderr_task = tokio::spawn(async move {
                let mut bytes = Vec::new();
                child_stderr.read_to_end(&mut bytes).await.map(|_| bytes)
            });
            let status = match tokio::time::timeout(Duration::from_secs(180), child.wait()).await {
                Ok(status) => status?,
                Err(error) => {
                    group.cleanup()?;
                    child.wait().await?;
                    return Err(error.into());
                }
            };
            group.cleanup()?;
            let child_stdout = String::from_utf8_lossy(&stdout_task.await??).into_owned();
            let child_stderr = String::from_utf8_lossy(&stderr_task.await??).into_owned();
            print!("{child_stdout}");
            println!("A03 CLEANUP exact_fixture_pid={pid} reaped=true exit={status}");
            ensure!(
                status.success(),
                "isolated gateway scenario failed ({status})\n--- child stdout ---\n{child_stdout}\n--- child stderr ---\n{child_stderr}"
            );
            Ok::<_, anyhow::Error>(())
        });
        root.close()?;
        println!("A03 CLEANUP outer_private_root_removed=true");
        return result;
    };
    let root = PathBuf::from(root).canonicalize()?;
    for key in ["HOME", "FERRYX_DATA_DIR", "FERRYX_RUNTIME_DIR"] {
        let value = PathBuf::from(std::env::var_os(key).with_context(|| format!("missing {key}"))?);
        ensure!(
            value.starts_with(&root) && value != root,
            "ambient fixture path refused"
        );
    }
    ensure!(
        std::env::var_os("FERRYX_MACHINE_TOKEN").is_none(),
        "ambient relay credential refused"
    );
    for machine in [false, true] {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        let result = runtime.block_on(scenario(&root, machine));
        // Drops all otherwise detached gateway tasks before removing private data.
        runtime.shutdown_timeout(Duration::from_secs(5));
        result?;
    }
    println!(
        "A03 CLEANUP fixture_pid={} runtimes_stopped=true sockets_removed=true",
        std::process::id()
    );
    Ok(())
}

#[tokio::test]
async fn a03_vault_capability_tracks_broker_readiness() -> anyhow::Result<()> {
    let root = tempfile::Builder::new()
        .prefix("a03-vault-cap-")
        .tempdir_in("/tmp")?;
    let runtime = root.path().join("runtime");
    let vault_home = root.path().join("vault");
    std::fs::create_dir_all(&runtime)?;
    std::fs::create_dir_all(&vault_home)?;
    let socket = runtime.join("daemon.sock");
    let listener = tokio::net::UnixListener::bind(&socket)?;
    let server = Arc::new(DaemonServer::new_with_paths(
        Some(root.path().join("config.json")),
        Some(root.path().join("auth.json")),
    ));
    let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel();
    let owner = Arc::clone(&server);
    let uds = tokio::spawn(async move {
        let mut clients = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                _ = &mut stop_rx => break,
                accepted = listener.accept() => {
                    let (stream, _) = accepted?;
                    let owner = Arc::clone(&owner);
                    clients.spawn(async move { owner.handle_client(stream).await });
                }
            }
        }
        clients.shutdown().await;
        Ok::<_, std::io::Error>(())
    });

    let result = async {
        // Disabled / not ready: vaultBrokerV1 must be absent.
        let disabled_caps = expected_local_capabilities(&server).await;
        ensure!(
            !disabled_caps.contains(&crate::daemon::protocol::VAULT_BROKER_CAPABILITY),
            "vaultBrokerV1 must be absent when broker is not ready"
        );
        handshake(&socket, &disabled_caps).await?;

        // Ready: vaultBrokerV1 must be explicitly expected and advertised.
        #[cfg(target_os = "linux")]
        unsafe {
            std::env::set_var("KEYFERRYX_ALLOW_FILE_IDENTITY", "1");
        }
        let presence: Arc<dyn keyferryx_core::presence::Presence> =
            Arc::new(keyferryx_core::presence::ScriptedPresence::new(Vec::new()));
        // The broker keeps its identity in memory: this test is about the capability tracking
        // readiness, and keyferryx's platform store on macOS is the login keychain, which is
        // locked in an SSH or launchd background session (KeychainUnavailable).
        let host = crate::vault::VaultBrokerHost::start_in_with_identity(
            vault_home,
            runtime,
            presence,
            Duration::ZERO,
            Arc::new(keyferryx_core::identity::MemoryStore::default()),
        )
        .await;
        server.vault.publish(host).await;
        ensure!(
            server.vault.is_ready(),
            "isolated vault broker did not become ready: {:?}",
            server.vault.status()
        );
        let ready_caps = expected_local_capabilities(&server).await;
        ensure!(
            ready_caps.contains(&crate::daemon::protocol::VAULT_BROKER_CAPABILITY),
            "vaultBrokerV1 must be present when broker is ready"
        );
        handshake(&socket, &ready_caps).await?;

        // Stopped: vaultBrokerV1 must disappear again.
        server.vault.stop().await;
        let stopped_caps = expected_local_capabilities(&server).await;
        ensure!(
            !stopped_caps.contains(&crate::daemon::protocol::VAULT_BROKER_CAPABILITY),
            "vaultBrokerV1 must be absent after broker stop"
        );
        handshake(&socket, &stopped_caps).await?;
        Ok::<_, anyhow::Error>(())
    }
    .await;

    server.vault.stop().await;
    let _ = stop_tx.send(());
    let _ = tokio::time::timeout(Duration::from_secs(5), uds).await;
    result
}
