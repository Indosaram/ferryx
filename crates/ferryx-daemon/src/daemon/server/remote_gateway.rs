//! Lifecycle of the in-process remote gateway and remote desktop requests.

use super::*;

/// Whether another listener holds the loopback gateway `port`, decided by a probe bind so the
/// gateway's bind error text is never parsed.
pub(super) async fn gateway_port_held(port: u16) -> bool {
    port != 0
        && matches!(
            tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).await,
            Err(error) if error.kind() == std::io::ErrorKind::AddrInUse
        )
}

/// The port the gateway binds: the QA override when [`qa_gateway_port`] grants one, else
/// [`REMOTE_GATEWAY_PORT`].
pub fn effective_gateway_port() -> Result<u16, String> {
    Ok(qa_gateway_port(
        std::env::var(crate::host_boot::QA_RUN_ID_ENV)
            .ok()
            .as_deref(),
        std::env::var(QA_GATEWAY_PORT_ENV).ok().as_deref(),
    )?
    .unwrap_or(REMOTE_GATEWAY_PORT))
}

pub fn qa_gateway_port(run_id: Option<&str>, value: Option<&str>) -> Result<Option<u16>, String> {
    if !cfg!(feature = "local-split-qa") || !matches!(run_id, Some(id) if !id.trim().is_empty()) {
        return Ok(None);
    }
    let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    match value.parse::<u16>() {
        Ok(port) if port >= 1024 => Ok(Some(port)),
        _ => Err(format!(
            "{QA_GATEWAY_PORT_ENV}={value} is not a port in 1024..=65535"
        )),
    }
}

/// Blocking half of `RemoteIssueSshGrant`: the identity the SSH client will pin in its Noise IK
/// handshake, and the capability that admits the client's key. The key is validated before the
/// grant is written.
pub(super) fn mint_ssh_login_grant(
    auth_manager: &crate::remote::auth::AuthManager,
    remote_dir: Result<PathBuf, String>,
    attach_public_key: &str,
    gateway_port: u16,
) -> Result<crate::remote::auth::SshLoginGrant, (&'static str, String)> {
    let remote_dir = remote_dir.map_err(|error| ("IDENTITY_UNAVAILABLE", error))?;
    let machine_id = crate::remote::auth::load_or_generate_machine_identity(&remote_dir)
        .map(|identity| identity.machine_id)
        .map_err(|_| {
            (
                "IDENTITY_UNAVAILABLE",
                "machine identity unavailable".to_string(),
            )
        })?;
    let attach = crate::remote::attach_identity::load_or_generate_attach_identity(&remote_dir)
        .map_err(|error| ("ATTACH_IDENTITY_UNAVAILABLE", error))?;
    let pairing_token = auth_manager
        .issue_ssh_login_grant(attach_public_key)
        .map_err(|error| ("INVALID_ATTACH_KEY", error.to_string()))?;
    Ok(crate::remote::auth::SshLoginGrant {
        pairing_token,
        machine_id,
        machine_attach_public_key: attach.public_key,
        enrollment_epoch: crate::account::enroll_client::load_enrollment_record()
            .map(|record| record.enrollment_epoch)
            .unwrap_or_default(),
        gateway_port,
    })
}

/// Publish the saved paired hosts' origins to the gateway's CORS allowlist. A failed read
/// leaves the previous list in place.
pub(super) async fn refresh_cors_saved_host_origins(
    paired_hosts: crate::paired_host::service::PairedHostService,
    remote_state: Arc<RemoteGatewayState>,
) {
    if let Ok(hosts) = paired_hosts.list().await {
        *remote_state.cors_saved_host_origins.write() =
            hosts.into_iter().map(|host| host.relay_origin).collect();
    }
}

/// Names a paired host's share refusal. The client keeps a host's code and never its text.
fn paired_share_refusal(error: &ferryx_paired_host_runtime::client::ClientError) -> (&str, String) {
    if error.ambiguous || error.code == "OPERATION_OUTCOME_UNKNOWN" {
        return (
            "OPERATION_OUTCOME_UNKNOWN",
            "the host may or may not have run this; check `rd share list` on it before trying again"
                .into(),
        );
    }
    match error.code.as_str() {
        // The routes never answer 404 themselves: a host without them does.
        "NOT_FOUND" => (
            "RD_UNSUPPORTED",
            "the paired host has no remote desktop shares; update Ferryx on that machine".into(),
        ),
        "RD_SHARE_REFUSED" => (
            "RD_SHARE_REFUSED",
            "the ticket is wrong, already used or expired, or its share has ended".into(),
        ),
        "RD_SHARE_LIMIT" => (
            "RD_SHARE_LIMIT",
            "that machine already has the most shares it can hold; revoke one first".into(),
        ),
        "RD_SHARE_RELAY_REQUIRED" => (
            "RD_SHARE_RELAY_REQUIRED",
            "a remote desktop share works only through the relay".into(),
        ),
        code => (
            code,
            format!("paired host remote desktop share request failed ({code})"),
        ),
    }
}

impl DaemonServer {
    /// Serves `RemoteDesktopHost{Get,Set,MicRefresh,Respond}`. The host may block (disk, capture probe,
    /// thread join), so every call runs on a blocking worker.
    #[cfg(feature = "remote-desktop")]
    pub(super) async fn handle_remote_desktop(&self, request: DaemonRequest) -> DaemonResponse {
        let host = Arc::clone(&self.remote_state.remote_desktop);
        if let DaemonRequest::RemoteDesktopLocalPair { device_name } = request {
            let outcome =
                ferryx_foundation::task::spawn_blocking(move || host.pair_local(&device_name))
                    .await;
            return match outcome {
                Ok(Ok((grant, tcp_port, udp_port))) => DaemonResponse::RemoteDesktopLocalPairOk {
                    pairing_id: grant.pairing_id,
                    key_b64: grant.key_b64,
                    host_name: grant.host_name,
                    tcp_port,
                    udp_port,
                },
                Ok(Err(error)) => DaemonResponse::Error {
                    message: error.message,
                    code: Some(error.code.into()),
                    details: None,
                },
                Err(error) => DaemonResponse::Error {
                    message: format!("Remote desktop local pairing failed: {error}"),
                    code: Some("INTERNAL_ERROR".into()),
                    details: None,
                },
            };
        }
        let outcome = ferryx_foundation::task::spawn_blocking(move || match request {
            DaemonRequest::RemoteDesktopHostSet {
                enabled,
                allow_input,
                allow_clipboard,
                allow_microphone,
                allow_agent_control,
            } => host.set_with_agent(
                enabled,
                allow_input,
                allow_clipboard,
                allow_microphone,
                allow_agent_control,
            ),
            DaemonRequest::RemoteDesktopHostRespond {
                request_id,
                approve,
            } => host.respond(&request_id, approve),
            DaemonRequest::RemoteDesktopHostKickAgent => Ok(host.kick_agent()),
            DaemonRequest::RemoteDesktopHostResolveHandoff {
                request_id,
                outcome,
            } => host
                .resolve_handoff(request_id.as_deref(), outcome.as_deref(), "desktop-owner")
                .map(|(_, state)| state),
            _ => Ok(host.state()),
        })
        .await;
        match outcome {
            Ok(Ok(state)) => DaemonResponse::RemoteDesktopHostState { state },
            Ok(Err(error)) => DaemonResponse::Error {
                message: error.message,
                code: Some(error.code.into()),
                details: None,
            },
            Err(error) => DaemonResponse::Error {
                message: format!("Remote desktop task failed: {error}"),
                code: Some("INTERNAL_ERROR".into()),
                details: None,
            },
        }
    }

    /// A daemon built without the feature answers with a typed refusal, never a malformed reply.
    #[cfg(not(feature = "remote-desktop"))]
    pub(super) async fn handle_remote_desktop(&self, _request: DaemonRequest) -> DaemonResponse {
        DaemonResponse::Error {
            message: "This Ferryx build does not include remote desktop".into(),
            code: Some("RD_UNSUPPORTED".into()),
            details: None,
        }
    }

    /// Serves `DaemonRequest::RemoteDesktopAgent` either locally (`host: None`) or forwarded to a
    /// paired host (`host: Some`) over `POST /api/v1/remote-desktop/agent` (`remoteDesktopAgentV1`).
    /// Works on headless/thin daemon builds when targeting a paired host even without the local
    /// `remote-desktop` feature.
    pub(super) async fn handle_remote_desktop_agent(
        &self,
        host: Option<String>,
        controller_id: String,
        controller_label: String,
        op: crate::daemon::protocol::RdAgentOp,
    ) -> DaemonResponse {
        if let Some(host_ref) = host {
            let target = match self.remote_desktop_target(&host_ref).await {
                Ok(target) => target,
                Err(refusal) => return *refusal,
            };
            let source_machine_id =
                crate::remote::server::load_gateway_identity(Arc::clone(&self.remote_state))
                    .await
                    .ok()
                    .map(|id| id.machine_id);
            let mutating = op.is_mutating();
            let payload = serde_json::json!({
                "controllerId": controller_id,
                "controllerLabel": controller_label,
                "sourceMachineId": source_machine_id,
                "op": op,
            });
            let body = match serde_json::to_vec(&payload) {
                Ok(body) => body,
                Err(error) => {
                    return DaemonResponse::Error {
                        code: Some("INTERNAL_ERROR".into()),
                        message: format!("failed to serialize RD agent request: {error}"),
                        details: None,
                    };
                }
            };
            let client = ferryx_paired_host_runtime::client::MachineClient::new();
            match client
                .remote_desktop_agent(
                    &self.paired_hosts,
                    target.host_id,
                    target.generation,
                    body,
                    mutating,
                )
                .await
            {
                Ok(bytes) => match serde_json::from_slice::<serde_json::Value>(&bytes) {
                    Ok(value) => DaemonResponse::RemoteDesktopAgentOk { value },
                    Err(error) => DaemonResponse::Error {
                        code: Some("INTERNAL_ERROR".into()),
                        message: format!("invalid JSON reply from target RD agent: {error}"),
                        details: None,
                    },
                },
                Err(error) => {
                    let (code, message) = if error.ambiguous
                        || error.code == "OPERATION_OUTCOME_UNKNOWN"
                    {
                        (
                            "OPERATION_OUTCOME_UNKNOWN".to_owned(),
                            "Remote desktop command outcome is unknown after transport interruption; take a fresh screenshot before deciding whether to retry".to_owned(),
                        )
                    } else if let Some(machine) = error.machine_error.as_ref() {
                        (machine.code.clone(), machine.message.clone())
                    } else if error.code == "PAIRED_HOST_CAPABILITY_UNAVAILABLE" {
                        (
                            "RD_UNSUPPORTED".to_owned(),
                            "Target paired host does not advertise remoteDesktopAgentV1; update Ferryx on that machine".to_owned(),
                        )
                    } else {
                        (
                            error.code.clone(),
                            format!("paired host remote desktop request failed ({})", error.code),
                        )
                    };
                    DaemonResponse::Error {
                        code: Some(code),
                        message,
                        details: error
                            .machine_error
                            .as_ref()
                            .filter(|m| !m.details.is_empty())
                            .map(|m| serde_json::Value::Object(m.details.clone())),
                    }
                }
            }
        } else {
            #[cfg(feature = "remote-desktop")]
            {
                let host = Arc::clone(&self.remote_state.remote_desktop);
                let caller = ferryx_remote_rd_gateway::agent::RdAgentCaller {
                    controller_id,
                    controller_label,
                    source_machine_id: None,
                };
                match host.execute_agent_op(caller, op).await {
                    Ok(value) => DaemonResponse::RemoteDesktopAgentOk { value },
                    Err(error) => DaemonResponse::Error {
                        code: Some(error.code.into()),
                        message: error.message,
                        details: error.details.map(serde_json::Value::Object),
                    },
                }
            }
            #[cfg(not(feature = "remote-desktop"))]
            {
                let _ = (controller_id, controller_label, op);
                DaemonResponse::Error {
                    code: Some("RD_UNSUPPORTED".into()),
                    message: "This Ferryx daemon was built without remote desktop support; pass `<host> rd ...` to target a paired desktop host".into(),
                    details: None,
                }
            }
        }
    }

    /// The paired host a remote desktop request names.
    async fn remote_desktop_target(
        &self,
        host_ref: &str,
    ) -> Result<ferryx_paired_host_runtime::inventory::HostView, Box<DaemonResponse>> {
        let known = self.paired_hosts.list().await.map_err(|error| {
            Box::new(DaemonResponse::Error {
                code: Some("INVENTORY_INCOMPLETE".into()),
                message: format!(
                    "the paired-host inventory could not be read: {} ({})",
                    error.code, error.message
                ),
                details: None,
            })
        })?;
        ferryx_paired_host_runtime::host_ref::resolve_host(&known, host_ref).map_err(|miss| {
            let details = miss.details();
            Box::new(DaemonResponse::Error {
                code: Some(miss.code.into()),
                message: miss.message,
                details,
            })
        })
    }

    /// Serves `DaemonRequest::RemoteDesktopShare` on this desktop (`host: None`) or on a paired
    /// host. Both take the wire bodies of the gateway's share routes.
    pub(super) async fn handle_remote_desktop_share(
        &self,
        host: Option<String>,
        op: crate::daemon::protocol::RdShareOp,
    ) -> DaemonResponse {
        use ferryx_paired_host_runtime::rd_share;
        let refuse = |code: &str, message: String| DaemonResponse::Error {
            code: Some(code.into()),
            message,
            details: None,
        };
        let body = match rd_share::encode(&op) {
            Ok(body) => body,
            Err(error) => return refuse("INVALID_REQUEST", error.to_string()),
        };
        let answer = if let Some(host_ref) = host {
            let target = match self.remote_desktop_target(&host_ref).await {
                Ok(target) => target,
                Err(refusal) => return *refusal,
            };
            let answer = ferryx_paired_host_runtime::client::MachineClient::new()
                .remote_desktop_share(
                    &self.paired_hosts,
                    target.host_id,
                    target.generation,
                    &op,
                    body,
                )
                .await;
            match answer {
                Ok(answer) => answer,
                Err(error) => {
                    let (code, message) = paired_share_refusal(&error);
                    return refuse(code, message);
                }
            }
        } else {
            match self.local_share_request(rd_share::action(&op), &body) {
                Ok(answer) => answer,
                Err((code, message)) => return refuse(code, message),
            }
        };
        match rd_share::decode(&op, &answer) {
            Ok(value) => DaemonResponse::RemoteDesktopShareOk { value },
            Err(error) => refuse(
                "INTERNAL_ERROR",
                format!("invalid remote desktop share answer: {error}"),
            ),
        }
    }

    #[cfg(feature = "remote-desktop")]
    fn local_share_request(
        &self,
        action: &str,
        body: &[u8],
    ) -> Result<Vec<u8>, (&'static str, String)> {
        ferryx_remote_rd_gateway::owner_share_request(
            &self.remote_state.remote_desktop,
            action,
            body,
        )
        .map_err(|error| (error.code, error.message))
    }

    #[cfg(not(feature = "remote-desktop"))]
    fn local_share_request(
        &self,
        _action: &str,
        _body: &[u8],
    ) -> Result<Vec<u8>, (&'static str, String)> {
        Err((
            "RD_UNSUPPORTED",
            "This Ferryx daemon was built without remote desktop support; pass `<host> rd share ...` to target a paired desktop host".into(),
        ))
    }

    pub(super) fn sync_remote_output_demand(&self, session_id: &str) {
        let active_selection = self
            .remote_state
            .active_selection
            .read()
            .as_ref()
            .and_then(|sel| sel.session_id.clone());
        let demand = if self
            .stream_attachments
            .has_active_viewer(session_id, active_selection.as_deref())
        {
            crate::terminal::remote::OutputDemand::Active
        } else {
            crate::terminal::remote::OutputDemand::Background
        };
        self.terminal_service
            .remote()
            .set_output_demand(session_id, demand);
    }

    pub async fn handle_remote_configure(&self, config: RemoteGatewayConfig) -> Result<(), String> {
        self.configure_gateway_on_port(config, effective_gateway_port()?)
            .await
    }

    pub(super) async fn configure_gateway_on_port(
        &self,
        mut config: RemoteGatewayConfig,
        port: u16,
    ) -> Result<(), String> {
        config.port = port;
        refresh_cors_saved_host_origins(self.paired_hosts.clone(), Arc::clone(&self.remote_state))
            .await;
        self.configure_gateway(config).await
    }

    /// Starts the persisted gateway on `port` unless it is off or already running. `Some`
    /// carries the error when another listener holds the port, the one failure a later attempt
    /// can outlive: a handover predecessor releases the port at commit, but one slow to exit
    /// can still hold it when this daemon boots. Any other failure is logged and final.
    ///
    /// With the saved mode `Off`, a live device an SSH login grant created (see
    /// [`Self::issue_ssh_login_grant`]) restores the loopback-only listener instead, so its
    /// SSH-linked panes reattach after a restart or handover without a new grant. Nothing is
    /// persisted.
    ///
    /// The check and the start run under `remote_configure_lock` with the saved mode read inside
    /// it, so a configure (e.g. `Off`) racing a boot retry is never followed by a stale start.
    pub async fn restore_remote_gateway_once(&self, port: u16) -> Option<String> {
        let configure = self.remote_configure_lock.lock().await;
        let mut config = self.remote_state.config.read().clone();
        if self.remote_server_handle.lock().is_some() {
            return None;
        }
        let error = if config.mode == RemoteNetworkMode::Off {
            if !self
                .remote_state
                .auth_manager
                .holds_live_ssh_login_grant_device()
            {
                return None;
            }
            self.ensure_grant_gateway_locked(port).await.err()?.1
        } else {
            config.port = port;
            refresh_cors_saved_host_origins(
                self.paired_hosts.clone(),
                Arc::clone(&self.remote_state),
            )
            .await;
            // Not a configure: the saved mode is started as it is, so nothing is saved, and a
            // data directory that cannot be written never costs this host its gateway.
            let saved = self.remote_state.config.read().clone();
            let error = self.start_gateway(config).await.err()?;
            *self.remote_state.config.write() = saved;
            error
        };
        drop(configure);
        if gateway_port_held(port).await {
            return Some(error);
        }
        tracing::warn!("Failed to restore daemon remote gateway listener: {error}");
        None
    }

    /// Retries [`Self::restore_remote_gateway_once`] while the port stays held, for this
    /// daemon's lifetime: the holder can be a stray child that never exits, and a restore that
    /// gives up leaves the relay client and the supervisor lease down for good. The wait starts
    /// at `first_delay` and backs off to [`gateway_restore::MAX_DELAY`]. It stops once the
    /// gateway runs (including when the user configured it meanwhile), when the mode was turned
    /// off, or once this daemon committed a handover, so it never takes the port back from its
    /// successor.
    ///
    /// [`gateway_restore::MAX_DELAY`]: crate::daemon::gateway_restore::MAX_DELAY
    pub async fn retry_remote_gateway_restore(
        self: Arc<Self>,
        port: u16,
        mut error: String,
        first_delay: Duration,
    ) {
        let handed_over = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let committed = Arc::clone(&handed_over);
        self.handover_manager.on_commit(move || {
            committed.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        let mut backoff = crate::daemon::gateway_restore::RestoreBackoff::new(first_delay);
        loop {
            let (delay, log) = backoff.on_failure(&error, std::time::Instant::now());
            if log {
                tracing::warn!(
                    failures = backoff.failures(),
                    retry_in_ms = delay.as_millis() as u64,
                    "Remote gateway port is still held; retrying the restore: {error}"
                );
            }
            tokio::time::sleep(delay).await;
            if handed_over.load(std::sync::atomic::Ordering::SeqCst) {
                tracing::info!("Handover committed: the gateway restore stops retrying");
                return;
            }
            match self.restore_remote_gateway_once(port).await {
                Some(next) => error = next,
                None => {
                    if self.remote_server_handle.lock().is_some() {
                        tracing::info!("Restored the daemon remote gateway listener once its port was released");
                    }
                    return;
                }
            }
        }
    }

    /// `RemoteIssueSshGrant` on the owner socket. The caller reaches the gateway through an SSH
    /// forward to its loopback port. While remote access is `Off` and nothing is listening, the
    /// gateway's loopback listener (127.0.0.1 only, the listener every mode binds) is started for
    /// the grant; the saved mode stays `Off`, so it is not restarted with the next daemon, and a
    /// later `configure_gateway` replaces or stops it. A LocalNetwork, Tailscale or Relay
    /// gateway that is down is refused with `REMOTE_GATEWAY_OFF` rather than restarted here.
    pub(super) async fn issue_ssh_login_grant(&self, attach_public_key: String) -> DaemonResponse {
        match effective_gateway_port() {
            Ok(port) => self.issue_ssh_login_grant_on(attach_public_key, port).await,
            Err(message) => DaemonResponse::Error {
                message,
                code: Some("SSH_GRANT_FAILED".into()),
                details: None,
            },
        }
    }

    /// [`Self::issue_ssh_login_grant`] with the port an `Off` gateway's loopback listener binds.
    pub(super) async fn issue_ssh_login_grant_on(
        &self,
        attach_public_key: String,
        loopback_port: u16,
    ) -> DaemonResponse {
        let gateway_port = match self.ensure_grant_gateway(loopback_port).await {
            Ok(port) => port,
            Err((code, message)) => {
                return DaemonResponse::Error {
                    message,
                    code: Some(code.into()),
                    details: None,
                }
            }
        };
        let auth_manager = Arc::clone(&self.remote_state.auth_manager);
        let issued = ferryx_foundation::blocking::run_blocking(move || {
            Ok(mint_ssh_login_grant(
                &auth_manager,
                crate::remote::auth::canonical_identity_dir(),
                &attach_public_key,
                gateway_port,
            ))
        })
        .await;
        match issued {
            Ok(Ok(grant)) => DaemonResponse::RemoteSshGrantOk { grant },
            Ok(Err((code, message))) => DaemonResponse::Error {
                message,
                code: Some(code.into()),
                details: None,
            },
            Err(error) => DaemonResponse::Error {
                message: error.message,
                code: Some("SSH_GRANT_FAILED".into()),
                details: None,
            },
        }
    }

    /// The listening gateway's port, starting the loopback-only listener when the saved mode is
    /// `Off` (see [`Self::issue_ssh_login_grant`]).
    pub async fn ensure_grant_gateway(
        &self,
        loopback_port: u16,
    ) -> Result<u16, (&'static str, String)> {
        let _configure = self.remote_configure_lock.lock().await;
        self.ensure_grant_gateway_locked(loopback_port).await
    }

    /// [`Self::ensure_grant_gateway`] for a caller already holding `remote_configure_lock`.
    pub(super) async fn ensure_grant_gateway_locked(
        &self,
        loopback_port: u16,
    ) -> Result<u16, (&'static str, String)> {
        let listening_port = || {
            self.remote_state
                .bound_address
                .read()
                .as_deref()
                .and_then(|address| address.parse::<std::net::SocketAddr>().ok())
                .map(|address| address.port())
                .filter(|_| *self.remote_state.is_running.read())
        };
        if let Some(port) = listening_port() {
            return Ok(port);
        }
        if self.remote_state.config.read().mode != RemoteNetworkMode::Off {
            return Err((
                "REMOTE_GATEWAY_OFF",
                "The remote gateway is not listening on this machine".into(),
            ));
        }
        let (handle, address) =
            start_loopback_only_remote_server(Arc::clone(&self.remote_state), loopback_port)
                .await
                .map_err(|message| ("SSH_GRANT_FAILED", message))?;
        if let Some(stale) = self.remote_server_handle.lock().replace(handle) {
            stale.stop();
        }
        tracing::info!(%address, "started the loopback-only gateway for an SSH grant");
        Ok(address.port())
    }

    pub async fn configure_gateway(&self, config: RemoteGatewayConfig) -> Result<(), String> {
        let _configure = self.remote_configure_lock.lock().await;
        self.configure_gateway_locked(config).await
    }

    /// [`Self::configure_gateway`] for a caller already holding `remote_configure_lock`.
    pub(super) async fn configure_gateway_locked(
        &self,
        config: RemoteGatewayConfig,
    ) -> Result<(), String> {
        let prev_config = self.remote_state.config.read().clone();
        let bound_address = self.remote_state.bound_address.read().clone();
        let bound_address = bound_address
            .as_deref()
            .and_then(|address| address.parse::<std::net::SocketAddr>().ok());
        if prev_config.mode == RemoteNetworkMode::Relay
            && config.mode == RemoteNetworkMode::Relay
            && (config.port == prev_config.port
                || bound_address.is_some_and(|address| address.port() == config.port))
            && self.remote_server_handle.lock().is_some()
        {
            let address = bound_address
                .ok_or_else(|| "Remote gateway listener address unavailable".to_string())?;
            let client = RemoteServerHandle::prepare_relay(
                Arc::clone(&self.remote_state),
                config.relay_url.as_deref(),
                address,
            )
            .await?;
            let state = Arc::clone(&self.remote_state);
            let handles = Arc::clone(&self.remote_server_handle);
            return ferryx_foundation::blocking::run_blocking(move || {
                let mut handles = handles.lock();
                let handle = handles.as_mut().ok_or_else(|| {
                    ferryx_foundation::ipc_error::IpcError::internal(
                        "Remote gateway stopped during configuration",
                    )
                })?;
                *state.config.write() = config;
                if let Err(error) = state.persist_config() {
                    *state.config.write() = prev_config;
                    return Err(ferryx_foundation::ipc_error::IpcError::internal(format!(
                        "Failed to persist remote gateway config: {error}"
                    )));
                }
                handle.replace_relay(state, client);
                Ok(())
            })
            .await
            .map_err(|error| error.to_string());
        }
        if config.mode == RemoteNetworkMode::Relay {
            RemoteServerHandle::check_relay(&self.remote_state, config.relay_url.as_deref())
                .await?;
        }
        // Every mode binds the same loopback port (so does the loopback-only grant listener of an
        // `Off` gateway): the running gateway has to release it before the next one starts.
        let released = self.release_gateway().await;
        if config.mode == RemoteNetworkMode::Off {
            *self.remote_state.config.write() = config;
            self.remote_state
                .persist_config()
                .map_err(|error| format!("Failed to persist remote gateway config: {error}"))?;
            return Ok(());
        }

        let started = self.start_gateway(config).await.and_then(|()| {
            self.remote_state
                .persist_config()
                .map_err(|error| format!("Failed to persist remote gateway config: {error}"))
        });
        let Err(error) = started else {
            return Ok(());
        };
        self.release_gateway().await;
        let Some(addresses) = released else {
            *self.remote_state.config.write() = prev_config;
            return Err(error);
        };
        crate::remote::server::wait_until_released(&addresses).await;
        if prev_config.mode == RemoteNetworkMode::Off {
            // Off with a listener: the loopback-only gateway that SSH-paired clients use.
            *self.remote_state.config.write() = prev_config;
            let port = addresses.first().map_or(0, |address| address.port());
            return match self.ensure_grant_gateway_locked(port).await {
                Ok(_) => Err(error),
                Err((_, restore)) => Err(format!(
                    "{error}. The gateway for SSH-paired devices could not be restarted: {restore}"
                )),
            };
        }
        match self.start_gateway(prev_config).await {
            Ok(()) => Err(format!(
                "{error}. The previous remote access mode is running again"
            )),
            Err(restore) => Err(format!(
                "{error}. The previous remote access mode could not be restarted: {restore}"
            )),
        }
    }

    /// Stops the running gateway and waits until its addresses are free. `None`: none was running.
    async fn release_gateway(&self) -> Option<Vec<std::net::SocketAddr>> {
        let handle = self.remote_server_handle.lock().take()?;
        let addresses = handle.stop_and_release().await;
        *self.remote_state.is_running.write() = false;
        *self.remote_state.bound_address.write() = None;
        self.remote_state.published_origins.write().clear();
        Some(addresses)
    }

    /// Starts the gateway `config` asks for, without saving it. The previous one is released.
    async fn start_gateway(&self, config: RemoteGatewayConfig) -> Result<(), String> {
        *self.remote_state.config.write() = config;
        let (handle, _address) = start_remote_server(Arc::clone(&self.remote_state)).await?;
        *self.remote_server_handle.lock() = Some(handle);
        Ok(())
    }
}
