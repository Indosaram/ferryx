//! Capability names, terminal preferences and session listing.

use super::*;

pub async fn get_terminal_preferences(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
) -> Result<Json<crate::terminal::TerminalPreferences>, (StatusCode, String)> {
    let token =
        extract_token(&headers).ok_or((StatusCode::UNAUTHORIZED, "Missing auth token".into()))?;
    ferryx_foundation::blocking::run_blocking(move || {
        Ok((|| {
            state
                .auth_manager
                .validate_token(&token)
                .map_err(|_| (StatusCode::UNAUTHORIZED, "Invalid or revoked token".into()))?;
            let preferences = crate::terminal::load_terminal_preferences();
            // This legacy display endpoint is not machine execution configuration.
            let remote = crate::terminal::TerminalPreferences {
                source_path: None,
                default_shell: None,
                ..preferences
            };
            state
                .auth_manager
                .validate_token(&token)
                .map_err(|_| (StatusCode::UNAUTHORIZED, "Invalid or revoked token".into()))?;
            Ok(Json(remote))
        })())
    })
    .await
    .map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Preferences unavailable".into(),
        )
    })?
}

/// The identity fields the capability document publishes for reference-chat clients.
///
/// `referenceHostId` is the owning host's OWN reference-chat identity — `FERRYX_HOST_ID` where
/// the deployment sets one, `local` otherwise ([`reference_files::reference_host_id`]) — and it
/// is the only host id a reference-chat target may name. It is published as its own field on
/// purpose: `machineId` is the host's pairing identity, a different value, and a client that
/// substituted one for the other would name a host this gateway refuses.
///
/// `referenceOwnerId` is the gateway incarnation's OWN reference-chat owner identity, minted at
/// construction and stable for that incarnation. It is published for the same reason the host id
/// is: a target must name the owner this gateway will compare against, and the value must not be
/// inferable from the caller's own request.
///
/// Pure and explicit: the caller supplies all three ids, so the field names and the separation
/// between them are testable without touching the process environment.
pub fn reference_chat_capability_identity(
    machine_id: &str,
    reference_host_id: &str,
    reference_owner_id: &str,
) -> serde_json::Map<String, serde_json::Value> {
    let mut fields = serde_json::Map::new();
    fields.insert(
        "machineId".to_string(),
        serde_json::Value::String(machine_id.to_string()),
    );
    fields.insert(
        "referenceHostId".to_string(),
        serde_json::Value::String(reference_host_id.to_string()),
    );
    fields.insert(
        "referenceOwnerId".to_string(),
        serde_json::Value::String(reference_owner_id.to_string()),
    );
    fields
}

/// Names advertised on `GET /api/v1/capabilities`.
///
/// Machine powers stay on a Machine-scope Control device. Reference-chat history and
/// payload reads are served to any device, including View, so those two names are
/// advertised whenever the terminal is ready. Composer control stays Control-only.
/// `terminalContinueV1` stays machine-only: session create still requires Machine scope.
pub fn gateway_capability_names(
    machine_services: bool,
    machine_scope: bool,
    control: bool,
    terminal_ready: bool,
    catalog_ok: bool,
    supervisor: bool,
) -> Vec<&'static str> {
    let mut capabilities = Vec::new();
    if machine_services && machine_scope && control {
        capabilities.extend([
            "directoryBrowseV1",
            "machineWorkspaceV1",
            "managedWorktreesV1",
            "worktreeRetireV1",
            "agentStateResetV1",
            "sshWorktreeDeleteV1",
            "sshWorktreeDeletePanesV1",
            "pairedPasteUploadV1",
            "pairedPasteUploadV2",
            crate::paired_host::file_read::PAIRED_FILE_READ_CAPABILITY,
            crate::paired_host::file_write::PAIRED_FILE_WRITE_CAPABILITY,
        ]);
        // Advertised whenever a machine peer with Control may call it. The broker's readiness is
        // deliberately not part of this decision: a host that drops the capability while its
        // broker restarts would make a paired device treat the vault as unsupported and stop
        // retrying, while each route already answers `VAULT_BROKER_UNAVAILABLE` and is
        // retryable until the successor generation takes the writer lock.
        capabilities.push(crate::vault::VAULT_SYNC_CAPABILITY);
        capabilities.push(crate::vault::VAULT_CAUSAL_CAPABILITY);
        capabilities.push(crate::vault::REMOTE_APPROVAL_CAPABILITY);
        capabilities.push(crate::paired_host::file_tree::PAIRED_FILE_LIST_CAPABILITY);
        capabilities.push(crate::paired_host::file_tree::PAIRED_FILE_MKDIR_CAPABILITY);
        capabilities.push(crate::remote::machine_protocol::LAYOUT_SYNC_CAPABILITY);
        capabilities.push(crate::daemon::protocol::WORKSPACE_VIEW_CAPABILITY);
        capabilities.push(crate::daemon::protocol::PANE_CONTINUITY_CAPABILITY);
        // Lets the continuity harness play a host older than the capability.
        #[cfg(feature = "test-support")]
        if std::env::var_os("FERRYX_TEST_WITHOUT_PANE_CONTINUITY").is_some() {
            capabilities
                .retain(|name| *name != crate::daemon::protocol::PANE_CONTINUITY_CAPABILITY);
        }
        capabilities.push(crate::remote::repo_discovery::REPO_DISCOVERY_CAPABILITY);
        capabilities.push(crate::remote::resources_api::RESOURCE_USAGE_CAPABILITY);
        capabilities.push(crate::remote::resources_api::RESOURCE_PROCESSES_CAPABILITY);
        if terminal_ready {
            capabilities.push("terminalCreateV1");
            capabilities.push("terminalStreamV1");
            capabilities.push(crate::remote::machine_protocol::EXTERNAL_WORKTREE_SPAWN_CAPABILITY);
            capabilities.push(crate::daemon::protocol::TERMINAL_CONTINUE_CAPABILITY);
            capabilities.push(crate::remote::machine_protocol::SESSION_AGENT_LAUNCH_CAPABILITY);
            capabilities.push(crate::remote::machine_protocol::SHELL_PREFERENCE_CAPABILITY);
            capabilities.push(crate::remote::machine_protocol::SESSION_OPENER_CAPABILITY);
            capabilities.extend(reference_chat_control_capabilities());
        }
        if catalog_ok {
            capabilities.push(crate::remote::dag_api::DAG_STREAM_CAPABILITY);
        }
        // The forwarded RPC socket needs nothing but the machine Control scope this branch
        // already requires: it is the plainest route in the set, not the heaviest. Only a unix
        // host has a socket to forward to; elsewhere the route only answers a close.
        #[cfg(unix)]
        capabilities.push(crate::remote::cloud_socket::SOCKET_FORWARD_CAPABILITY);
        capabilities.push(crate::remote::exec_api::EXEC_CAPABILITY);
        capabilities.push(crate::remote::exec_api::EXEC_JOBS_CAPABILITY);
        capabilities.push(crate::remote::tcp_forward::TCP_FORWARD_CAPABILITY);
        capabilities.push(crate::remote::ssh_server::SSH_CAPABILITY);
        capabilities.push(crate::agent_control::AGENT_CONTROL_CAPABILITY);
        capabilities.push(crate::agent_control::AGENT_CONTROL_REMOTE_CAPABILITY);
        capabilities.push(crate::agent_control::AGENT_CONTROL_EPOCH_CURSOR_CAPABILITY);
        capabilities.push(crate::agent_control::AGENT_CONTROL_RECEIPTS_CAPABILITY);
        capabilities.push(crate::agent_control::AGENT_CONTROL_ACK_CAPABILITY);
        capabilities.push(crate::agent_control::AGENT_CONTROL_EPISODE_ACK_CAPABILITY);
        capabilities.push(crate::agent_control::AGENT_CONTROL_CONVERSATION_GUARD_CAPABILITY);
        capabilities.push(crate::agent_control::fence::SUPERVISOR_FENCE_CAPABILITY);
        capabilities.push(crate::agent_control::fence::SUPERVISOR_BOTS_CAPABILITY);
        capabilities.push(crate::agent_control::fence::SUPERVISOR_WORK_CORE_CAPABILITY);
        capabilities.push(crate::agent_control::AGENT_CONTROL_SPAWN_CAPABILITY);
        capabilities.push(crate::agent_control::AGENT_CONTROL_WAIT_MULTI_CAPABILITY);
        capabilities.push(crate::agent_control::AGENT_CONTROL_CHILD_RESULT_CAPABILITY);
        capabilities.push(crate::agent_control::AGENT_CONTROL_TURN_RESULT_CAPABILITY);
        capabilities.push(crate::agent_control::AGENT_CONTROL_CLOSE_REQUEST_CAPABILITY);
        // The machine event socket carries a `panel.session` frame for every agent transition.
        capabilities.push(crate::remote::machine_protocol::PANEL_SESSION_EVENTS_CAPABILITY);
        // ... and answers the peer's text heartbeat itself.
        capabilities.push(crate::remote::machine_protocol::MACHINE_EVENTS_HEARTBEAT_CAPABILITY);
        // One browser command per request, on the same backend the remote UI already drives.
        capabilities.push(BROWSER_REMOTE_CAPABILITY);
        // Full ticketed browser-agent WebSocket (`/api/v1/browser/agent`), Machine + Control only.
        capabilities.push(BROWSER_AGENT_CAPABILITY);
        // One-shot sealed/signed single-site login handoff (`/api/v1/browser/login-handoff`), Machine + Control only.
        capabilities.push(BROWSER_LOGIN_HANDOFF_CAPABILITY);
        // Dedicated browser handoff wire routes (`request-help`, `done-handoff`, `handoff-status`).
        capabilities.push(BROWSER_HANDOFF_CAPABILITY);
        if supervisor {
            capabilities.push("worktreeLaneActionsV1");
            capabilities.extend_from_slice(
                crate::supervisor_bridge::supervisor_gateway_bridge().supervisor_capabilities(),
            );
            capabilities.push(
                crate::remote::server::agent_control_service::SUPERVISOR_DECISION_REPLY_CAPABILITY,
            );
        }
    } else if control && terminal_ready {
        capabilities.extend(reference_chat_control_capabilities());
    } else if terminal_ready {
        capabilities.extend(reference_chat_read_capabilities());
    }
    capabilities
}

pub fn reference_chat_read_capabilities() -> [&'static str; 6] {
    [
        reference_types::REFERENCE_HISTORY_DELTA_V1,
        reference_types::REFERENCE_PAYLOAD_V1,
        reference_types::REFERENCE_IMAGE_V1_CAPABILITY,
        reference_types::REFERENCE_WORKSPACE_FILES_V1_CAPABILITY,
        crate::remote::worktree_file_read::WORKTREE_FILE_READ_V2_CAPABILITY,
        crate::remote::worktree_file_stream::WORKTREE_FILE_STREAM_CAPABILITY,
    ]
}

pub fn reference_chat_control_capabilities() -> [&'static str; 8] {
    let [history, payload, image, workspace_files, file_read_v2, file_stream_v1] =
        reference_chat_read_capabilities();
    [
        history,
        payload,
        image,
        workspace_files,
        file_read_v2,
        file_stream_v1,
        reference_control::REFERENCE_COMPOSER_CONTROL_CAPABILITY,
        reference_types::REFERENCE_SEND_QUEUE_V1,
    ]
}

/// [`crate::remote::headless_browser_backend::HEADLESS_BROWSER_CAPABILITY`] for a device that may open
/// headless tabs: a Control device of a gateway that serves them. A phone without it keeps the
/// plain "no browser open" view instead of offering a tab the host cannot open.
pub fn headless_browser_capability(
    serves_headless: bool,
    permission: DevicePermission,
) -> Option<&'static str> {
    (serves_headless && permission == DevicePermission::Control)
        .then_some(crate::remote::headless_browser_backend::HEADLESS_BROWSER_CAPABILITY)
}

pub async fn get_capabilities(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
) -> Result<Response, Refusal> {
    // Authentication precedes even the identity-file lookup. No workspace or
    // session service is probed or advertised until its implementation ships.
    authenticate_machine_request_async(&state, &headers)
        .await
        .map_err(|response| *response)?;
    let identity = load_gateway_identity(Arc::clone(&state)).await?;
    let device = authenticate_machine_request_async(&state, &headers)
        .await
        .map_err(|response| *response)?;
    let browser_caps = state.browser_backend().capabilities().await;
    // The reference-chat host id this host publishes for itself. A mutation target names it;
    // `machineId` is a different value and never stands in for it.
    let reference_host_id = crate::remote::reference_chat::files::reference_host_id();
    let mut capability_names = gateway_capability_names(
        state.machine_services.is_some(),
        device.access_scope == DeviceAccessScope::Machine,
        device.permission == DevicePermission::Control,
        machine_terminal_ready(&state),
        state
            .machine_services
            .as_ref()
            .is_some_and(|services| services.workspaces.catalog().is_ok()),
        crate::supervisor_bridge::supervisor_gateway_bridge().supervisor_available(),
    );
    // A Control device may open headless tabs on a daemon that serves them.
    let headless = state.headless_browser().is_some();
    capability_names.extend(headless_browser_capability(headless, device.permission));
    if device.permission == DevicePermission::Control
        && !capability_names.contains(&BROWSER_HANDOFF_CAPABILITY)
    {
        capability_names.push(BROWSER_HANDOFF_CAPABILITY);
    }
    #[cfg(feature = "remote-desktop")]
    if device.access_scope == DeviceAccessScope::Machine
        && device.permission == DevicePermission::Control
        && state.remote_desktop.is_capable().await
    {
        capability_names.push(crate::daemon::protocol::REMOTE_DESKTOP_CAPABILITY);
        capability_names.push(crate::daemon::protocol::REMOTE_DESKTOP_AGENT_CAPABILITY);
    }
    // The team-machine flags travel to a machine peer that may control this host, the only caller
    // that can reach their operations (inbox, triage, guard rules, history search, landing).
    if device.access_scope == DeviceAccessScope::Machine
        && device.permission == DevicePermission::Control
    {
        capability_names.extend(crate::daemon::protocol::TEAM_MACHINE_CAPABILITIES);
    }
    if crate::mail_service::mail_gateway_service().is_enabled()
        && crate::remote::mail_api::is_mail_owner(&device)
    {
        capability_names.push(crate::mail_service::MAIL_CAPABILITY);
        capability_names.push(crate::mail_service::MAIL_SCHEDULE_HANDOFF_CAPABILITY);
    }
    let mut document = serde_json::json!({
        "apiVersion": crate::remote::api_catalog::GATEWAY_API_VERSION,
        "schemaMajor": crate::remote::machine_protocol::SCHEMA_MAJOR,
        "schemaFingerprint": crate::remote::machine_protocol::schema_fingerprint(),
        "daemonEpoch": state.daemon_epoch.load(std::sync::atomic::Ordering::Acquire).to_string(),
        "platform": std::env::consts::OS,
        "accessScope": device.access_scope,
        "permission": device.permission,
        "capabilities": capability_names,
        "browser": {
            "browserAvailable": browser_caps.browser_available,
            "supportedFormats": browser_caps.supported_formats,
            "supportedCommands": browser_caps.supported_commands,
            "maxEdge": browser_caps.max_edge,
            "maxFps": browser_caps.max_fps,
        },
        "limits": { "directoryEntries": 1000, "terminalSessions": 64 },
        // Whether this host is being kept out of sleep for its remote clients, and why the OS
        // refused when it is not (a headless Linux daemon without Ferryx's polkit rule).
        "awake": state.activity_lease.status(),
    });
    if let Some(fields) = document.as_object_mut() {
        fields.extend(reference_chat_capability_identity(
            &identity.machine_id,
            &reference_host_id,
            &state.reference_owner_id,
        ));
        // Advertise where this host can be reached without the relay. Authenticated callers
        // only: the request was authorized above, so this reaches a paired client and never
        // an anonymous observer. Empty for a loopback-only or stopped gateway.
        let origins = state.published_origins.read().clone();
        if !origins.is_empty() {
            fields.insert(
                "publishedOrigins".into(),
                serde_json::to_value(origins).unwrap_or(serde_json::Value::Null),
            );
        }
        // Direct offer v2 and this host's NAT class (D1.2, D1.14), only to a caller that may
        // send a direct offer.
        if device.access_scope == DeviceAccessScope::Machine
            && device.permission == DevicePermission::Control
        {
            fields.extend(crate::remote::direct_api::direct_capability_fields(
                crate::paired_host::direct_wire::offer_v2_enabled(),
                crate::remote::direct_api::host_nat_class(),
            ));
        }
        // The WebRTC direct carrier (D1.3) serves every paired device, browsers included; the
        // offer route itself still admits only a caller inside an attach session (D1.12).
        fields.extend(crate::remote::webrtc_direct::webrtc_capability_fields(
            crate::remote::webrtc_direct::webrtc_direct_enabled(),
            &state.webrtc_direct.config().stun_servers,
        ));
    }
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(document)).into_response())
}

pub fn gateway_identity_dir(state: &RemoteGatewayState) -> Result<std::path::PathBuf, String> {
    match &state.identity_dir {
        Some(dir) => Ok(dir.clone()),
        None => crate::remote::auth::canonical_identity_dir(),
    }
}

pub async fn load_gateway_identity(
    state: Arc<RemoteGatewayState>,
) -> Result<crate::remote::auth::MachineIdentity, Refusal> {
    let bypass_cache = {
        #[cfg(any(test, feature = "test-support"))]
        {
            state.identity_probe.read().is_some()
        }
        #[cfg(not(any(test, feature = "test-support")))]
        {
            false
        }
    };
    if !bypass_cache {
        if let Ok(dir) = gateway_identity_dir(&state) {
            if let Some(cached) = state
                .identity_cache
                .lock()
                .as_ref()
                .filter(|(cached_dir, _)| cached_dir == &dir)
                .map(|(_, identity)| identity.clone())
            {
                return Ok(cached);
            }
        }
    }
    let cache_state = Arc::clone(&state);
    ferryx_foundation::blocking::run_blocking(move || {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(probe) = state.identity_probe.read().clone() {
            probe();
        }
        let dir = gateway_identity_dir(&state)
            .map_err(ferryx_foundation::ipc_error::IpcError::internal)?;
        let identity = crate::remote::auth::load_or_generate_machine_identity(&dir)
            .map_err(ferryx_foundation::ipc_error::IpcError::internal)?;
        *cache_state.identity_cache.lock() = Some((dir, identity.clone()));
        Ok(identity)
    })
    .await
    .map_err(|_| {
        machine_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "MACHINE_SERVICE_UNAVAILABLE",
        )
        .into()
    })
}

pub async fn list_sessions(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    uri: axum::http::Uri,
) -> Result<Response, Refusal> {
    let auth_state = state.clone();
    let token = extract_token(&headers);
    // This is an existing legacy route: until a grant selects the machine
    // projection, retain its original missing/invalid-credential response.
    let device = ferryx_foundation::blocking::run_blocking(move || {
        Ok((|| -> Result<DeviceInfo, Refusal> {
            let token = token
                .ok_or_else(|| (StatusCode::UNAUTHORIZED, "Missing auth token").into_response())?;
            auth_state.auth_manager.validate_token(&token).map_err(|_| {
                (StatusCode::UNAUTHORIZED, "Invalid or revoked token")
                    .into_response()
                    .into()
            })
        })())
    })
    .await
    .map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Session authorization unavailable",
        )
            .into_response()
    })??;
    if device.access_scope == DeviceAccessScope::Machine {
        crate::remote::session_api::list(State(state), headers, uri).await
    } else {
        list_legacy_sessions(State(state), headers)
            .await
            .map(IntoResponse::into_response)
            .map_err(|error| error.into_response().into())
    }
}
