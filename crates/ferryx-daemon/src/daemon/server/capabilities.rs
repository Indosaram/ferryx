//! Capability advertisement and session identity answers.

use super::*;

/// Target-built tunnel support keeps the Windows oracle executable on Unix too.
#[derive(Clone, Copy)]
pub enum Target {
    Unix,
    /// Named only by the capability-vector call sites and their tests: non-unix builds reach
    /// it through `current()`, and unix builds reach it only from tests that pin Windows'
    /// answer (the oracle). It stays outside `cfg(test)` so those tests exercise the same
    /// type the Windows build compiles, not a test-only copy of it.
    #[cfg(any(not(unix), feature = "test-support"))]
    Windows,
}

impl Target {
    pub fn current() -> Self {
        #[cfg(unix)]
        {
            Self::Unix
        }
        #[cfg(not(unix))]
        {
            Self::Windows
        }
    }
}

/// These base capabilities are shared by the handshake and capability query.
/// Other capabilities retain their existing feature/target gates at their sites.
pub fn capability_vector(is_local_transport: bool, target: Target) -> Vec<&'static str> {
    let mut capabilities = vec![
        "sshPasswordV1",
        "dagStreamingV1",
        crate::daemon::protocol::BINARY_STREAM_CAPABILITY,
    ];
    if is_local_transport && matches!(target, Target::Unix) {
        capabilities.push(crate::daemon::protocol::SSH_TUNNEL_CAPABILITY);
    }
    capabilities
}

#[derive(Clone, Copy)]
// `pub` so the refusal pin in `ssh::tunnel::refusals` can pass a real peer
// into the daemon's own local-transport predicate instead of copying its rule.
pub enum ConnectionTransport {
    Local,
    Paired,
}

pub fn is_local_transport(transport: ConnectionTransport) -> bool {
    matches!(transport, ConnectionTransport::Local)
}

impl DaemonServer {
    pub async fn capabilities(&self, is_local: bool) -> Vec<String> {
        let mut capabilities: Vec<String> = capability_vector(is_local, Target::current())
            .into_iter()
            .map(str::to_owned)
            .collect();
        if self.paired_hosts.available().await {
            capabilities.push("pairedHostInventoryV1".into());
            capabilities
                .push(crate::paired_host::reachability::PAIRED_HOST_REACHABILITY_CAPABILITY.into());
            capabilities
                .push(crate::paired_host::platform_view::PAIRED_HOST_PLATFORM_CAPABILITY.into());
            capabilities.push(crate::paired_host::route_view::PAIRED_HOST_ROUTE_CAPABILITY.into());
            capabilities.push(crate::daemon::protocol::PAIRED_BROWSER_CAPABILITY.into());
            capabilities.push("pairedHostE2EV1".into());
        }
        capabilities.push(crate::paired_host::file_read::PAIRED_FILE_READ_PROXY_CAPABILITY.into());
        capabilities
            .push(crate::paired_host::file_write::PAIRED_FILE_WRITE_PROXY_CAPABILITY.into());
        capabilities.push(crate::paired_host::file_tree::PAIRED_FILE_LIST_PROXY_CAPABILITY.into());
        capabilities.push(crate::paired_host::file_tree::PAIRED_FILE_MKDIR_PROXY_CAPABILITY.into());
        capabilities.push(crate::daemon::protocol::WORKSPACE_VIEW_CAPABILITY.into());
        #[cfg(unix)]
        capabilities.push("sessionOwnershipTransferV1".into());
        capabilities.push(crate::agent_control::AGENT_CONTROL_CAPABILITY.into());
        capabilities.push(crate::agent_control::AGENT_CONTROL_REMOTE_CAPABILITY.into());
        capabilities.push(crate::agent_control::AGENT_CONTROL_EPOCH_CURSOR_CAPABILITY.into());
        capabilities.push(crate::agent_control::AGENT_CONTROL_RECEIPTS_CAPABILITY.into());
        capabilities.push(crate::agent_control::AGENT_CONTROL_ACK_CAPABILITY.into());
        capabilities.push(crate::agent_control::AGENT_CONTROL_EPISODE_ACK_CAPABILITY.into());
        capabilities.push(crate::agent_control::AGENT_CONTROL_CONVERSATION_GUARD_CAPABILITY.into());
        capabilities.push(crate::agent_control::AGENT_CONTROL_SPAWN_CAPABILITY.into());
        capabilities.push(crate::agent_control::AGENT_CONTROL_WAIT_MULTI_CAPABILITY.into());
        capabilities.push(crate::agent_control::AGENT_CONTROL_CHILD_RESULT_CAPABILITY.into());
        capabilities.push(crate::agent_control::AGENT_CONTROL_TURN_RESULT_CAPABILITY.into());
        #[cfg(feature = "hub")]
        {
            capabilities.push(crate::hub_runtime::SUPERVISOR_DISPATCH_CAPABILITY.into());
            capabilities.push(crate::hub_runtime::SUPERVISOR_GOAL_CAPABILITY.into());
            capabilities.push(crate::hub_runtime::SUPERVISOR_REQUEST_CAPABILITY.into());
            capabilities.push(crate::hub_runtime::SUPERVISOR_READ_CAPABILITY.into());
        }
        if is_local {
            #[cfg(feature = "mail")]
            capabilities.push(crate::daemon::mail_service::MAIL_CAPABILITY.into());
            capabilities.push(crate::daemon::protocol::GRID_FRAMES_CAPABILITY.into());
        }
        #[cfg(feature = "hub")]
        {
            capabilities.push(crate::daemon::protocol::LANE_LIFECYCLE_CAPABILITY.into());
            capabilities.push(crate::hub_runtime::SUPERVISOR_CONVERSE_CAPABILITY.into());
            capabilities.push(crate::daemon::protocol::SUPERVISOR_CHAT_CAPABILITY.into());
            capabilities.push(crate::hub_runtime::SUPERVISOR_SETUP_CAPABILITY.into());
        }
        capabilities.push(crate::agent_control::fence::SUPERVISOR_BOTS_CAPABILITY.into());
        capabilities.push(crate::daemon::protocol::PASTE_CANCEL_CAPABILITY.into());
        #[cfg(feature = "hub")]
        {
            capabilities.push(crate::hub_runtime::SUPERVISOR_ENGINE_CAPABILITY.into());
            capabilities.push(crate::hub_runtime::SUPERVISOR_CONTROL_CAPABILITY.into());
        }
        capabilities.push(crate::daemon::protocol::AGENT_PROMPT_CAPABILITY.into());
        capabilities
            .push(crate::daemon::protocol::AGENT_PROMPT_RESOLVE_AMBIGUOUS_CAPABILITY.into());
        capabilities.push(crate::daemon::protocol::AGENT_LAUNCH_CAPABILITY.into());
        capabilities.push(crate::daemon::protocol::AGENT_LAUNCH_PROFILE_CAPABILITY.into());
        capabilities.push(crate::daemon::protocol::SETUP_COMMAND_CAPABILITY.into());
        #[cfg(feature = "hub")]
        capabilities.push(crate::daemon::protocol::AGENT_MEMORY_BLOCK_CAPABILITY.into());
        capabilities.push(crate::daemon::protocol::TERMINAL_CONTINUE_CAPABILITY.into());
        capabilities.push(crate::daemon::protocol::CONTROL_STREAM_CAPABILITY.into());
        capabilities.push(crate::remote::reference_chat::REFERENCE_HISTORY_DELTA_V1.into());
        capabilities.push(crate::remote::reference_chat::REFERENCE_PAYLOAD_V1.into());
        capabilities.push(crate::remote::reference_chat::REFERENCE_SEND_QUEUE_V1.into());
        capabilities.push(crate::remote::reference_chat::REFERENCE_IMAGE_V1_CAPABILITY.into());
        capabilities
            .push(crate::remote::reference_chat::REFERENCE_WORKSPACE_FILES_V1_CAPABILITY.into());
        capabilities.push(crate::daemon::protocol::PANE_CHAT_FORWARD_CAPABILITY.into());
        capabilities.push(crate::daemon::protocol::DESKTOP_REFERENCE_CHAT_V2_CAPABILITY.into());
        // Team-machine requests this daemon serves (the arms in `team_machine`, and the
        // inbox/triage/scheduled-send/host-resources agent-control ops).
        for capability in [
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
        ] {
            capabilities.push(capability.into());
        }
        #[cfg(feature = "remote-desktop")]
        capabilities.push(crate::daemon::protocol::REMOTE_DESKTOP_CAPABILITY.into());
        #[cfg(feature = "remote-desktop")]
        capabilities.push(crate::daemon::protocol::REMOTE_DESKTOP_MIC_CAPABILITY.into());
        #[cfg(feature = "remote-desktop")]
        capabilities.push(crate::daemon::protocol::REMOTE_DESKTOP_AGENT_CAPABILITY.into());
        capabilities.push(crate::daemon::protocol::REMOTE_DESKTOP_SHARE_CAPABILITY.into());
        // Advertised only while this generation holds the broker's writer lock, so a
        // client that sees it can act on the vault instead of retrying.
        if self.vault.is_ready() {
            capabilities.push(crate::daemon::protocol::VAULT_BROKER_CAPABILITY.into());
        }
        if self.browser_registry.is_available() {
            capabilities.push(crate::daemon::protocol::BROWSER_REGISTRY_CAPABILITY.into());
        }
        if is_local {
            capabilities.push(crate::daemon::protocol::BROWSER_PROFILE_HANDOVER_CAPABILITY.into());
        }
        if is_local && self.browser_sync.is_available() {
            capabilities.push(crate::daemon::protocol::BROWSER_SYNC_CAPABILITY.into());
        }
        capabilities.push(crate::daemon::protocol::LIST_SESSION_SUMMARIES_CAPABILITY.into());
        capabilities.push(crate::daemon::protocol::RESOURCE_PROCESSES_CAPABILITY.into());
        capabilities.push(crate::daemon::protocol::DAEMON_PERMISSIONS_CAPABILITY.into());
        capabilities.push(crate::daemon::protocol::HANDSHAKE_FULL_CAPABILITIES_V1.into());
        capabilities.push(crate::daemon::protocol::LOCAL_SPLIT_LIFECYCLE_CAPABILITY.into());
        capabilities.push(crate::daemon::protocol::CLOSE_WORKSPACE_SESSIONS_CAPABILITY.into());
        capabilities.push(crate::daemon::control::CONTROL_CAPABILITY.into());
        capabilities.push(crate::daemon::protocol::PANE_CONTINUITY_CAPABILITY.into());
        capabilities.push(crate::daemon::protocol::PAIRED_CLOSE_INTENT_CAPABILITY.into());
        capabilities.push(crate::daemon::protocol::LAYOUT_CURRENT_READ_CAPABILITY.into());
        capabilities
    }

    pub async fn describe_session_identity(&self, session_id: &str) -> DaemonResponse {
        if self.session_router.is_local_session(session_id) {
            match self.handle_describe_session(session_id) {
                DaemonResponse::DescribeSessionOk { mut session, .. } => {
                    let pid = self
                        .terminal_service
                        .get_session(session_id)
                        .and_then(|s| s.pid());
                    let osc_cwd = self
                        .terminal_service
                        .output_hub()
                        .session_pwd(session_id)
                        .map(|path| path.to_string_lossy().into_owned());
                    #[cfg(windows)]
                    let resolved = if osc_cwd.is_some() {
                        osc_cwd
                    } else if let Some(pid) = pid {
                        ferryx_foundation::blocking::run_blocking::<Option<PathBuf>, _>(move || {
                            Ok(ferryx_foundation::util::process_cwd(pid))
                        })
                        .await
                        .ok()
                        .flatten()
                        .map(|path| path.to_string_lossy().into_owned())
                    } else {
                        None
                    };
                    #[cfg(not(windows))]
                    let resolved = if let Some(pid) = pid {
                        ferryx_foundation::blocking::run_blocking::<Option<PathBuf>, _>(move || {
                            Ok(ferryx_foundation::util::process_cwd(pid))
                        })
                        .await
                        .ok()
                        .flatten()
                        .map(|path| path.to_string_lossy().into_owned())
                        .or(osc_cwd)
                    } else {
                        osc_cwd
                    };
                    session.cwd = resolved;
                    if let Some(ref mut auth) = session.recovery_authority {
                        auth.daemon_epoch = Some(self.epoch.to_string());
                    }
                    session.stream_attachments = Some(self.stream_attachments.counts(session_id));
                    DaemonResponse::DescribeSessionOk {
                        session,
                        daemon_epoch: Some(self.epoch.to_string()),
                    }
                }
                other => other,
            }
        } else if let Some(peer) = self.session_router.find_legacy_peer_for_session(session_id) {
            match peer.describe_session_identity(session_id).await {
                Ok((session, daemon_epoch)) => DaemonResponse::DescribeSessionOk {
                    session,
                    daemon_epoch,
                },
                Err(message) => DaemonResponse::Error {
                    message,
                    code: Some("SESSION_NOT_FOUND".to_string()),
                    details: Some(serde_json::json!({
                        "source": "daemon_describe",
                        "kind": "owner_unavailable",
                        "sessionId": session_id,
                        "recoveryOutcome": "retryable",
                        "reason": "legacy_peer_unreachable",
                    })),
                },
            }
        } else if let Some(response) = self
            .session_service
            .describe_processless(session_id, self.epoch)
        {
            response
        } else {
            let missing = DaemonResponse::Error {
                message: format!("Session '{session_id}' not found"),
                code: Some("SESSION_NOT_FOUND".to_string()),
                details: Some(serde_json::json!({
                    "source": "daemon_describe",
                    "kind": "session_not_found",
                    "sessionId": session_id,
                    "recoveryOutcome": "retryable",
                    "reason": "scoped_missing",
                })),
            };
            self.session_service.name_replacement(missing, session_id)
        }
    }
}
