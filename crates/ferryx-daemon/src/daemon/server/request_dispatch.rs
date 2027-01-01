//! The protocol request loop and dispatch of every DaemonRequest.

use super::*;

pub(super) fn daemon_error(message: impl ToString) -> DaemonResponse {
    DaemonResponse::Error {
        message: message.to_string(),
        code: None,
        details: None,
    }
}

fn machine_service_unavailable() -> DaemonResponse {
    DaemonResponse::Error {
        message: "MACHINE_SERVICE_UNAVAILABLE".into(),
        code: Some("MACHINE_SERVICE_UNAVAILABLE".into()),
        details: Some(serde_json::json!({ "retryable": true })),
    }
}

/// `None`: what the document's owner holds is unknown for now.
fn layout_answer(layout: Option<crate::remote::machine_protocol::SharedLayout>) -> DaemonResponse {
    match layout {
        Some(layout) => DaemonResponse::LayoutOk { layout },
        None => machine_service_unavailable(),
    }
}

pub(super) fn daemon_session_not_found(session_id: &str, source: &'static str) -> DaemonResponse {
    DaemonResponse::Error {
        message: format!("Session '{session_id}' not found"),
        code: Some("SESSION_NOT_FOUND".to_string()),
        details: Some(serde_json::json!({
            "source": source,
            "kind": "session_not_found",
            "sessionId": session_id,
        })),
    }
}

/// A blocking `ferryx ask`: it parks its connection until the person answers (minutes to a
/// day), so it must neither pin a rolling handover nor outlive its caller's connection.
pub fn is_long_poll_ask(request: &DaemonRequest) -> bool {
    matches!(
        request,
        DaemonRequest::AgentControl { request: crate::agent_control::AgentControlOp::Ask(payload), .. }
            if payload.hold.blocking
    )
}

/// Why a caller may not give this prompt answer, from where its process stands. A process in an
/// agent pane (or one that cannot be placed) never answers an approval, and no process answers
/// its own pane's prompt.
pub fn prompt_answer_refusal(
    in_a_pane: bool,
    own_pane: bool,
    question: bool,
) -> Option<&'static str> {
    if own_pane {
        Some("a pane may not answer its own prompt")
    } else if in_a_pane && !question {
        Some("only the person may answer an approval, not a process in an agent pane")
    } else {
        None
    }
}

/// What [`DaemonServer::pane_gates`] decided for one request.
struct PaneGates {
    peer_refusal: Option<DaemonResponse>,
    /// The caller runs in a vault-off pane (or left one): what it spawns is vault-off too.
    barred: bool,
    barred_listing: bool,
    vault_scope: Option<std::collections::HashSet<String>>,
    /// The vault-off pane the caller runs in, when the daemon can tell which one it is.
    vault_own: Option<String>,
}

/// A session listing as a caller in a vault-off pane may see it: only the panes in its `scope`
/// (its own and those spawned below it), so no title, folder or last output of another person's
/// pane reaches it. `None` (its pane is not known) lists nothing. Any other answer is unchanged.
pub fn vault_barred_listing(
    response: DaemonResponse,
    scope: Option<&std::collections::HashSet<String>>,
) -> DaemonResponse {
    let keep = |id: &str| scope.is_some_and(|scope| scope.contains(id));
    match response {
        DaemonResponse::ListSessionsOk { epoch, sessions } => DaemonResponse::ListSessionsOk {
            epoch,
            sessions: sessions.into_iter().filter(|id| keep(id)).collect(),
        },
        DaemonResponse::ListSessionSummariesOk {
            epoch,
            completeness,
            sessions,
        } => DaemonResponse::ListSessionSummariesOk {
            epoch,
            completeness,
            sessions: sessions
                .into_iter()
                .filter(|entry| keep(&entry.session_id))
                .collect(),
        },
        DaemonResponse::DescribeLiveSessionsOk { epoch, sessions } => {
            DaemonResponse::DescribeLiveSessionsOk {
                epoch,
                sessions: sessions
                    .into_iter()
                    .filter(|entry| keep(&entry.backend_id))
                    .collect(),
            }
        }
        DaemonResponse::AgentControlOk { mut result } => {
            if let Some(sessions) = result
                .get_mut("sessions")
                .and_then(serde_json::Value::as_array_mut)
            {
                sessions.retain(|entry| {
                    entry
                        .get("sessionId")
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(keep)
                });
            }
            DaemonResponse::AgentControlOk { result }
        }
        other => other,
    }
}

/// The session a per-session request targets, for the SESSION_NOT_OWNED gate of a committed
/// predecessor.
pub(super) fn request_session_id(request: &DaemonRequest) -> Option<&str> {
    match request {
        DaemonRequest::Write { session_id, .. }
        | DaemonRequest::PasteWrite { session_id, .. }
        | DaemonRequest::BeginPaste { session_id }
        | DaemonRequest::CancelPaste { session_id, .. }
        | DaemonRequest::Resize { session_id, .. }
        | DaemonRequest::Signal { session_id, .. }
        | DaemonRequest::Close { session_id, .. }
        | DaemonRequest::Hibernate { session_id }
        | DaemonRequest::Suspend { session_id, .. }
        | DaemonRequest::Resume { session_id, .. }
        | DaemonRequest::DescribeSession { session_id }
        | DaemonRequest::Attach { session_id, .. }
        | DaemonRequest::SubscribeGrid { session_id, .. }
        | DaemonRequest::RemoteWrite { session_id, .. }
        | DaemonRequest::RemoteResize { session_id, .. } => Some(session_id.as_str()),
        _ => None,
    }
}

/// Session ID targeted by a one-shot request that may route to an adopted legacy peer.
/// Used on the successor to serialize against `drain_retained_session` via `recovery_lock` so no
/// request observes the brief handover window between predecessor release and local restore.
pub(super) fn legacy_routed_request_session_id(request: &DaemonRequest) -> Option<&str> {
    match request {
        DaemonRequest::RemoteSessionDetails { session_id }
        | DaemonRequest::RetryRemoteSession { session_id }
        | DaemonRequest::RemoteWrite { session_id, .. }
        | DaemonRequest::RemoteResize { session_id, .. }
        | DaemonRequest::Write { session_id, .. }
        | DaemonRequest::PasteWrite { session_id, .. }
        | DaemonRequest::Resize { session_id, .. }
        | DaemonRequest::Signal { session_id, .. }
        | DaemonRequest::Close { session_id, .. }
        | DaemonRequest::DescribeSession { session_id }
        | DaemonRequest::DetectManualSsh { session_id }
        | DaemonRequest::DiscoverAgentSession { session_id, .. }
        | DaemonRequest::ResetAgentState { session_id }
        | DaemonRequest::Suspend { session_id, .. }
        | DaemonRequest::Resume { session_id, .. } => Some(session_id.as_str()),
        DaemonRequest::RetryPairedSession {
            backend_session_id, ..
        }
        | DaemonRequest::PairedRecoveryOutcome { backend_session_id }
        | DaemonRequest::PairedLoadHistory { backend_session_id } => {
            Some(backend_session_id.as_str())
        }
        _ => None,
    }
}

impl DaemonServer {
    #[cfg(feature = "test-support")]
    pub async fn handle_spawn(
        &self,
        client_request_id: &str,
        workspace_id: &str,
        options: crate::daemon::session_service::SpawnOptions,
        startup: Option<TerminalStartup>,
    ) -> Result<String, SpawnError> {
        self.session_service
            .handle_spawn(client_request_id, workspace_id, options, startup)
            .await
    }

    /// The requests a vault-off pane may make: its own agent hooks and asks, the session list
    /// (cut to `scope` by [`vault_barred_listing`]), spawning children (vault-off themselves) below
    /// a pane of its own, and reading and driving the panes in `scope`: its own pane and the panes
    /// spawned below it ([`DaemonVaultGate::barred_scope`]). `None` (the caller's pane is not
    /// known) reaches no pane. Never the owner's memory, mail or browser, and never the screen,
    /// replies or input of a pane outside `scope`, another person's included.
    ///
    /// [`DaemonVaultGate::barred_scope`]: crate::daemon::vault_gate::DaemonVaultGate::barred_scope
    pub fn open_to_vault_barred(
        request: &DaemonRequest,
        scope: Option<&std::collections::HashSet<String>>,
    ) -> bool {
        use crate::agent_control::AgentControlOp as Op;
        let barred = |id: &str| scope.is_some_and(|scope| scope.contains(id));
        match request {
            DaemonRequest::Handshake { .. }
            | DaemonRequest::Ping
            | DaemonRequest::GetCapabilities
            | DaemonRequest::Spawn { .. }
            | DaemonRequest::SpawnOperationStatus { .. }
            | DaemonRequest::CancelSpawnOperation { .. }
            | DaemonRequest::ListSessions
            | DaemonRequest::ListSessionSummaries
            | DaemonRequest::DescribeLiveSessions
            | DaemonRequest::DirectPathStatus
            | DaemonRequest::WorkloadWindowAcquire { .. }
            | DaemonRequest::WorkloadWindowRelease { .. } => true,
            DaemonRequest::AgentControl {
                host_id: None,
                request,
                ..
            } => match request {
                Op::List | Op::Ask(_) => true,
                Op::Spawn {
                    parent_session_id, ..
                } => parent_session_id.as_deref().is_none_or(barred),
                Op::WaitMulti { session_ids, .. } => session_ids.iter().all(|id| barred(id)),
                Op::Read { session_id }
                | Op::Wait { session_id, .. }
                | Op::Send { session_id, .. }
                | Op::Deliver { session_id, .. }
                | Op::Answer { session_id, .. }
                | Op::Stop { session_id, .. } => barred(session_id),
                _ => false,
            },
            // The owner's memory, mail, browser and remote desktop (the hub's `rd.*` tools),
            // whichever pane the request names.
            DaemonRequest::AgentMemoryBlock { .. }
            | DaemonRequest::Mail { .. }
            | DaemonRequest::Browser { .. }
            | DaemonRequest::RemoteDesktopAgent { .. }
            | DaemonRequest::RemoteDesktopShare { .. } => false,
            _ => request_session_id(request).is_some_and(barred),
        }
    }

    /// Whether a vault-off caller's answer to `request` lists sessions and must be cut to its scope.
    pub fn lists_sessions_to_vault_barred(request: &DaemonRequest) -> bool {
        matches!(
            request,
            DaemonRequest::ListSessions
                | DaemonRequest::ListSessionSummaries
                | DaemonRequest::DescribeLiveSessions
                | DaemonRequest::AgentControl {
                    host_id: None,
                    request: crate::agent_control::AgentControlOp::List,
                    ..
                }
        )
    }

    pub(super) async fn handle_client_on_transport<S>(
        self: &Arc<Self>,
        stream: S,
        origin: crate::daemon::supervisor_peer::PeerOrigin,
        transport: ConnectionTransport,
    ) where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        let is_local = is_local_transport(transport);
        // A local client's input right lasts only as long as its process stays connected.
        let _input_connection = crate::daemon::input_fencing::hold_while_connected(
            Self::input_device_for(origin),
        );
        // QaFixtureKind::DaemonListenerStall (QA builds only): accepted, handshake not answered until released.
        #[cfg(feature = "local-split-qa")]
        ferryx_foundation::qa_barrier::daemon_listener_stall_gate().await;
        let (read_half, mut write_half) = tokio::io::split(stream);
        let mut reader = BufReader::new(read_half);
        let mut line = String::new();
        let mut response_buf = Vec::new();
        let mut abort_rx = self.handover_manager.subscribe_client_abort();
        // Tracks whether this desktop connection announced `<profile dir>/ferryx-owner.lock`
        // awareness (`SetAppSeen(Aware)`) before opening `SubscribeRemoteEvents`. An attached
        // desktop that never announced lock support counts as `Old` regardless of bundled version.
        let mut announced_profile_lock = false;
        // Set once the connection has presented this boot's transport token. Unix inherits the
        // socket's ownership boundary and never needs the check.
        #[cfg(not(unix))]
        let mut transport_authenticated = false;
        #[cfg(not(unix))]
        const TRANSPORT_REJECTION: &str =
            "Daemon connection rejected: transport token missing or invalid";

        loop {
            tokio::select! {
                _ = abort_rx.recv() => {
                    break;
                }
                read_res = reader.read_line(&mut line) => {
                    match read_res {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                    let req: Result<DaemonRequest, _> = serde_json::from_str(line.trim());
                    // The loopback transport has no filesystem ownership boundary, so the first
                    // frame must carry this boot's token before any request is dispatched. A
                    // rejected connection is closed rather than answered, so a local process
                    // that can only read `daemon.port` cannot drive the daemon.
                    #[cfg(not(unix))]
                    if !transport_authenticated {
                        let presented = transport_token_from_line(&line);
                        if !transport_token_matches(&self.transport_token, presented.as_deref()) {
                            tracing::warn!("{}", TRANSPORT_REJECTION);
                            let mut rejection = serde_json::to_string(&DaemonResponse::Error {
                                message: TRANSPORT_REJECTION.to_string(),
                                code: Some("TRANSPORT_UNAUTHORIZED".to_string()),
                                details: None,
                            })
                            .unwrap_or_else(|_| "{\"type\":\"error\"}".to_string());
                            rejection.push('\n');
                            let _ = write_half.write_all(rejection.as_bytes()).await;
                            let _ = write_half.flush().await;
                            break;
                        }
                        transport_authenticated = true;
                    }
                    line.clear();
                    line.shrink_to(CONNECTION_BUFFER_RETAIN);
                    let should_check_retirement = matches!(
                        req.as_ref(),
                        Ok(DaemonRequest::Close { .. })
                            | Ok(DaemonRequest::Hibernate { .. })
                            | Ok(DaemonRequest::CommitHandover { .. })
                            | Ok(DaemonRequest::ReleaseRetainedSession { .. })
                    );
                    #[cfg(feature = "test-support")]
                    let is_close = matches!(req.as_ref(), Ok(DaemonRequest::Close { .. }));
                    // Every one-shot request holds a RetirementGuard until its response is written,
                    // flushed and the retirement check below has run, so a retiring daemon never
                    // exits with this response unwritten (control-v1, todo 15). Long-lived streams
                    // are excluded: they would keep a retiring daemon alive for as long as a
                    // subscriber stays connected. A Retired daemon refuses the guard; the request
                    // is still answered as before.
                    // A blocking ask parks until the person answers; holding a guard that long
                    // would freeze a rolling handover, so it is served unguarded and dropped
                    // (marking its caller detached) when the client or the daemon goes away.
                    let long_poll_ask = matches!(req.as_ref(), Ok(request) if is_long_poll_ask(request));
                    let holds_retirement_guard = !long_poll_ask && !matches!(
                        req.as_ref(),
                        Ok(DaemonRequest::Attach { .. })
                            | Ok(DaemonRequest::MachineGateway)
                            | Ok(DaemonRequest::MachineMetadataSubscribe { .. })
                            // A layout long-poll parks for up to 25 s; it must not pin a
                            // retiring daemon that long.
                            | Ok(DaemonRequest::LayoutGet { .. })
                            | Ok(DaemonRequest::WorkspaceViewGet { .. })
                            | Ok(DaemonRequest::SubscribeRemoteEvents { .. })
                            | Ok(DaemonRequest::SubscribeDag { .. })
                            | Ok(DaemonRequest::PairedExecAttach { .. })
                            | Ok(DaemonRequest::PairedBrowserAttach { .. })
                            | Ok(DaemonRequest::PairedTcpForwardAttach { .. })
                            | Ok(DaemonRequest::PairedSshAttach { .. })
                            | Ok(DaemonRequest::SubscribeMail)
                            | Ok(DaemonRequest::SubscribeGrid { .. })
                            | Ok(DaemonRequest::SubscribeMailPassive)
                            // The handover exchange itself never holds a guard: the commit waits
                            // for every guarded request to finish, so CommitHandover holding one
                            // would wait on itself.
                            | Ok(DaemonRequest::PrepareHandover)
                            | Ok(DaemonRequest::TransferSessions { .. })
                            | Ok(DaemonRequest::CommitHandover { .. })
                            | Ok(DaemonRequest::AbortHandover)
                    );
                    // While a commit is decided (HandoverStatus::Committing) a new request is not
                    // admitted: it is answered HANDOVER_BUSY, retryable, and never half-served.
                    let mut busy_refusal = None;
                    // A pane process may read the supervisor but never make the owner's
                    // decisions. Gated: every unified request (SupervisorRequestV1), a
                    // mutating SupervisorDispatch (submit: owner work into a chosen pane) and
                    // a SupervisorSetup run or adopt-all (engine on, owner identity, every lane
                    // adopted as the owner); their read-only `status` stays allowed. A lane
                    // pause is checked here and applied only when it targets a supervisor
                    // goal (hub_runtime::set_lane_paused); the legacy lane-goal requests keep
                    // their pre-existing semantics for the owner's own shell in a pane, and a
                    // supervisor goal's lane refuses them SUPERVISOR_OWNED anyway.
                    let owner_decision = matches!(
                        req.as_ref(),
                        Ok(DaemonRequest::SupervisorRequestV1 { .. } | DaemonRequest::SupervisorConverseV1 { .. })
                    )
                        // A pane process may read supervisor chat, never send or write as the owner.
                        || matches!(req.as_ref(), Ok(DaemonRequest::SupervisorChatV1 { op, .. }) if op.mutates())
                        || matches!(req.as_ref(), Ok(DaemonRequest::SupervisorDispatch { request, .. }) if request.mutates())
                        || matches!(
                            req.as_ref(),
                            Ok(DaemonRequest::SupervisorSetup { request, .. })
                                if !matches!(
                                    request,
                                    crate::daemon::protocol::SupervisorSetupAction::Status
                                        | crate::daemon::protocol::SupervisorSetupAction::ProjectMemory
                                )
                        )
                        || matches!(req.as_ref(), Ok(DaemonRequest::KillProcess { .. }))
                        || matches!(req.as_ref(), Ok(request) if request.is_owner_supervisor_control());
                    // Mail that sends as the owner, exports or uses a secret key, or changes
                    // accounts, settings or rules is refused to a process inside a Ferryx pane,
                    // by the same peer check (mail_service::owner_only_reason). A paired peer is
                    // refused all mail below (MAIL_LOCAL_ONLY).
                    let mail_owner_method = match req.as_ref() {
                        Ok(DaemonRequest::Mail { method, args }) if is_local => {
                            crate::daemon::mail_service::owner_only_reason(method, args).map(|reason| (method.clone(), reason))
                        }
                        Ok(DaemonRequest::MailImportLegacy { .. }) if is_local => {
                            Some(("MailImportLegacy".to_owned(), "replaces the mail store"))
                        }
                        _ => None,
                    };
                    // One boxed future: each `.await` here adds to this loop's poll frame (see
                    // `DAEMON_WORKER_STACK_BYTES`).
                    let PaneGates { peer_refusal, barred, barred_listing, vault_scope, vault_own } = Box::pin(self.pane_gates(
                        origin,
                        req.as_ref().ok(),
                        is_local,
                        owner_decision,
                        mail_owner_method,
                    ))
                    .await;
                    // The pause gate's peer check, which also decides that a pane process's agent
                    // control of a paired pane keeps the paired path the holder's agent-control
                    // switch gates, on standby too. One call site: each `.await` here adds its
                    // future to this function's poll frame (see `DAEMON_WORKER_STACK_BYTES`).
                    #[cfg(feature = "hub")]
                    let pause_peer_refusal = if matches!(req.as_ref(), Ok(DaemonRequest::SupervisorSetPaused { .. }))
                        || (is_local
                            && matches!(req.as_ref(), Ok(DaemonRequest::AgentControl { host_id: Some(_), .. }))
                            && crate::hub_runtime::on_standby())
                    {
                        self.supervisor_peer_refusal(origin).await
                    } else {
                        None
                    };
                    #[cfg(feature = "hub")]
                    let pane_peer = pause_peer_refusal.is_some();
                    let retirement_guard = if holds_retirement_guard {
                        match self
                            .handover_manager
                            .retain_request(Arc::clone(&self.terminal_service))
                        {
                            Ok(guard) => Some(guard),
                            Err(refusal) if crate::daemon::handover::is_spawn_gate_busy(&refusal) => {
                                busy_refusal = Some(DaemonResponse::Error {
                                    code: Some(crate::daemon::handover::HANDOVER_BUSY.into()),
                                    message: refusal,
                                    details: None,
                                });
                                None
                            }
                            Err(_) => None,
                        }
                    } else {
                        None
                    };

                    // Serialize one-shot requests targeting an adopted legacy peer against
                    // `drain_retained_session` (`recovery_lock`) so no client call can hit the
                    // retiring predecessor in the brief window after `ReleaseRetainedSession` and
                    // before `restore_retained_source` completes on this successor.
                    let legacy_route_guard = match (
                        holds_retirement_guard && busy_refusal.is_none() && peer_refusal.is_none(),
                        req.as_ref().ok().and_then(legacy_routed_request_session_id),
                    ) {
                        (true, Some(id))
                            if !self.handover_manager.session_not_owned(id)
                                && self.session_router.find_legacy_peer_for_session(id).is_some() =>
                        {
                            Some(self.session_router.recovery_lock.lock().await)
                        }
                        _ => None,
                    };

                    let recovery_id = match req.as_ref() {
                        Ok(DaemonRequest::RetryRemoteSession { session_id }
                            | DaemonRequest::RemoteSessionDetails { session_id }) => Some(session_id.as_str()),
                        Ok(DaemonRequest::RetryPairedSession { backend_session_id, .. }
                            | DaemonRequest::PairedRecoveryOutcome { backend_session_id }) => Some(backend_session_id.as_str()),
                        Ok(DaemonRequest::Attach { session_id, .. }
                            | DaemonRequest::DescribeSession { session_id }) => Some(session_id.as_str()),
                        _ => None,
                    };
                    let recovery_refusal = if busy_refusal.is_none()
                        && peer_refusal.is_none()
                        && !recovery_id.is_some_and(|id| self.handover_manager.session_not_owned(id))
                    {
                        if let Some(id) = recovery_id {
                            // Boxed: this function's poll frame is already ~1.4 MB in an
                            // unoptimized build (see DAEMON_WORKER_STACK_BYTES), and both recovery
                            // futures inline would grow it on every connection.
                            let holds_recovery_lock = legacy_route_guard.is_some();
                            let res = Box::pin(async {
                                if holds_recovery_lock {
                                    self.session_service
                                        .recover_retained_session_locked(id, &self.paired_hosts)
                                        .await
                                } else {
                                    self.session_service
                                        .recover_retained_session(id, &self.paired_hosts)
                                        .await
                                }
                            })
                            .await;
                            res.err().map(daemon_error)
                        } else { None }
                    } else { None };
                    let mut commit_reply_sent: Option<tokio::sync::oneshot::Sender<()>> = None;
                    let mut caller_gone = false;
                    crate::hub_runtime::reset_admission();
                    #[cfg(feature = "hub")]
                    let bot_refusal = match req.as_ref().ok().and_then(|r| r.supervisor_bot_scope()) {
                        Some(raw_bot)
                            if busy_refusal.is_none()
                                && recovery_refusal.is_none()
                                && peer_refusal.is_none() =>
                        {
                            crate::hub_runtime::require_hosted_bot_async(
                                Some(self.remote_state().as_ref()),
                                raw_bot,
                                crate::hub_runtime::AbsentBot::Hosted,
                            )
                            .await
                            .err()
                            .map(|failure| DaemonResponse::Error {
                                message: failure.message.clone(),
                                code: Some(failure.code.clone()),
                                details: Some(failure.to_json()),
                            })
                        }
                        _ => None,
                    };
                    #[cfg(not(feature = "hub"))]
                    let bot_refusal: Option<DaemonResponse> = None;
                    // On standby the lease holder answers the owner's supervisor calls; a
                    // refused or busy request never goes out. `holder_response` boxes its own
                    // future, so this poll frame holds a pointer rather than the future.
                    #[cfg(feature = "hub")]
                    let mut holder_answer = match req.as_ref() {
                        Ok(request)
                            if is_local
                                && busy_refusal.is_none()
                                && recovery_refusal.is_none()
                                && peer_refusal.is_none()
                                && bot_refusal.is_none() =>
                        {
                            crate::hub_runtime::holder_response(self.remote_state(), request, pane_peer).await
                        }
                        _ => None,
                    };
                    #[cfg(not(feature = "hub"))]
                    let mut holder_answer: Option<DaemonResponse> = None;
                    #[cfg_attr(not(feature = "hub"), allow(unused_mut))]
                    let mut resp = match req {
                _ if busy_refusal.is_some() => busy_refusal.take().expect("checked above"),
                _ if recovery_refusal.is_some() => recovery_refusal.expect("checked above"),
                _ if peer_refusal.is_some() => peer_refusal.expect("checked above"),
                _ if bot_refusal.is_some() => bot_refusal.expect("checked above"),
                _ if holder_answer.is_some() => holder_answer.take().expect("checked above"),
                // A committed predecessor never serves a local session it transferred: the
                // successor is that session's only owner (todo 8).
                Ok(ref request) if request_session_id(request)
                    .is_some_and(|id| self.handover_manager.session_not_owned(id)) =>
                {
                    let session_id = request_session_id(request).unwrap_or_default().to_owned();
                    DaemonResponse::Error {
                        code: Some(crate::daemon::handover::SESSION_NOT_OWNED.into()),
                        message: format!("Session '{session_id}' was transferred to the successor daemon"),
                        details: Some(serde_json::json!({ "sessionId": session_id })),
                    }
                }
                Ok(DaemonRequest::Handshake { version, .. }) => {
                    if self.handover_manager.status() == crate::daemon::handover::HandoverStatus::Retired {
                        DaemonResponse::Error {
                            code: Some("DAEMON_RETIRED".into()),
                            message: "Daemon ownership transferred to successor".into(),
                            details: None,
                        }
                    } else if version != DAEMON_PROTOCOL_VERSION {
                        DaemonResponse::ProtocolMismatch {
                            expected_version: DAEMON_PROTOCOL_VERSION,
                            received_version: version,
                        }
                    } else {
                        DaemonResponse::HandshakeOk {
                            version: DAEMON_PROTOCOL_VERSION,
                            pid: std::process::id(),
                            epoch: self.epoch,
                            binary_path: self.binary_path.clone(),
                            binary_mtime_ms: self.binary_mtime_ms,
                            daemon_version: Some(env!("FERRYX_APP_VERSION").to_string()),
                            capabilities: self.capabilities(is_local).await,
                            admission_time_unix_ms: Some(
                                std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .map(|d| d.as_millis() as u64)
                                    .unwrap_or(0),
                            ),
                        }
                    }
                }
                Ok(DaemonRequest::Ping) => DaemonResponse::Pong,
                Ok(DaemonRequest::DirectPathStatus) => DaemonResponse::DirectPathStatusOk {
                    status: crate::paired_host::direct_metrics::GLOBAL_DIRECT_METRICS.snapshot(),
                },
                Ok(DaemonRequest::PermissionsStatus) => {
                    if !is_local {
                        DaemonResponse::Error {
                            code: Some("PERMISSION_DENIED".into()),
                            message: "Permissions inspection over daemon socket is local-only".into(),
                            details: None,
                        }
                    } else {
                        match ferryx_foundation::blocking::run_blocking(|| {
                            Ok(crate::permissions::daemon_permissions_snapshot())
                        })
                        .await
                        {
                            Ok(snapshot) => DaemonResponse::PermissionsStatusOk { snapshot },
                            Err(error) => {
                                daemon_error(format!("Permissions sampling failed: {error}"))
                            }
                        }
                    }
                }
                Ok(DaemonRequest::RequestPermission { target }) => {
                    if !is_local {
                        DaemonResponse::Error {
                            code: Some("PERMISSION_DENIED".into()),
                            message: "Permission requests over daemon socket are local-only".into(),
                            details: None,
                        }
                    } else {
                        match target.as_str() {
                            "accessibility" => {
                                match ferryx_foundation::blocking::run_blocking(|| {
                                    Ok(crate::permissions::request_accessibility())
                                })
                                .await
                                {
                                    Ok(granted) => DaemonResponse::RequestPermissionOk { granted },
                                    Err(error) => daemon_error(format!(
                                        "Accessibility request failed: {error}"
                                    )),
                                }
                            }
                            "screen_recording" | "screenRecording" => {
                                match ferryx_foundation::blocking::run_blocking(|| {
                                    Ok(crate::permissions::request_screen_recording())
                                })
                                .await
                                {
                                    Ok(granted) => DaemonResponse::RequestPermissionOk { granted },
                                    Err(error) => daemon_error(format!(
                                        "Screen recording request failed: {error}"
                                    )),
                                }
                            }
                            _ => DaemonResponse::Error {
                                code: Some("INVALID_ARGUMENT".into()),
                                message: format!("Unknown permission request target: {target}"),
                                details: None,
                            },
                        }
                    }
                }
                Ok(DaemonRequest::ResourceUsage) => {
                    let probes = self.resource_probes();
                    let sampler = Arc::clone(&self.resource_sampler);
                    let runtime_dir = get_runtime_dir();
                    match ferryx_foundation::blocking::run_blocking(move || Ok(sampler.sample(&probes, &runtime_dir))).await {
                        Ok(snapshot) => DaemonResponse::ResourceUsageOk { snapshot },
                        Err(error) => daemon_error(format!("Resource sampling failed: {error}")),
                    }
                }
                Ok(DaemonRequest::ResourceProcesses { session_id }) => {
                    if !is_local {
                        DaemonResponse::Error {
                            code: Some("PERMISSION_DENIED".into()),
                            message: "Process inspection over daemon socket is local-only".into(),
                            details: None,
                        }
                    } else if session_id.as_deref().is_some_and(|sid| {
                        sid.is_empty() || sid.len() > 128 || sid.chars().any(char::is_control)
                    }) {
                        DaemonResponse::Error {
                            code: Some("INVALID_ARGUMENT".into()),
                            message: "Invalid session_id filter".into(),
                            details: None,
                        }
                    } else {
                        let probes = self.resource_probes();
                        let sampler = Arc::clone(&self.resource_sampler);
                        let extra_protected = match origin {
                            crate::daemon::supervisor_peer::PeerOrigin::Process(peer) => vec![peer.pid],
                            _ => Vec::new(),
                        };
                        match ferryx_foundation::blocking::run_blocking(move || {
                            Ok(sampler.sample_processes(
                                &probes,
                                session_id.as_deref(),
                                &extra_protected,
                            ))
                        })
                        .await
                        {
                            Ok(snapshot) => DaemonResponse::ResourceProcessesOk { snapshot },
                            Err(error) => daemon_error(format!("Process sampling failed: {error}")),
                        }
                    }
                }
                Ok(DaemonRequest::KillProcess { pid, started_at }) => {
                    if !is_local {
                        DaemonResponse::Error {
                            code: Some("PERMISSION_DENIED".into()),
                            message: "Process termination over daemon socket is local-only".into(),
                            details: None,
                        }
                    } else {
                        let extra_protected = match origin {
                            crate::daemon::supervisor_peer::PeerOrigin::Process(peer) => vec![peer.pid],
                            _ => Vec::new(),
                        };
                        match ferryx_foundation::blocking::run_blocking(move || {
                            crate::daemon::resource_usage::kill_process(
                                pid,
                                started_at,
                                &extra_protected,
                            )
                            .map_err(ferryx_foundation::ipc_error::IpcError::from)
                        })
                        .await
                        {
                            Ok(()) => DaemonResponse::KillProcessOk,
                            Err(error) => DaemonResponse::Error {
                                code: Some(error.code.to_string()),
                                message: error.message,
                                details: error.details,
                            },
                        }
                    }
                }
                // Compat for GUIs before mobile-standalone-diff-removal; remove at the next
                // DAEMON_PROTOCOL_VERSION bump. Terminal turns are no longer snapshotted.
                Ok(DaemonRequest::TurnSources { .. }) => DaemonResponse::TurnSourcesOk { sources: Vec::new() },
                Ok(DaemonRequest::AgentPromptGet { session_id, registry_id }) => {
                    match crate::remote::server::agent_control_service::prompt_get(&self.remote_state, &session_id, registry_id).await {
                        Ok(prompt) => DaemonResponse::AgentPromptGetOk { prompt },
                        Err(error) => crate::remote::server::agent_control_service::error_response(error),
                    }
                }
                Ok(DaemonRequest::AgentPromptAnswer { session_id, prompt_id, screen_revision, answer, registry_id }) => {
                    match crate::remote::server::agent_control_service::prompt_answer(
                        &self.remote_state, session_id, prompt_id, screen_revision, answer, registry_id,
                    ).await {
                        Ok(receipt) => DaemonResponse::AgentPromptAnswerOk { receipt },
                        Err(error) => crate::remote::server::agent_control_service::error_response(error),
                    }
                }
                Ok(DaemonRequest::AgentPromptResolveAmbiguous { session_id, prompt_id, screen_revision }) => {
                    match crate::remote::server::agent_control_service::prompt_resolve_ambiguous(
                        &self.remote_state, session_id, prompt_id, screen_revision,
                    ).await {
                        Ok(()) => DaemonResponse::AgentPromptResolveAmbiguousOk,
                        Err(error) => crate::remote::server::agent_control_service::error_response(error),
                    }
                }
                Ok(DaemonRequest::ReferenceChatIdentity) => DaemonResponse::ReferenceChatIdentityOk {
                    identity: crate::remote::server::desktop_reference_chat_identity(&self.remote_state),
                },
                Ok(DaemonRequest::AgentMemoryBlock { cwd, session_id }) => DaemonResponse::AgentMemoryBlockOk {
                    block: crate::hub_runtime::agent_memory_block(&self.remote_state, cwd, session_id).await,
                },
                Ok(DaemonRequest::ReferenceChat { request }) => {
                    let session_id = request.target.target.backend_session_id.as_str();
                    let descriptor = self.terminal_service.paired().descriptor(session_id);
                    let forwarded = crate::remote::reference_chat::paired_forward::forward(
                        self.paired_hosts(),
                        descriptor,
                        &request,
                    )
                    .await;
                    DaemonResponse::ReferenceChatOk {
                        reply: match forwarded {
                            Some(reply) => reply,
                            None => {
                                crate::remote::server::desktop_reference_chat(
                                    &self.remote_state,
                                    request,
                                )
                                .await
                            }
                        },
                    }
                }
                Ok(DaemonRequest::ReferenceChatFile { session_id, op }) => {
                    let descriptor = self.terminal_service.paired().descriptor(&session_id);
                    let reply = if crate::terminal::paired_runtime::Runtime::owns(&session_id) {
                        crate::remote::reference_chat::paired_forward::forward_file(
                            self.paired_hosts(),
                            descriptor,
                            &session_id,
                            &op,
                        )
                        .await
                    } else {
                        Some(
                            crate::remote::server::desktop_reference_chat_file(
                                &self.remote_state,
                                &session_id,
                                op,
                            )
                            .await,
                        )
                    };
                    DaemonResponse::ReferenceChatFileOk { reply }
                }
                Ok(DaemonRequest::GetAgentGuard) => team_machine::agent_guard_get().await,
                Ok(DaemonRequest::SetAgentGuard { settings }) => team_machine::agent_guard_set(settings).await,
                Ok(DaemonRequest::AgentGuardRulesGet { request }) => team_machine::agent_guard_rules_get(request).await,
                Ok(DaemonRequest::AgentGuardRulesSet { request }) => team_machine::agent_guard_rules_set(request).await,
                Ok(DaemonRequest::CommitOwnerResolve { request }) => {
                    team_machine::commit_owner_resolve(&self.workspace_registry, request).await
                }
                Ok(DaemonRequest::HistorySearchCrossProvider { request }) => team_machine::history_search(request).await,
                Ok(DaemonRequest::WorkloadWindowAcquire { request }) => DaemonResponse::WorkloadWindowOk {
                    response: crate::daemon::workload_window::global().handle_acquire(&request),
                },
                Ok(DaemonRequest::WorkloadWindowRelease { request }) => DaemonResponse::WorkloadWindowOk {
                    response: crate::daemon::workload_window::global().handle_release(&request),
                },
                Ok(request @ (DaemonRequest::AccountProfilesList { .. }
                    | DaemonRequest::AccountProfilesUpsert { .. }
                    | DaemonRequest::AccountProfilesDelete { .. }
                    | DaemonRequest::AccountProfilesSetChain { .. })) => team_machine::account_profiles(request).await,
                Ok(DaemonRequest::TerminalInputAckSnapshot { key }) => team_machine::input_ack_snapshot(&key),
                // Todo 7: the seven tunnel arms answer from the daemon-owned registry.
                // The local-owner boundary is checked per variant by the dispatch fn, and
                // the platform refusal is a `#[cfg(windows)]` alternative body, never a
                // return ahead of code that names the unix-only registry.
                Ok(DaemonRequest::SshTunnelStart { request }) => {
                    self.tunnel_dispatch.start(request, is_local).await
                }
                Ok(DaemonRequest::SshTunnelStop { request }) => {
                    self.tunnel_dispatch.stop(request, is_local).await
                }
                Ok(DaemonRequest::SshTunnelList) => {
                    self.tunnel_dispatch.list(is_local).await
                }
                Ok(DaemonRequest::SshTunnelInvalidateHost { request }) => {
                    self.tunnel_dispatch.invalidate_host(request, is_local).await
                }
                Ok(DaemonRequest::SshTunnelSpecsSave { request }) => {
                    self.tunnel_dispatch.specs_save(request, is_local).await
                }
                Ok(DaemonRequest::SshTunnelSpecsReset) => {
                    self.tunnel_dispatch.specs_reset(is_local).await
                }
                Ok(DaemonRequest::SshTunnelForgetHost { request }) => {
                    self.tunnel_dispatch.forget_host(request, is_local).await
                }
                Ok(DaemonRequest::SshPassword { host, password }) => {
                    let new_password_for = password.is_some().then(|| host.id.clone());
                    let result = ferryx_foundation::blocking::run_blocking(move || match password {
                        Some(password) => crate::ssh::password::set(&host, password),
                        None => crate::ssh::password::clear(&host),
                    }).await;
                    match result {
                        Ok(()) => {
                            if let Some(host_id) = new_password_for {
                                self.session_service.forget_failed_ssh_logins(&host_id);
                            }
                            DaemonResponse::Pong
                        }
                        Err(error) => DaemonResponse::WorktreeError { error },
                    }
                }
                Ok(DaemonRequest::RemoteSessionDetails { session_id })
                    if crate::terminal::paired_runtime::Runtime::owns(&session_id) =>
                {
                    Box::pin(self.paired_session_details(&session_id)).await
                }
                Ok(DaemonRequest::RemoteSessionDetails { session_id }) => {
                    // A session that already settled out of the runtime still has to answer for
                    // itself: the pane kept the id and waits to resume on it. Without the recorded
                    // terminal observation the answer degrades to "details absent", which the GUI
                    // cannot tell apart from "this daemon never owned it".
                    let local_details = self.terminal_service.remote().settled_details(&session_id);
                    // A rolling handover leaves live remote sessions with the draining
                    // predecessor (restore_remote_sessions_at skips them on purpose), so the
                    // local runtime legitimately has no entry. Answering `details: null` would
                    // make the GUI treat the session as missing and respawn it; route the query
                    // to the daemon that still owns the controller instead.
                    let routed = match local_details.is_none()
                        .then(|| self.session_service.router().find_legacy_peer_for_session(&session_id))
                        .flatten()
                    {
                        Some(peer) => match peer.send_request(&DaemonRequest::RemoteSessionDetails { session_id: session_id.clone() }).await {
                            Ok(response) => match &response {
                                // The peer does not know this session either: fall back to the
                                // local answer (including the legacy direct-SSH classification).
                                // Only the structured discriminator counts; message text must
                                // never reclassify an unrelated peer error as "session absent".
                                DaemonResponse::Error { code, .. }
                                    if code.as_deref() == Some("SESSION_NOT_FOUND") => None,
                                _ => Some(response),
                            },
                            // A transport failure is not evidence of absence; never degrade it
                            // into `details: null`.
                            Err(error) => Some(daemon_error(format!("Legacy peer remote session details failed: {error}"))),
                        },
                        None => None,
                    };
                    match routed {
                        Some(response) => response,
                        None => {
                            let legacy_direct_ssh = local_details.is_none() && self.session_metadata.read().get(&session_id).is_some_and(|m| crate::ssh::projects::is_remote(&m.workspace_id));
                            DaemonResponse::RemoteSessionDetailsOk { details: local_details.map(Box::new), legacy_direct_ssh, paired: None }
                        }
                    }
                }
                #[cfg(feature = "local-split-qa")]
                Ok(DaemonRequest::QaCreateRemoteSession { config, params, client_request_id }) => {
                    if !active_transport_qa_profile() {
                        DaemonResponse::Error {
                            message: "Transport QA session creation requires an isolated QA runtime and data directory".into(),
                            code: Some("QA_ISOLATION_REQUIRED".into()),
                            details: None,
                        }
                    } else {
                    match self.terminal_service.remote()
                        .create_for_transport_qa(config, params, client_request_id).await
                    {
                        Ok((descriptor, details)) => DaemonResponse::QaCreateRemoteSessionOk { descriptor, details },
                        Err(failure) => DaemonResponse::RemoteSessionError { failure },
                    }
                    }
                }
                #[cfg(feature = "local-split-qa")]
                Ok(DaemonRequest::QaRemoteOwnerMutation { session_id, operation, generation, data }) => {
                    if !active_transport_qa_profile() {
                        DaemonResponse::Error { message: "Transport QA owner mutation requires an isolated QA runtime".into(), code: Some("QA_ISOLATION_REQUIRED".into()), details: None }
                    } else {
                        let remote = self.terminal_service.remote();
                        let result = match operation.as_str() {
                            "write" => match generation {
                                Some(generation) => remote.transport_qa_write(&session_id, generation, data).await,
                                None => Err(crate::terminal::remote::RemoteFailure::new(crate::terminal::remote::RemoteFailureKind::Protocol, "write requires generation")),
                            },
                            "close" => remote.transport_qa_close(&session_id).await,
                            "recover" => remote.transport_qa_recover(&session_id),
                            _ => Err(crate::terminal::remote::RemoteFailure::new(crate::terminal::remote::RemoteFailureKind::Protocol, "unsupported QA owner mutation")),
                        };
                        match result {
                            Ok(()) => match remote.details(&session_id) {
                                Some(details) => DaemonResponse::QaRemoteOwnerAuditOk {
                                    events: remote.transport_qa_audit(&session_id), details,
                                },
                                None => daemon_error("QA session details disappeared"),
                            },
                            Err(failure) => DaemonResponse::RemoteSessionError { failure },
                        }
                    }
                }
                #[cfg(feature = "local-split-qa")]
                Ok(DaemonRequest::QaRemoteOwnerAudit { session_id }) => {
                    if !active_transport_qa_profile() {
                        DaemonResponse::Error { message: "Transport QA owner audit requires an isolated QA runtime".into(), code: Some("QA_ISOLATION_REQUIRED".into()), details: None }
                    } else {
                        match self.terminal_service.remote().details(&session_id) {
                            Some(details) => DaemonResponse::QaRemoteOwnerAuditOk {
                                events: self.terminal_service.remote().transport_qa_audit(&session_id), details,
                            },
                            None => daemon_error("QA session not found"),
                        }
                    }
                }
                #[cfg(feature = "local-split-qa")]
                Ok(DaemonRequest::QaRemoteOwnerWaitState { session_id, state }) => {
                    if !active_transport_qa_profile() {
                        DaemonResponse::Error { message: "Transport QA owner state wait requires an isolated QA runtime".into(), code: Some("QA_ISOLATION_REQUIRED".into()), details: None }
                    } else {
                        match self.terminal_service.remote().transport_qa_wait_state(&session_id, state).await {
                            Ok(details) => DaemonResponse::QaRemoteOwnerWaitStateOk { details },
                            Err(failure) => DaemonResponse::RemoteSessionError { failure },
                        }
                    }
                }
                #[cfg(feature = "local-split-qa")]
                Ok(DaemonRequest::QaRemoteOwnerWaitRefusals { session_id, count }) => {
                    if !active_transport_qa_profile() {
                        DaemonResponse::Error { message: "Transport QA refusal wait requires an isolated QA runtime".into(), code: Some("QA_ISOLATION_REQUIRED".into()), details: None }
                    } else {
                        match self.terminal_service.remote().transport_qa_wait_refusals(&session_id, count).await {
                            Ok(details) => DaemonResponse::QaRemoteOwnerWaitRefusalsOk { details },
                            Err(failure) => DaemonResponse::RemoteSessionError { failure },
                        }
                    }
                }
                #[cfg(feature = "local-split-qa")]
                Ok(DaemonRequest::QaRemoteOwnerReleaseFaultRoute { session_id }) => {
                    if !active_transport_qa_profile() {
                        DaemonResponse::Error { message: "Transport QA fault route requires an isolated QA runtime".into(), code: Some("QA_ISOLATION_REQUIRED".into()), details: None }
                    } else {
                        match self.terminal_service.remote().transport_qa_release_fault_route(&session_id) {
                            Ok(details) => DaemonResponse::QaRemoteOwnerReleaseFaultRouteOk { details },
                            Err(failure) => DaemonResponse::RemoteSessionError { failure },
                        }
                    }
                }
                Ok(DaemonRequest::MachineGateway) => {
                    if let Err(error) = write_half.write_all(b"{\"type\":\"machineGatewayOk\"}\n").await {
                        tracing::warn!(%error, "Legacy machine gateway admission failed");
                        return;
                    }
                    Box::pin(machine_gateway::serve(tokio::io::join(reader, write_half), self.remote_state().clone())).await;
                    return;
                }
                Ok(DaemonRequest::MachineMetadataSubscribe { target }) => {
                    if let Err(error) = self.session_service.serve_metadata(tokio::io::join(reader, write_half), target).await {
                        tracing::debug!(%error, "Owner metadata subscription ended");
                    }
                    return;
                }
                Ok(DaemonRequest::MachineSessionMetadata { target, report }) => {
                    match Box::pin(self.session_service.validate_machine_agent_report(target, report, false)).await {
                        Ok(session) => DaemonResponse::MachineSessionDetailOk { detail: crate::remote::machine_protocol::SessionDetail::Running { session } },
                        Err(message) => daemon_error(message),
                    }
                }
                Ok(DaemonRequest::MachineSessionDetail { session_id }) => {
                    match Box::pin(self.session_service.machine_detail_routed(&session_id, crate::scoped_contracts::Epoch(self.epoch))).await {
                        Ok(detail) => DaemonResponse::MachineSessionDetailOk { detail },
                        Err(message) => daemon_error(message),
                    }
                }
                Ok(DaemonRequest::RetryPaneRestore { session_id }) => {
                    match self.session_service.retry_pane_restore(&session_id).await {
                        Ok(()) => DaemonResponse::RetryPaneRestoreOk,
                        Err(refused) => DaemonResponse::Error {
                            message: refused.code.clone(),
                            code: Some(refused.code),
                            details: refused.survivor.map(|(pid, command)| {
                                serde_json::json!({
                                    "survivorPid": pid,
                                    "survivorCommand": command,
                                })
                            }),
                        },
                    }
                }
                Ok(DaemonRequest::RetryRemoteSession { session_id })
                    if crate::terminal::paired_runtime::Runtime::owns(&session_id) =>
                {
                    Box::pin(self.retry_paired_session(&session_id)).await
                }
                Ok(DaemonRequest::RetryRemoteSession { session_id }) => {
                    // Retry must reach the daemon that owns the controller: during a rolling
                    // handover that is the draining predecessor, not this runtime.
                    match (!self.terminal_service.remote().contains(&session_id))
                        .then(|| self.session_service.router().find_legacy_peer_for_session(&session_id))
                        .flatten()
                    {
                        Some(peer) => match peer.send_request(&DaemonRequest::RetryRemoteSession { session_id: session_id.clone() }).await {
                            Ok(response) => response,
                            Err(error) => daemon_error(format!("Legacy peer remote session retry failed: {error}")),
                        },
                        None => match self.validate_session_ssh_target(&session_id).await {
                            Err(e) => DaemonResponse::Error {
                                message: e.message,
                                code: Some(e.code.to_string()),
                                details: e.details,
                            },
                            Ok(()) => match self.terminal_service.remote().retry(&session_id) {
                                Ok(()) => DaemonResponse::RetryRemoteSessionOk,
                                Err(failure) => DaemonResponse::RemoteSessionError { failure },
                            }
                        }
                    }
                },
                Ok(DaemonRequest::RemoteWrite { session_id, generation, data }) if self.serves_paired_here(&session_id) => {
                    if let Some(refusal) = self.input_fence_refusal(
                        &session_id,
                        origin,
                        crate::daemon::input_fencing::classify_input(&data),
                    ) {
                        refusal
                    } else {
                    // Raw input: marked before it is written, so no supervisor delivery claims its turn.
                    crate::remote::server::agent_control_service::note_raw_write(&self.remote_state.agent_events, &session_id, &data);
                    match self.terminal_service.write_input_operation(&session_id, generation, data) {
                        Ok(op) => match op.await {
                            Ok(()) => if qa_hold_write_ack(&session_id, &mut reader).await { DaemonResponse::WriteOk } else { break },
                            Err(e) => daemon_error(e.to_string()),
                        },
                        Err(e) => daemon_error(e.to_string()),
                    }
                    }
                }
                Ok(DaemonRequest::RemoteResize { session_id, generation, cols, rows }) if self.serves_paired_here(&session_id) => {
                    self.record_desktop_geometry(&session_id, cols, rows);
                    match self.terminal_service.resize_operation(&session_id, generation, cols, rows) {
                        Ok(op) => match op.await { Ok(()) => DaemonResponse::ResizeOk, Err(e) => daemon_error(e.to_string()) },
                        Err(e) => daemon_error(e.to_string()),
                    }
                }
                Ok(DaemonRequest::RemoteWrite { session_id, generation, data }) => {
                    if let Some(refusal) = self.input_fence_refusal(
                        &session_id,
                        origin,
                        crate::daemon::input_fencing::classify_input(&data),
                    ) {
                        refusal
                    } else {
                    crate::remote::server::agent_control_service::note_raw_write(&self.remote_state.agent_events, &session_id, &data);
                    match (!self.terminal_service.remote().contains(&session_id))
                        .then(|| self.session_service.router().find_legacy_peer_for_session(&session_id))
                        .flatten()
                    {
                        Some(peer) => match peer.send_request(&DaemonRequest::RemoteWrite { session_id, generation, data }).await {
                            Ok(response) => response,
                            Err(error) => daemon_error(format!("Legacy peer remote write failed: {error}")),
                        },
                        None => match self.validate_session_ssh_target(&session_id).await {
                            Err(e) => DaemonResponse::Error {
                                message: e.message,
                                code: Some(e.code.to_string()),
                                details: e.details,
                            },
                            Ok(()) => match self.terminal_service.remote().write(&session_id, generation, data) {
                                Ok(op) => match op.await {
                                    Ok(()) => if qa_hold_write_ack(&session_id, &mut reader).await { DaemonResponse::WriteOk } else { break },
                                    Err(failure) => DaemonResponse::RemoteSessionError { failure },
                                },
                                Err(failure) => DaemonResponse::RemoteSessionError { failure },
                            }
                        }
                    }
                    }
                }
                Ok(DaemonRequest::RemoteResize { session_id, generation, cols, rows }) => {
                    self.record_desktop_geometry(&session_id, cols, rows);
                    match (!self.terminal_service.remote().contains(&session_id))
                        .then(|| self.session_service.router().find_legacy_peer_for_session(&session_id))
                        .flatten()
                    {
                        Some(peer) => match peer.send_request(&DaemonRequest::RemoteResize { session_id, generation, cols, rows }).await {
                            Ok(response) => response,
                            Err(error) => daemon_error(format!("Legacy peer remote resize failed: {error}")),
                        },
                        None => match self.validate_session_ssh_target(&session_id).await {
                            Err(e) => DaemonResponse::Error {
                                message: e.message,
                                code: Some(e.code.to_string()),
                                details: e.details,
                            },
                            Ok(()) => match self.terminal_service.remote().resize(&session_id, generation, cols, rows) {
                                Ok(op) => match op.await { Ok(()) => DaemonResponse::ResizeOk, Err(failure) => DaemonResponse::RemoteSessionError { failure } },
                                Err(failure) => DaemonResponse::RemoteSessionError { failure },
                            }
                        }
                    }
                },
                Ok(DaemonRequest::CreateWorktree { workspace_id, worktree, base_ref }) => {
                    match crate::remote::workspace_api::worktrees::owner_mutation(self.remote_state().clone(), workspace_id, worktree, base_ref, None).await {
                        Ok(response) => response,
                        Err(message) => daemon_error(message),
                    }
                }
                Ok(DaemonRequest::DeleteWorktree { workspace_id, worktree, delete_branch, destructive }) => {
                    match crate::remote::workspace_api::worktrees::owner_mutation(self.remote_state().clone(), workspace_id, worktree, None, Some((delete_branch, destructive))).await {
                        Ok(response) => response,
                        Err(message) => daemon_error(message),
                    }
                }
                Ok(DaemonRequest::SyncDesktopLocalProjects { projects }) => {
                    match Box::pin(self.session_service.sync_desktop_local_projects(projects)).await {
                        Ok(()) => DaemonResponse::RegisterWorkspaceOk,
                        Err(error) => daemon_error(error),
                    }
                }
                Ok(DaemonRequest::ListCatalogProjects) => {
                    let service = Arc::clone(&self.session_service.workspace_service);
                    match ferryx_foundation::blocking::run_blocking(move || Ok(service.catalog())).await {
                        Ok(Ok(catalog)) => DaemonResponse::CatalogProjectsOk { projects: catalog.projects() },
                        Ok(Err(error)) => daemon_error(error),
                        Err(error) => daemon_error(error.to_string()),
                    }
                }
                Ok(DaemonRequest::SyncDesktopSidebar { model }) => {
                    let service = Arc::clone(&self.session_service.workspace_service);
                    match ferryx_foundation::blocking::run_blocking(move || Ok(service.sync_desktop_sidebar(model))).await {
                        Ok(Ok(revision)) => DaemonResponse::SyncDesktopSidebarOk { revision },
                        Ok(Err(rejection)) => DaemonResponse::Error {
                            code: Some(rejection.code().into()),
                            message: rejection.to_string(),
                            details: None,
                        },
                        Err(error) => daemon_error(error.to_string()),
                    }
                }
                Ok(DaemonRequest::RegisterWorkspace {
                    workspace_id,
                    repo_root,
                }) => {
                    if Box::pin(self.session_service.removal_pending(&workspace_id)).await {
                        DaemonResponse::Error {
                            message: "The earlier removal of this project is not finished".into(),
                            code: Some("MACHINE_SERVICE_UNAVAILABLE".into()),
                            details: Some(serde_json::json!({ "retryable": true })),
                        }
                    } else {
                        let service = Arc::clone(&self.session_service.workspace_service);
                        let registered = ferryx_foundation::blocking::run_blocking(move || service.register(&workspace_id, &repo_root)
                            .map_err(ferryx_foundation::ipc_error::IpcError::internal)).await;
                        match registered {
                            Ok(()) => DaemonResponse::RegisterWorkspaceOk,
                            Err(e) => daemon_error(e.to_string()),
                        }
                    }
                },
                Ok(DaemonRequest::UnregisterWorkspace { workspace_id }) => {
                    match self.handle_unregister_workspace(&workspace_id).await {
                        Ok(()) => DaemonResponse::UnregisterWorkspaceOk,
                        Err(e) => daemon_error(e),
                    }
                }
                Ok(DaemonRequest::CloseWorkspaceSessions { workspace_id }) => {
                    match self.handle_close_workspace_sessions(&workspace_id).await {
                        Ok(()) => DaemonResponse::CloseWorkspaceSessionsOk,
                        Err(message) => DaemonResponse::Error {
                            message,
                            code: Some(CLOSE_WORKSPACE_SESSIONS_FAILED.into()),
                            details: None,
                        },
                    }
                }
                // A long-poll holds no retirement guard (it parks up to 25 s) and asks the
                // service directly; a read takes the last committed snapshot.
                Ok(DaemonRequest::LayoutGet {
                    workspace_id,
                    worktree_key,
                    after_revision,
                    pending_leaves,
                    must_be_current,
                }) => match after_revision {
                    Some(after) => layout_answer(
                        Box::pin(self.session_service.await_layout(
                            &workspace_id,
                            worktree_key.as_deref(),
                            after,
                            &pending_leaves,
                            crate::daemon::session_service::LAYOUT_LONG_POLL_TIMEOUT,
                        ))
                        .await,
                    ),
                    None if must_be_current => layout_answer(
                        Box::pin(
                            self.session_service
                                .read_current_layout(&workspace_id, worktree_key.as_deref()),
                        )
                        .await,
                    ),
                    None => layout_answer(
                        Box::pin(
                            self.session_service
                                .read_layout(&workspace_id, worktree_key.as_deref()),
                        )
                        .await,
                    ),
                },
                Ok(DaemonRequest::LayoutPut {
                    workspace_id,
                    worktree_key,
                    base_revision,
                    tabs,
                }) => match Box::pin(self.session_service.write_layout(
                    &workspace_id,
                    worktree_key.as_deref(),
                    base_revision,
                    tabs,
                ))
                .await
                {
                    Ok(layout) => DaemonResponse::LayoutOk { layout },
                    Err(LayoutPutError::Conflict(layout)) => {
                        DaemonResponse::LayoutConflict { layout }
                    }
                    Err(LayoutPutError::Unavailable) => machine_service_unavailable(),
                },
                Ok(DaemonRequest::WorkspaceViewGet {
                    workspace_id,
                    after_revision,
                }) => {
                    let view = match after_revision {
                        Some(after) => {
                            self.session_service
                                .await_view(
                                    &workspace_id,
                                    after,
                                    crate::daemon::session_service::LAYOUT_LONG_POLL_TIMEOUT,
                                )
                                .await
                        }
                        None => self.session_service.read_view(&workspace_id).await,
                    };
                    match view {
                        Some(view) => DaemonResponse::WorkspaceViewOk { view },
                        None => machine_service_unavailable(),
                    }
                }
                Ok(DaemonRequest::WorkspaceViewPut {
                    workspace_id,
                    base_revision,
                    worktree_order,
                    read,
                }) => match self
                    .session_service
                    .write_view(&workspace_id, base_revision, worktree_order, read)
                    .await
                {
                    Ok(view) => DaemonResponse::WorkspaceViewOk { view },
                    Err(ViewPutError::Conflict(view)) => {
                        DaemonResponse::WorkspaceViewConflict { view }
                    }
                    Err(ViewPutError::Invalid) => DaemonResponse::Error {
                        message: "INVALID_REQUEST".into(),
                        code: Some("INVALID_REQUEST".into()),
                        details: None,
                    },
                    Err(ViewPutError::Unavailable) => machine_service_unavailable(),
                },
                Ok(DaemonRequest::Spawn {
                    client_request_id,
                    workspace_id,
                    worktree,
                    cwd,
                    cols,
                    rows,
                    shell,
                    startup,
                    local_split,
                    session_id: requested_session_id,
                }) => {
                    if let Some(envelope) = local_split {
                        if startup.as_ref().is_some_and(|startup| !matches!(startup, TerminalStartup::Shell { .. })) {
                            daemon_error("Local split does not accept agent startup")
                        } else {
                            // Box::pin keeps the spawn futures out of the request-loop frame: inline they are
                            // moved through its stack, which overflowed a 2 MiB Windows debug test thread.
                            match Box::pin(self.session_service.create_split(&client_request_id,
                                &workspace_id,
                                crate::daemon::session_service::SpawnOptions { worktree, cwd, cols, rows, shell },
                                startup, envelope, self.epoch)).await {
                                Ok(crate::daemon::protocol::SplitOperationResult::Created {
                                    session_id, daemon_epoch, session, ..
                                }) => DaemonResponse::SpawnOk { session_id, epoch: daemon_epoch, session: *session },
                                Ok(operation) => DaemonResponse::SpawnOperationOk { operation },
                                Err(error) => DaemonResponse::Error { message: error.message,
                                    code: Some(error.code.to_string()), details: error.details },
                            }
                        }
                    } else {
                    let spawn = Box::pin(self.session_service.handle_spawn_requested(
                        &client_request_id,
                        &workspace_id,
                        crate::daemon::session_service::SpawnOptions { worktree, cwd, cols, rows, shell },
                        startup,
                        requested_session_id,
                    ));
                    let res = if barred {
                        crate::daemon::session_service::VAULT_BARRED_CALLER.scope((), spawn).await
                    } else {
                        spawn.await
                    };
                    match res {
                        Ok(session_id) => match self.handle_describe_session(&session_id) {
                            DaemonResponse::DescribeSessionOk { session, .. } => {
                                DaemonResponse::SpawnOk {
                                    session_id,
                                    epoch: self.epoch,
                                    session,
                                }
                            }
                            DaemonResponse::Error { message, .. } => daemon_error(message),
                            _ => daemon_error("Failed to describe spawned session".to_string(),),
                        },
                        Err(SpawnError::AgentSessionConflict {
                            agent_type,
                            provider_key,
                            provider_id,
                            existing_session_id,
                        }) => DaemonResponse::AgentSessionConflict {
                            agent_type,
                            provider_key,
                            provider_id,
                            existing_session_id,
                        },
                        Err(error @ SpawnError::AgentSurvived { .. }) => {
                            let message = error.to_string();
                            let SpawnError::AgentSurvived { continued, existing_session_id, pid, command } = error else {
                                unreachable!("matched above")
                            };
                            let code = if continued {
                                "AGENT_CONTINUE_CONFLICT".to_string()
                            } else {
                                ferryx_foundation::ipc_error::IpcErrorCode::AgentSessionConflict.to_string()
                            };
                            DaemonResponse::Error {
                                message,
                                code: Some(code),
                                details: Some(serde_json::json!({
                                    "existingSessionId": existing_session_id,
                                    "survivorPid": pid,
                                    "survivorCommand": command,
                                })),
                            }
                        }
                        Err(SpawnError::InvalidAgentResume(message)) => {
                            DaemonResponse::AgentResumeInvalid { message }
                        }
                        Err(SpawnError::ContinueUnsupported) => DaemonResponse::Error {
                            message: crate::terminal::continue_startup::AGENT_CONTINUE_UNSUPPORTED.into(),
                            code: Some(crate::terminal::continue_startup::AGENT_CONTINUE_UNSUPPORTED.into()),
                            details: None,
                        },
                        Err(SpawnError::ContinueConflict { existing_session_id }) => DaemonResponse::Error {
                            message: crate::terminal::continue_startup::AGENT_CONTINUE_CONFLICT.into(),
                            code: Some(crate::terminal::continue_startup::AGENT_CONTINUE_CONFLICT.into()),
                            details: Some(serde_json::json!({ "existingSessionId": existing_session_id })),
                        },
                        Err(SpawnError::Structured(error)) => DaemonResponse::Error {
                            message: error.message,
                            code: Some(error.code.to_string()),
                            details: error.details,
                        },
                        Err(e) => daemon_error(e.to_string(),),
                    }
                    }
                }
                Ok(DaemonRequest::SpawnOperationStatus { client_request_id, origin_epoch, expires_at_unix_ms }) => {
                    match self.session_service.split_status(&client_request_id, origin_epoch, self.epoch, expires_at_unix_ms).await {
                        Ok(operation) => DaemonResponse::SpawnOperationOk { operation },
                        Err(error) => daemon_error(error.message),
                    }
                }
                Ok(DaemonRequest::CancelSpawnOperation { client_request_id, origin_epoch, expires_at_unix_ms: _ }) => {
                    match tokio::time::timeout(Duration::from_millis(2500),
                        self.session_service.cancel_split(&client_request_id, origin_epoch, self.epoch)).await {
                        Ok(Ok(operation)) => DaemonResponse::SpawnOperationOk { operation },
                        Ok(Err(error)) => daemon_error(error.message),
                        Err(_) => DaemonResponse::SpawnOperationOk { operation:
                            crate::daemon::protocol::SplitOperationResult::Unknown {
                                reason: crate::daemon::protocol::SplitUnknownReason::PublicationUncertain,
                            } },
                    }
                }
                Ok(DaemonRequest::DetectManualSsh { session_id }) => {
                    if let Some(session) = self.terminal_service.get_session(&session_id) {
                        let detected = ferryx_foundation::blocking::run_blocking(move || {
                            Ok(crate::terminal::manual_ssh::detect(&session))
                        })
                        .await;
                        match detected {
                            Ok(Ok(ssh)) => DaemonResponse::ManualSshOk { ssh },
                            Ok(Err(error)) => DaemonResponse::Error {
                                message: error.message(),
                                code: Some(error.code().to_string()),
                                details: None,
                            },
                            Err(error) => DaemonResponse::Error {
                                message: error.message,
                                code: Some(crate::terminal::manual_ssh::CODE_IO.to_string()),
                                details: None,
                            },
                        }
                    } else if self.session_router.is_local_session(&session_id) {
                        // Remote/paired sessions have registered upload routes of their own.
                        DaemonResponse::Error {
                            message: "Session is not a local terminal".into(),
                            code: Some(crate::terminal::manual_ssh::CODE_UNSUPPORTED.into()),
                            details: None,
                        }
                    } else if let Some(peer) = self.session_router.find_legacy_peer_for_session(&session_id) {
                        match peer.send_request(&DaemonRequest::DetectManualSsh { session_id: session_id.clone() }).await {
                            Ok(response) => response,
                            Err(error) => daemon_error(format!("Legacy peer manual SSH detection failed: {error}")),
                        }
                    } else {
                        daemon_session_not_found(&session_id, "daemon_detect_manual_ssh")
                    }
                }
                Ok(DaemonRequest::DescribeSession { session_id }) => {
                    self.describe_session_identity(&session_id).await
                }
                Ok(DaemonRequest::DiscoverAgentSession {
                    session_id,
                    agent_type,
                }) => {
                    if self.session_router.is_local_session(&session_id) {
                        // Prefer a conversation this daemon already learned for the same agent
                        // family before walking the process table; if none is stored yet, fall
                        // back to launch-argv discovery so a resumed idle pane is still
                        // recoverable without binding a CWD-guessed conversation from another pane.
                        let existing_learned = self
                            .agent_states
                            .current(&session_id)
                            .filter(|state| {
                                state.origin != crate::daemon::protocol::AgentStateOrigin::ProcessReleased
                                    && state.agent.as_deref().is_none_or(|known| {
                                        crate::terminal::foreground::same_agent_family(known, &agent_type)
                                    })
                            })
                            .and_then(|state| state.provider_session.map(|p| p.id));
                        let existing_launch = self
                            .agent_states
                            .retained_state(&session_id)
                            .filter(|state| {
                                state.origin != crate::daemon::protocol::AgentStateOrigin::ProcessReleased
                                    && state.agent.as_deref().is_none_or(|known| {
                                        crate::terminal::foreground::same_agent_family(known, &agent_type)
                                    })
                            })
                            .and_then(|_| self.agent_states.launch_argv_session(&session_id))
                            .map(|p| p.id);
                        let maybe_pid = self
                            .terminal_service
                            .get_session(&session_id)
                            .and_then(|session| session.pid());
                        let provider_session_id = match maybe_pid {
                            Some(pid) => {
                                let agent_type = agent_type.clone();
                                let allow_fallback = existing_learned.is_none();
                                ferryx_foundation::task::spawn_blocking(move || {
                                    let (id, source) =
                                        ferryx_scope::agent_discovery::discover_agent_session(pid, &agent_type)?;
                                    binding_discovery(&agent_type, id.clone(), source).or_else(|| {
                                        if !allow_fallback
                                            || source
                                                == ferryx_scope::agent_discovery::DiscoverySource::CwdFallback
                                        {
                                            return None;
                                        }
                                        Some(id)
                                    })
                                })
                                .await
                                .ok()
                                .flatten()
                                .or(existing_learned)
                                .or(existing_launch)
                            }
                            None => existing_learned.or(existing_launch),
                        };
                        if let Some(id) = provider_session_id.as_deref() {
                            self.remote_state
                                .agent_events
                                .set_provider_session_id(&session_id, Some(id));
                        }
                        DaemonResponse::DiscoverAgentSessionOk {
                            provider_session_id,
                        }
                    } else if let Some(peer) = self.session_router.find_legacy_peer_for_session(&session_id) {
                        match peer.discover_agent_session(&session_id, &agent_type).await {
                            Ok(provider_session_id) => DaemonResponse::DiscoverAgentSessionOk { provider_session_id },
                            Err(message) => daemon_error(message),
                        }
                    } else {
                        daemon_session_not_found(&session_id, "daemon_discover_agent")
                    }
                }
                Ok(DaemonRequest::AcknowledgeAgentOutcome { session_id, expected_episode }) => {
                    match crate::remote::server::agent_control_service::acknowledge_outcome_episode(
                        &self.remote_state, &session_id, expected_episode.as_deref(),
                    ).await {
                        Ok(matched) => {
                            if matched {
                                let canonical_ref =
                                    crate::remote::server::agent_control_service::canonical_ack_session_ref(
                                        &self.remote_state,
                                        &session_id,
                                    );
                                let _ = self.remote_state.acknowledge_push(&canonical_ref).await;
                            }
                            DaemonResponse::AcknowledgeAgentOutcomeOk
                        }
                        Err(crate::remote::backend::OutcomeAckError::UnknownSession) => {
                            daemon_session_not_found(&session_id, "daemon_acknowledge_outcome")
                        }
                        Err(error) => DaemonResponse::Error {
                            message: error.to_string(), code: Some(error.code().to_string()), details: None,
                        },
                    }
                }
                Ok(DaemonRequest::ResetAgentState { session_id }) => {
                    match self.session_service.reset_agent_state(&session_id).await {
                        Ok(reset) => {
                            crate::remote::workspace_api::worktrees::finish_agent_state_reset(&self.remote_state, &session_id, reset);
                            DaemonResponse::ResetAgentStateOk
                        }
                        Err(message) => daemon_error(message),
                    }
                }
                Ok(DaemonRequest::InputOwnershipStatus { session_id }) => {
                    let holder = crate::daemon::input_fencing::input_fence()
                        .lock()
                        .holder(&session_id)
                        .map(|h| crate::daemon::input_fencing::input_held_details(&h));
                    DaemonResponse::InputOwnershipOk { session_id, holder }
                }
                Ok(DaemonRequest::InputOwnershipTakeover { session_id }) => {
                    let device = Self::input_device_for(origin);
                    let previous = crate::daemon::input_fencing::input_fence()
                        .lock()
                        .takeover(&session_id, &device)
                        .map(|h| crate::daemon::input_fencing::input_held_details(&h));
                    let holder = Some(serde_json::json!({
                        "device": device.label(),
                        "kind": device.kind(),
                        "previous": previous,
                    }));
                    // A paired pane is typed on its host, whose own fence must move too.
                    let host = match self.serves_paired_here(&session_id) {
                        true => match self.terminal_service.paired().take_input(&session_id) {
                            Ok(operation) => operation.await.map_err(|error| error.to_string()),
                            Err(error) => Err(error.to_string()),
                        },
                        false => Ok(()),
                    };
                    match host {
                        Ok(()) => DaemonResponse::InputOwnershipOk { session_id, holder },
                        Err(error) => daemon_error(error),
                    }
                }
                Ok(DaemonRequest::Write {
                    session_id,
                    data,
                    expected_conversation_id,
                }) if self.serves_paired_here(&session_id) => {
                    if let Err(err) =
                        crate::remote::server::agent_control_service::enforce_conversation_guard(
                            &self.remote_state,
                            &session_id,
                            expected_conversation_id.as_deref(),
                        )
                    {
                        crate::remote::server::agent_control_service::error_response(err)
                    } else if let Some(refusal) = self.input_fence_refusal(
                        &session_id,
                        origin,
                        crate::daemon::input_fencing::classify_input(&data),
                    ) {
                        refusal
                    } else {
                        crate::remote::server::agent_control_service::note_raw_write(&self.remote_state.agent_events, &session_id, &data);
                        // The draft tracker reads the exact bytes once they went through.
                        let observed = data.clone();
                        let typed = crate::hub_runtime::panel_autonomy::typed_answer_of(&session_id, &data);
                        match self.terminal_service.write_input_operation(&session_id, 0, data) {
                            Ok(pending) => match pending.await {
                                Ok(()) => {
                                    crate::remote::server::agent_control_service::note_human_keystrokes_bytes(&session_id, &observed);
                                    if let Some(answer) = typed {
                                        ferryx_foundation::task::spawn(answer.recorded());
                                    }
                                    DaemonResponse::WriteOk
                                }
                                Err(e) => daemon_error(e.to_string()),
                            },
                            Err(e) => daemon_error(e.to_string()),
                        }
                    }
                }
                Ok(DaemonRequest::Resize { session_id, cols, rows }) if self.serves_paired_here(&session_id) => {
                    // Recorded like every other desktop resize: it is the size a replacement proxy
                    // re-asserts and the baseline a departing phone restores this pane to.
                    self.record_desktop_geometry(&session_id, cols, rows);
                    match self.terminal_service.resize_operation(&session_id, 0, cols, rows) {
                        Ok(pending) => match pending.await {
                            Ok(()) => DaemonResponse::ResizeOk,
                            Err(e) => daemon_error(e.to_string()),
                        },
                        Err(e) => daemon_error(e.to_string()),
                    }
                }
                Ok(DaemonRequest::Write {
                    session_id,
                    data,
                    expected_conversation_id,
                }) => {
                    if let Err(err) =
                        crate::remote::server::agent_control_service::enforce_conversation_guard(
                            &self.remote_state,
                            &session_id,
                            expected_conversation_id.as_deref(),
                        )
                    {
                        crate::remote::server::agent_control_service::error_response(err)
                    } else if let Some(refusal) = self.input_fence_refusal(
                        &session_id,
                        origin,
                        crate::daemon::input_fencing::classify_input(&data),
                    ) {
                        refusal
                    } else {
                        crate::remote::server::agent_control_service::note_raw_write(&self.remote_state.agent_events, &session_id, &data);
                        // The draft tracker reads the exact bytes once they went through.
                        let observed = data.clone();
                        // The owner's digit on a tracked prompt is learned once it went through.
                        let typed = crate::hub_runtime::panel_autonomy::typed_answer_of(&session_id, &data);
                        #[cfg(feature = "local-split-qa")]
                        let tok = crate::daemon::qa_producers::record_daemon_mutation_ingress(&session_id, "write", &data);
                        if self.session_router.is_local_session(&session_id) {
                            self.take_desktop_size(&session_id, &data).await;
                            match self.write_session_input(&session_id, data).await {
                                Ok(()) => {
                                    #[cfg(feature = "local-split-qa")]
                                    crate::daemon::qa_producers::record_daemon_mutation_delivery(&session_id, "write", &tok);
                                    crate::remote::server::agent_control_service::note_human_keystrokes_bytes(&session_id, &observed);
                                    if let Some(answer) = typed {
                                        ferryx_foundation::task::spawn(answer.recorded());
                                    }
                                    DaemonResponse::WriteOk
                                }
                                Err(e) => DaemonResponse::Error {
                                    message: e.message,
                                    code: Some(e.code.to_string()),
                                    details: e.details,
                                },
                            }
                        } else if let Some(peer) = self.session_router.find_legacy_peer_for_session(&session_id) {
                            match peer.write_input(&session_id, &data).await {
                                Ok(()) => {
                                    #[cfg(feature = "local-split-qa")]
                                    crate::daemon::qa_producers::record_daemon_mutation_delivery(&session_id, "write", &tok);
                                    crate::remote::server::agent_control_service::note_human_keystrokes_bytes(&session_id, &observed);
                                    if let Some(answer) = typed {
                                        ferryx_foundation::task::spawn(answer.recorded());
                                    }
                                    DaemonResponse::WriteOk
                                }
                                Err(message) => daemon_error(message),
                            }
                        } else {
                            daemon_session_not_found(&session_id, "daemon_write")
                        }
                    }
                }
                Ok(DaemonRequest::BeginPaste { session_id }) => {
                    match self.terminal_service.begin_paste(&session_id) {
                        Ok(paste_id) => DaemonResponse::BeginPasteOk { paste_id },
                        Err(error) => {
                            let error = ferryx_foundation::ipc_error::IpcError::from(error);
                            DaemonResponse::Error { message: error.message, code: Some(error.code.to_string()), details: error.details }
                        }
                    }
                }
                Ok(DaemonRequest::PasteWrite { session_id, paste_id, data, final_chunk }) => {
                    crate::remote::server::agent_control_service::note_raw_write(&self.remote_state.agent_events, &session_id, b"");
                    // The draft tracker reads the exact bytes once they went through.
                    let observed = data.clone();
                    let served_here = self.serves_paired_here(&session_id);
                    // A paste is typing: the fence refuses a non-holder's chunk before any byte
                    // of it is written, so a paste never interleaves with the holder's input.
                    if let Some(refusal) = self.input_fence_refusal(
                        &session_id,
                        origin,
                        crate::daemon::input_fencing::InputKind::Typing,
                    ) {
                        refusal
                    } else if served_here || self.session_router.is_local_session(&session_id) {
                        let result = if served_here {
                            self.terminal_service
                                .write_paste_chunk(&session_id, 0, &paste_id, data, final_chunk)
                                .await
                                .map_err(ferryx_foundation::ipc_error::IpcError::from)
                        } else {
                            self.take_desktop_size(&session_id, &data).await;
                            self.write_session_paste_chunk(&session_id, &paste_id, data, final_chunk).await
                        };
                        match result {
                            Ok(()) => {
                                crate::remote::server::agent_control_service::note_human_keystrokes_bytes(&session_id, &observed);
                                DaemonResponse::WriteOk
                            }
                            Err(e) => DaemonResponse::Error {
                                message: e.message,
                                code: Some(e.code.to_string()),
                                details: e.details,
                            },
                        }
                    } else if let Some(peer) = self.session_router.find_legacy_peer_for_session(&session_id) {
                        // A legacy peer predates paste identity: the chunk is ordinary input there.
                        match peer.write_input(&session_id, &data).await {
                            Ok(()) => DaemonResponse::WriteOk,
                            Err(message) => daemon_error(message),
                        }
                    } else {
                        daemon_session_not_found(&session_id, "daemon_paste_write")
                    }
                }
                Ok(DaemonRequest::CancelPaste { session_id, paste_id }) => {
                    let outcome = self.terminal_service.cancel_paste(&session_id, &paste_id).await;
                    DaemonResponse::CancelPasteOk {
                        found: outcome.found,
                        bytes_written: outcome.bytes_written,
                        settled: outcome.settled,
                    }
                }
                Ok(DaemonRequest::Resize {
                    session_id,
                    cols,
                    rows,
                }) => {
                    self.record_desktop_geometry(&session_id, cols, rows);
                    #[cfg(feature = "local-split-qa")]
                    let tok = crate::daemon::qa_producers::record_daemon_mutation_ingress(&session_id, "resize", format!("{cols}x{rows}").as_bytes());
                    if self.session_router.is_local_session(&session_id) && !self.desktop_drives_size(&session_id) {
                        // A paired remote typed last and owns the size; the desktop size is kept
                        // and comes back when the desktop types or the remote leaves.
                        DaemonResponse::ResizeOk
                    } else if self.session_router.is_local_session(&session_id) {
                        match self.resize_session(&session_id, cols, rows).await {
                            Ok(()) => {
                                #[cfg(feature = "local-split-qa")]
                                crate::daemon::qa_producers::record_daemon_mutation_delivery(&session_id, "resize", &tok);
                                DaemonResponse::ResizeOk
                            }
                            Err(e) => daemon_error(e.to_string(),),
                        }
                    } else if let Some(peer) = self.session_router.find_legacy_peer_for_session(&session_id) {
                        match peer.resize(&session_id, cols, rows).await {
                            Ok(()) => {
                                #[cfg(feature = "local-split-qa")]
                                crate::daemon::qa_producers::record_daemon_mutation_delivery(&session_id, "resize", &tok);
                                DaemonResponse::ResizeOk
                            }
                            Err(message) => daemon_error(message),
                        }
                    } else {
                        daemon_session_not_found(&session_id, "daemon_resize")
                    }
                }
                Ok(DaemonRequest::Signal { session_id, signal }) => {
                    // An interrupt (Ctrl-C) is typing: the input fence refuses a non-holder's
                    // signal so it never reaches the program.
                    if let Some(refusal) = self.input_fence_refusal(
                        &session_id,
                        origin,
                        crate::daemon::input_fencing::InputKind::Typing,
                    ) {
                        refusal
                    } else if self.session_router.is_local_session(&session_id) {
                        match self.terminal_service.signal(&session_id, signal) {
                            Ok(()) => DaemonResponse::SignalOk,
                            Err(e) => daemon_error(e.to_string(),),
                        }
                    } else if let Some(peer) = self.session_router.find_legacy_peer_for_session(&session_id) {
                        match peer.signal(&session_id, signal).await {
                            Ok(()) => DaemonResponse::SignalOk,
                            Err(message) => daemon_error(message),
                        }
                    } else {
                        daemon_session_not_found(&session_id, "daemon_signal")
                    }
                }
                Ok(DaemonRequest::Close {
                    session_id,
                    purpose,
                    remove_panes,
                }) => {
                    // A replaced id closes the pane that stands for it now.
                    let requested = session_id;
                    let session_id = self.session_service.close_pane_id(&requested).await;
                    self.stream_attachments.clear_session(&session_id);
                    #[cfg(feature = "local-split-qa")]
                    let tok = crate::daemon::qa_producers::record_daemon_mutation_ingress(&session_id, "close", b"close");
                    let pending = self.session_service.close_pending_pane(&session_id).await;
                    let response = if let Some(closed) = pending {
                        match closed {
                            Ok(()) => DaemonResponse::CloseOk,
                            Err(code) => daemon_error(format!("REMOTE_CLOSE_FAILED: {code}")),
                        }
                    } else if self.session_router.is_local_session(&session_id) {
                        match self.session_service.close_for(&session_id, purpose, remove_panes).await {
                            Ok(()) => {
                                #[cfg(feature = "local-split-qa")]
                                crate::daemon::qa_producers::record_daemon_mutation_delivery(&session_id, "close", &tok);
                                DaemonResponse::CloseOk
                            }
                            // A user close of a pane with no process is still recorded, so
                            // its leaves can go.
                            Err(crate::terminal::PtyError::SessionNotFound(_)) if remove_panes => {
                                match self.session_service.close_absent_pane(&session_id, remove_panes).await {
                                    Ok(()) => DaemonResponse::CloseOk,
                                    Err(error) => daemon_error(error),
                                }
                            }
                            Err(crate::terminal::PtyError::SessionNotFound(_)) => daemon_session_not_found(&session_id, "daemon_close"),
                            Err(e) => daemon_error(e),
                        }
                    } else if let Some(peer) = self.session_router.find_legacy_peer_for_session(&session_id) {
                        let records = &self.session_service.pane_records;
                        let id = session_id.clone();
                        let close = async move { peer.close(&id).await };
                        match records
                            .closing(&session_id, close, |closed| closed.is_err())
                            .await
                        {
                            Ok(closed) => {
                                match closed {
                                    Ok(()) => {
                                        #[cfg(feature = "local-split-qa")]
                                        crate::daemon::qa_producers::record_daemon_mutation_delivery(&session_id, "close", &tok);
                                        self.agent_states.remove(&session_id);
                                        DaemonResponse::CloseOk
                                    }
                                    Err(message) => daemon_error(message),
                                }
                            }
                            Err(error) => daemon_error(format!("PANE_CLOSE_NOT_SAVED: {error}")),
                        }
                    } else {
                        // Idempotent close: closing an already closed or non-existent session is a
                        // success. A pane with no process still has its close recorded.
                        match self.session_service.close_absent_pane(&session_id, remove_panes).await {
                            Ok(()) => {
                                #[cfg(feature = "local-split-qa")]
                                crate::daemon::qa_producers::record_daemon_mutation_delivery(&session_id, "close", &tok);
                                DaemonResponse::CloseOk
                            }
                            Err(error) => daemon_error(error),
                        }
                    };
                    // A paired session's leaves stay stored until its owner answers.
                    if remove_panes
                        && matches!(response, DaemonResponse::CloseOk)
                        && !crate::terminal::paired_runtime::Runtime::owns(&session_id)
                    {
                        self.session_service
                            .remove_panes_of(vec![requested, session_id])
                            .await;
                    }
                    response
                }
                Ok(DaemonRequest::Hibernate { session_id }) => {
                    if self.session_router.is_local_session(&session_id) {
                        match self.handle_hibernate(&session_id).await {
                            Ok(()) => DaemonResponse::HibernateOk,
                            Err(e) => daemon_error(e.to_string(),),
                        }
                    } else {
                        // Idempotent hibernate: a process that is already absent needs no work.
                        DaemonResponse::HibernateOk
                    }
                }
                Ok(DaemonRequest::Suspend { session_id }) => {
                    if self.session_router.is_local_session(&session_id) {
                        match self.handle_suspend(&session_id).await {
                            Ok(()) => DaemonResponse::SuspendOk,
                            Err(e) => daemon_error(e.to_string(),),
                        }
                    } else if self.session_router.find_legacy_peer_for_session(&session_id).is_some() {
                        daemon_error("Session suspend is not supported for peer sessions".to_string(),)
                    } else {
                        daemon_session_not_found(&session_id, "daemon_suspend")
                    }
                }
                Ok(DaemonRequest::Resume { session_id }) => {
                    if self.session_router.is_local_session(&session_id) {
                        match self.handle_resume(&session_id).await {
                            Ok(()) => DaemonResponse::ResumeOk,
                            Err(e) => daemon_error(e.to_string(),),
                        }
                    } else if self.session_router.find_legacy_peer_for_session(&session_id).is_some() {
                        daemon_error("Session resume is not supported for peer sessions".to_string(),)
                    } else {
                        daemon_session_not_found(&session_id, "daemon_resume")
                    }
                }
                Ok(DaemonRequest::ListSessions) => {
                    let mut sessions = self.session_router.list_sessions().await;
                    self.session_service.hide_closing_sessions(&mut sessions).await;
                    DaemonResponse::ListSessionsOk {
                        epoch: self.epoch,
                        sessions,
                    }
                }
                Ok(DaemonRequest::ListSessionSummaries) => {
                    use futures_util::stream::{self, StreamExt};
                    // Until the earlier panes have been looked at, an absent one proves nothing. Read
                    // before the rows: a plan that ends meanwhile adds panes these rows lack.
                    let unplanned = self.session_service.recovery_unplanned();
                    let mut listed = self.session_router.list_sessions().await;
                    self.session_service.hide_closing_sessions(&mut listed).await;
                    // The supervisor's panes are in no listing a person reads (`shown_to_people`).
                    listed.retain(|session_id| self.session_service.shown_to_people(session_id));
                    // A session that cannot be described is named, not dropped.
                    let described: Vec<_> = stream::iter(listed)
                        .map(|session_id| async move {
                            if self.handover_manager.session_not_owned(&session_id) {
                                return Err(session_id);
                            }
                            let legacy_guard = if self.session_router.find_legacy_peer_for_session(&session_id).is_some() {
                                Some(self.session_router.recovery_lock.lock().await)
                            } else { None };
                            let recovery = if legacy_guard.is_some() {
                                self.session_service.recover_retained_session_locked(&session_id, &self.paired_hosts).await
                            } else {
                                self.session_service.recover_retained_session(&session_id, &self.paired_hosts).await
                            };
                            if recovery.is_err() { return Err(session_id); }
                            match self.describe_session_identity(&session_id).await {
                                DaemonResponse::DescribeSessionOk { session, daemon_epoch } => {
                                    Ok(crate::daemon::protocol::SessionSummaryEntry {
                                        session_id,
                                        cwd: session.cwd,
                                        running: session.running,
                                        daemon_epoch,
                                        incarnation: session.incarnation,
                                        target_epoch: session.target_epoch,
                                        continuity: session.continuity,
                                    })
                                }
                                _ => Err(session_id),
                            }
                        })
                        .buffered(8)
                        .collect()
                        .await;
                    let mut sessions = Vec::with_capacity(described.len());
                    let mut skipped = Vec::new();
                    for answer in described {
                        match answer {
                            Ok(entry) => sessions.push(entry),
                            Err(session_id) => skipped.push(session_id),
                        }
                    }
                    // Panes without a process are still panes of this daemon.
                    for session_id in self.session_service.processless_ids() {
                        if sessions.iter().any(|entry| entry.session_id == session_id)
                            || !self.session_service.shown_to_people(&session_id)
                        {
                            continue;
                        }
                        if let Some(DaemonResponse::DescribeSessionOk { session, daemon_epoch }) = self
                            .session_service
                            .describe_processless(&session_id, self.epoch)
                        {
                            sessions.push(crate::daemon::protocol::SessionSummaryEntry {
                                session_id,
                                cwd: session.cwd,
                                running: false,
                                daemon_epoch,
                                incarnation: None,
                                target_epoch: None,
                                continuity: session.continuity,
                            });
                        }
                    }
                    skipped.retain(|id| !sessions.iter().any(|entry| &entry.session_id == id));
                    let completeness = if skipped.is_empty() && !unplanned {
                        crate::remote::machine_protocol::Completeness::Complete
                    } else {
                        crate::remote::machine_protocol::Completeness::Partial
                    };
                    DaemonResponse::ListSessionSummariesOk { epoch: self.epoch, completeness, sessions }
                }
                Ok(DaemonRequest::DescribeLiveSessions) => {
                    let service = Arc::clone(&self.terminal_service);
                    match ferryx_foundation::blocking::run_blocking(move || {
                        Ok::<_, ferryx_foundation::ipc_error::IpcError>(service.describe_live_sessions())
                    })
                    .await
                    {
                        Ok(sessions) => DaemonResponse::DescribeLiveSessionsOk { epoch: self.epoch, sessions },
                        Err(e) => daemon_error(e.to_string()),
                    }
                }
                Ok(DaemonRequest::Attach {
                    session_id,
                    after_sequence,
                    control_only,
                    binary_output,
                    handles_vt_queries,
                    history_as_segments,
                }) => {
                    // Correct a retained identity the pane's process contradicts before the
                    // subscriber's snapshot is taken, so a reloaded `mhc` pane is labelled correctly
                    // on its first event instead of after the probe converges. Only the `omo`/`maho`
                    // pair is ever corrected, and the CAS makes a no-op of a correct identity. The
                    // subscription captures its snapshot at subscribe time, so this must finish
                    // first - it is awaited only when there is something to reconcile.
                    let needs_reconcile = self.agent_states.current(&session_id).is_some_and(|state| {
                        matches!(state.agent.as_deref(), Some("omo" | "maho"))
                    });
                    if needs_reconcile {
                        self.reconcile_retained_identity(&session_id).await;
                    }
                    let agent_subscription = self.agent_states.subscribe(&session_id);
                    if let Err(error) = self.validate_session_ssh_target(&session_id).await {
                        daemon_error(error.to_string())
                    } else if self.session_router.is_local_session(&session_id) {
                        let is_remote = self.terminal_service.remote().contains(&session_id);
                        let exit_status = self.terminal_service.output_hub().exit_status(&session_id);
                        match self
                            .terminal_service
                            .attach_remote_with_sequence_ranges_for_owner(
                                &session_id,
                                if is_remote { None } else { after_sequence },
                                handles_vt_queries && !control_only,
                            )
                        {
                            Ok((mut attachment, history_ranges, remote_generation, query_ownership)) => {
                                // A remote session always replays its whole retained history, so a
                                // caller that asked for a delta is told it got a full replay. A caller
                                // that asked for the full history got exactly that: it is marked
                                // gapped only when the history really lost output, or every reader
                                // behind a peer daemon would see a remote screen as never whole.
                                if is_remote
                                    && (after_sequence.is_some() || attachment.snapshot.history_incomplete)
                                {
                                    attachment.snapshot.gap = Some(crate::terminal::output_hub::ReplayGap {
                                        requested_after_sequence: after_sequence.unwrap_or(0),
                                        available_from_sequence: attachment.snapshot.history_start_sequence.unwrap_or(1),
                                    });
                                }
                                let (pty_cols, pty_rows) = match self
                                    .terminal_service
                                    .get_session(&session_id)
                                    .map(|s| s.get_size())
                                    .or_else(|| self.terminal_service.remote().details(&session_id).map(|d| (d.descriptor.cols, d.descriptor.rows)))
                                {
                                    Some((cols, rows)) => (Some(cols), Some(rows)),
                                    // A keeper-owned session has no master here, so its size is the
                                    // one the keeper recorded for the child. Reporting nothing would
                                    // make this answer disagree with `describeSession` for the same
                                    // session, which now reports the keeper's geometry.
                                    None => {
                                        let keeper_geometry = if self.terminal_service.keeper_serves(&session_id) {
                                            let service = Arc::clone(&self.terminal_service);
                                            let lookup = session_id.clone();
                                            ferryx_foundation::blocking::run_blocking(move || {
                                                Ok::<_, ferryx_foundation::ipc_error::IpcError>(service.keeper_geometry(&lookup))
                                            })
                                            .await
                                            .ok()
                                            .flatten()
                                        } else {
                                            None
                                        };
                                        match keeper_geometry {
                                            Some((cols, rows)) => (Some(cols), Some(rows)),
                                            None => (None, None),
                                        }
                                    }
                                };
                                let hub = Arc::clone(self.terminal_service.output_hub());
                                let history_flat = Bytes::from(std::mem::take(&mut attachment.snapshot.history));
                                let history_segments = history_ranges
                                    .iter()
                                    .map(|r| HistorySegmentWire {
                                        cols: r.cols,
                                        rows: r.rows,
                                        bytes: history_flat.slice(r.start..r.end),
                                    })
                                    .collect();
                                // A client that asked for the history once gets it as the segments
                                // alone, provided they carry every byte of it.
                                let history = if history_as_segments && ranges_tile(&history_ranges, history_flat.len()) {
                                    Bytes::new()
                                } else {
                                    history_flat
                                };
                                let resp = DaemonResponse::AttachOk {
                                    epoch: self.epoch,
                                    session_id: session_id.clone(),
                                    start_sequence: attachment.snapshot.history_start_sequence,
                                    end_sequence: attachment.snapshot.history_end_sequence,
                                    gap: attachment.snapshot.gap,
                                    history,
                                    pty_cols,
                                    pty_rows,
                                    history_segments,
                                    remote_generation,
                                    binary_output,
                                    vt_query_ownership: query_ownership.ownership,
                                };
                                // Counted before the answer is written, so a client that has its attach
                                // answer already sees this stream in `DescribeSession`.
                                let _attachment_guard = self.stream_attachments.track(self, &session_id, control_only);
                                let _query_owner_guard = query_ownership._guard;
                                let mut resp_json = serde_json::to_string(&resp).unwrap();
                                resp_json.push('\n');
                                let _ = write_half.write_all(resp_json.as_bytes()).await;
                                let _ = write_half.flush().await;

                                // The attach answer above carries whatever identity the hub held a
                                // moment ago; a report can land between that read and this point. This
                                // second pass is a no-op when the first one already won, and the pump
                                // blocks for the life of the stream, so it runs on its own task.
                                let reconcile = Arc::clone(self);
                                let reconcile_id = session_id.clone();
                                ferryx_foundation::task::spawn(async move {
                                    reconcile
                                        .reconcile_retained_identity(&reconcile_id)
                                        .await;
                                });

                                self.pump_session_stream(
                                    SequencedStream { session_id, rx: attachment.receiver, hub },
                                    write_half,
                                    Some(agent_subscription),
                                    Some(&mut reader),
                                    exit_status,
                                    StreamMode { control_only, binary_output, history_as_segments },
                                )
                                .await;
                                return;
                            }
                            Err(crate::terminal::PtyError::SessionNotFound(_)) => daemon_session_not_found(&session_id, "daemon_attach"),
                            Err(e) => daemon_error(e),
                        }
                    } else if let Some(peer) = self.session_router.find_legacy_peer_for_session(&session_id) {
                        if let Err(e) = peer.attach_and_stream(
                            &session_id,
                            after_sequence,
                            &mut write_half,
                            &mut reader,
                            agent_subscription,
                            Arc::clone(&self.agent_states),
                        ).await {
                            daemon_error(e)
                        } else {
                            return;
                        }
                    } else {
                        self.session_service.name_replacement(
                            daemon_session_not_found(&session_id, "daemon_attach"),
                            &session_id,
                        )
                    }
                }
                Ok(DaemonRequest::SaveSession { session }) => {
                    let res = ferryx_foundation::blocking::run_blocking(move || save_session_to_path(&get_default_session_path(), &session)).await;
                    match res {
                        Ok(()) => DaemonResponse::SaveSessionOk,
                        Err(e) => daemon_error(e.to_string()),
                    }
                }
                Ok(DaemonRequest::LoadSession) => {
                    match ferryx_foundation::blocking::run_blocking(move || load_session_from_path(&get_default_session_path())).await {
                        Ok(session) => DaemonResponse::LoadSessionOk { session },
                        Err(e) => daemon_error(e.to_string()),
                    }
                }
                Ok(DaemonRequest::ClearSession) => {
                    match ferryx_foundation::blocking::run_blocking(move || clear_session_from_path(&get_default_session_path())).await {
                        Ok(()) => DaemonResponse::ClearSessionOk,
                        Err(e) => daemon_error(e.to_string()),
                    }
                }
                Ok(DaemonRequest::RemoteGetStatus) => {
                    let config = self.remote_state.config.read().clone();
                    let is_running = *self.remote_state.is_running.read();
                    let bound_address = self.remote_state.bound_address.read().clone();
                    let identity = crate::remote::auth::canonical_identity_dir()
                        .ok()
                        .and_then(|dir| crate::remote::auth::load_or_generate_machine_identity(&dir).ok());
                    let machine_id = identity.map(|id| id.machine_id);
                    let (relay_connected, control_channel_connected, relay_health) = {
                        let relay_client = self.remote_state.relay_client.read();
                        let (connected, control) = crate::remote::relay_client::relay_connection_flags(relay_client.as_ref());
                        let health = relay_client.as_ref().map(|client| client.control_health()).unwrap_or_default();
                        (connected, control, health)
                    };
                    let (gate_status, gate_reason) = {
                        let handle_guard = self.remote_server_handle.lock();
                        if let Some(h) = handle_guard.as_ref() {
                            let gs = h.gate_status();
                            let reason = match &gs {
                                crate::remote::server::DirectGatewayGateStatus::InsecureLanGated { reason, .. } => Some(reason.clone()),
                                _ => None,
                            };
                            (Some(gs), reason)
                        } else {
                            (None, None)
                        }
                    };
                    DaemonResponse::RemoteStatusOk {
                        status: DaemonRemoteStatus {
                            mode: config.mode,
                            port: config.port,
                            allow_control: config.allow_control,
                            is_running,
                            bound_address,
                            relay_url: config.relay_url,
                            machine_id,
                            relay_connected,
                            relay_health,
                            control_channel_connected,
                            gate_status,
                            gate_reason,
                            insecure_modes: ferryx_foundation::blocking::run_blocking(|| {
                                Ok(crate::remote::security_settings::active_insecure_modes())
                            })
                            .await
                            .unwrap_or_default(),
                            token_configured: crate::remote::server::machine_token_configured(),
                        },
                    }
                }
                Ok(DaemonRequest::RemoteConfigure { config }) => {
                    match self.handle_remote_configure(config).await {
                        Ok(()) => DaemonResponse::RemoteConfigureOk,
                        Err(e) => daemon_error(e),
                    }
                }
                Ok(DaemonRequest::PairedTerminalReattach { descriptor, workspace_id }) => {
                    // A replacement proxy re-asserts the size this desktop last gave the pane.
                    let geometry = crate::remote::machine_protocol::proxy_backend_id(&descriptor.host_id, &descriptor.target)
                        .ok()
                        .and_then(|id| self.desktop_geometry(&id));
                    let result = self.terminal_service.paired().get_or_rearm(
                        descriptor, self.terminal_service.output_hub().clone(), self.paired_hosts.clone(), geometry,
                    );
                    let recorded = match (&result, workspace_id) {
                        (Ok((session_id, _)), Some(workspace_id)) if crate::ssh::projects::is_remote(&workspace_id) => {
                            self.record_target_pane(session_id, &workspace_id).await.map_err(|error| {
                                tracing::warn!(%session_id, message = %error.message, "Could not record a reattached SSH pane");
                                crate::paired_host::client::ClientError::local("PAIRED_DESCRIPTOR_STORE_UNAVAILABLE")
                            })
                        }
                        _ => Ok(()),
                    };
                    match recorded.and(result) {
                        Ok((session_id, generation)) => DaemonResponse::PairedTerminalReattachOk { session_id, generation },
                        Err(error) => DaemonResponse::PairedHostOperationError { error },
                    }
                }
                Ok(DaemonRequest::PairedTerminalAttachFresh { descriptor }) => {
                    let geometry = crate::remote::machine_protocol::proxy_backend_id(&descriptor.host_id, &descriptor.target)
                        .ok()
                        .and_then(|id| self.desktop_geometry(&id));
                    let result = self.terminal_service.paired().get_or_rearm_fresh(
                        descriptor, self.terminal_service.output_hub().clone(), self.paired_hosts.clone(), geometry,
                    );
                    match result {
                        Ok((session_id, generation)) => DaemonResponse::PairedTerminalReattachOk { session_id, generation },
                        Err(error) => DaemonResponse::PairedHostOperationError { error },
                    }
                }
                Ok(DaemonRequest::PairedTerminalDetach { session_id }) => match self.terminal_service.paired().detach(&session_id).await {
                    Ok(()) => DaemonResponse::CloseOk,
                    Err(message) => daemon_error(message),
                },
                // A paired proxy retained on the predecessor after a handover is owned there, so its
                // retry and recovery outcome must be answered by that daemon: answering locally
                // reports `owner_unavailable` for every retained pane and they never recover. The
                // successor still loads the stored descriptor, so ownership is the only test.
                Ok(ref request @ (DaemonRequest::RetryPairedSession { ref backend_session_id, .. }
                    | DaemonRequest::PairedRecoveryOutcome { ref backend_session_id }
                    | DaemonRequest::PairedLoadHistory { ref backend_session_id }))
                    if self.session_router.find_legacy_peer_for_session(backend_session_id).is_some() =>
                {
                    let peer = self.session_router.find_legacy_peer_for_session(backend_session_id)
                        .expect("checked by the guard");
                    match peer.send_request(request).await {
                        Ok(response) => response,
                        Err(message) => daemon_error(message),
                    }
                }
                Ok(DaemonRequest::RetryPairedSession { backend_session_id, daemon_epoch, incarnation, takeover }) => {
                    match Box::pin(self.retry_owned_paired_session(&backend_session_id, &daemon_epoch, &incarnation, takeover)).await {
                        Ok(result) => DaemonResponse::RetryPairedSessionResult {
                            admitted: result.admitted,
                            owner_unavailable: result.owner_unavailable,
                            stale_tuple: result.stale_tuple,
                            blocked: result.blocked,
                            affirmative_exit: result.affirmative_exit,
                            blocked_code: result.blocked_code,
                        },
                        Err(code) => daemon_error(code),
                    }
                }
                Ok(DaemonRequest::PairedLoadHistory { backend_session_id }) => {
                    match self.terminal_service.paired().load_history(&backend_session_id).await {
                        Ok(()) => DaemonResponse::PairedHistoryRequested,
                        Err(code) => daemon_error(code),
                    }
                }
                Ok(DaemonRequest::PairedRecoveryOutcome { backend_session_id }) => {
                    DaemonResponse::PairedRecoveryOutcomeResult {
                        outcome: self.terminal_service.paired().recovery_outcome(&backend_session_id),
                    }
                }
                #[cfg(feature = "local-split-qa")]
                Ok(DaemonRequest::QaPairedDropLoopbackTransport { backend_session_id }) => {
                    if !active_transport_qa_profile() {
                        daemon_error("QA_ISOLATION_REQUIRED")
                    } else {
                        match self.terminal_service.paired().qa_drop_loopback_transport(&backend_session_id).await {
                            Ok(()) => DaemonResponse::CloseOk,
                            Err(code) => daemon_error(code),
                        }
                    }
                }
                #[cfg(feature = "local-split-qa")]
                Ok(DaemonRequest::QaPairedCancelPendingDial { backend_session_id }) => {
                    if !active_transport_qa_profile() {
                        daemon_error("QA_ISOLATION_REQUIRED")
                    } else {
                        match self.terminal_service.paired().qa_cancel_pending_dial(&backend_session_id).await {
                            Ok(()) => DaemonResponse::CloseOk,
                            Err(code) => daemon_error(code),
                        }
                    }
                }
                #[cfg(feature = "local-split-qa")]
                Ok(DaemonRequest::QaPairedRouteReceipt { backend_session_id }) => {
                    if !active_transport_qa_profile() {
                        daemon_error("QA_ISOLATION_REQUIRED")
                    } else {
                        match self.terminal_service.paired().qa_route_receipt(&backend_session_id).await {
                            Ok(receipt) => DaemonResponse::QaPairedRouteReceiptOk { receipt },
                            Err(code) => daemon_error(code),
                        }
                    }
                }
                #[cfg(feature = "local-split-qa")]
                Ok(DaemonRequest::QaPairedColdDescriptor { backend_session_id }) => {
                    if !active_transport_qa_profile() {
                        daemon_error("QA_ISOLATION_REQUIRED")
                    } else {
                        match self.terminal_service.paired().qa_cold_descriptor(&backend_session_id).await {
                            Ok(descriptor) => DaemonResponse::PairedTerminalDescriptorOk { descriptor: Some(descriptor) },
                            Err(code) => daemon_error(code),
                        }
                    }
                }
                #[cfg(feature = "local-split-qa")]
                Ok(DaemonRequest::QaPairedMutation { backend_session_id, daemon_epoch, incarnation, generation, operation, intent_id, data }) => {
                    if !active_transport_qa_profile() {
                        daemon_error("QA_ISOLATION_REQUIRED")
                    } else {
                        async {
                            let paired = self.terminal_service.paired();
                            let pending = paired.qa_mutation_owned(&backend_session_id, &daemon_epoch,
                                &incarnation, generation, &operation, intent_id.clone(), data);
                            match pending {
                                Ok(pending) => match pending.await {
                                    Ok(()) => DaemonResponse::QaPairedMutationOk { intent_id },
                                    Err(failure) => DaemonResponse::RemoteSessionError { failure },
                                },
                                Err(error) => daemon_error(error),
                            }
                        }.await
                    }
                }
                #[cfg(feature = "local-split-qa")]
                Ok(DaemonRequest::QaPairedDialAudit { backend_session_id }) => {
                    if !active_transport_qa_profile() {
                        daemon_error("QA_ISOLATION_REQUIRED")
                    } else {
                        match self.terminal_service.paired().qa_dial_audit(&backend_session_id).await {
                            Ok(audit) => DaemonResponse::QaPairedDialAuditOk { audit },
                            Err(code) => daemon_error(code),
                        }
                    }
                }
                #[cfg(feature = "local-split-qa")]
                Ok(DaemonRequest::QaPairedOwnerAudit { backend_session_id }) => {
                    if !active_transport_qa_profile() {
                        daemon_error("QA_ISOLATION_REQUIRED")
                    } else if let Some((outcome, incarnation, generation, descriptor)) = self.terminal_service.paired().qa_owner_audit(&backend_session_id) {
                        DaemonResponse::QaPairedOwnerAuditOk {
                            outcome,
                            daemon_epoch: descriptor.target.daemon_epoch.0.to_string(),
                            incarnation,
                            generation: generation.map(|epoch| epoch.0),
                            descriptor: Some(descriptor),
                        }
                    } else {
                        DaemonResponse::Error { message: "Paired owner unavailable".into(), code: Some("OWNER_UNAVAILABLE".into()), details: None }
                    }
                }
                #[cfg(feature = "local-split-qa")]
                Ok(DaemonRequest::QaPairedOwnerWaitState { backend_session_id, state }) => {
                    if !active_transport_qa_profile() {
                        daemon_error("QA_ISOLATION_REQUIRED")
                    } else {
                        match self.terminal_service.paired().qa_wait_owner_state(&backend_session_id, &state, std::time::Duration::from_secs(10)).await {
                            Ok((outcome, generation)) => DaemonResponse::QaPairedOwnerWaitStateOk { outcome, generation: generation.map(|epoch| epoch.0) },
                            Err(code) => daemon_error(code),
                        }
                    }
                }
                #[cfg(feature = "local-split-qa")]
                Ok(DaemonRequest::QaPairedOwnerRetry { backend_session_id, daemon_epoch, incarnation }) => {
                    if !active_transport_qa_profile() {
                        daemon_error("QA_ISOLATION_REQUIRED")
                    } else {
                        match self.terminal_service.paired().retry_owned(&backend_session_id, &daemon_epoch, &incarnation, false).await {
                            Ok(result) => DaemonResponse::QaPairedOwnerRetryOk { result },
                            Err(code) => daemon_error(code),
                        }
                    }
                }
                #[cfg(feature = "local-split-qa")]
                Ok(DaemonRequest::QaPairedHostDeliveryArmFence { target, device_id, generation, expected_write_multiplicity, expected_signal_multiplicity }) => {
                    if !active_transport_qa_profile() {
                        daemon_error("QA_ISOLATION_REQUIRED")
                    } else {
                        async {
                        let Some(services) = self.remote_state.machine_services.as_ref() else {
                            return daemon_error("MACHINE_SERVICES_UNAVAILABLE");
                        };
                        if let Err(err) = services.sessions.validate_machine_target(&target).await {
                            return daemon_error(err);
                        }
                        let controllers = services.sessions.machine_controllers().lock().await;
                        let Some(c) = controllers.get(&target.session_id) else {
                            return daemon_error("CONTROLLER_NOT_FOUND");
                        };
                        if c.device != device_id {
                            return daemon_error("CONTROLLER_DEVICE_MISMATCH");
                        }
                        if c.generation != generation.0 {
                            return daemon_error("STALE_CONTROLLER_GENERATION");
                        }
                        if c.disconnected.lock().is_some() {
                            return daemon_error("CONTROLLER_DISCONNECTED");
                        }
                        let res = crate::remote::server::machine_delivery_observer::arm_fence(
                            &target,
                            generation,
                            expected_write_multiplicity,
                            expected_signal_multiplicity,
                        );
                        drop(controllers);
                        match res {
                            Ok(fence_id) => DaemonResponse::QaPairedHostDeliveryArmFenceOk { fence_id },
                            Err(code) => daemon_error(code),
                        }
                        }.await
                    }
                }
                #[cfg(feature = "local-split-qa")]
                Ok(DaemonRequest::QaPairedHostDeliverySealFence { fence_id, target }) => {
                    if !active_transport_qa_profile() {
                        daemon_error("QA_ISOLATION_REQUIRED")
                    } else {
                        match crate::remote::server::machine_delivery_observer::seal_fence(&fence_id, &target) {
                            Ok(fence) => match serde_json::to_value(fence) {
                                Ok(fence) => DaemonResponse::QaPairedHostDeliverySealFenceOk { fence },
                                Err(error) => daemon_error(error),
                            },
                            Err(code) => daemon_error(code),
                        }
                    }
                }
                #[cfg(feature = "local-split-qa")]
                Ok(DaemonRequest::QaPairedHostDeliveryAudit { target, fence_id }) => {
                    if !active_transport_qa_profile() {
                        daemon_error("QA_ISOLATION_REQUIRED")
                    } else {
                        match crate::remote::server::machine_delivery_observer::audit(&target, &fence_id) {
                            Ok(audit) => DaemonResponse::QaPairedHostDeliveryAuditOk { audit },
                            Err(code) => daemon_error(code),
                        }
                    }
                }
                Ok(DaemonRequest::PairedTerminalDescriptor { session_id }) => {
                    let descriptor = self.terminal_service.paired().descriptor(&session_id);
                    DaemonResponse::PairedTerminalDescriptorOk { descriptor }
                }
                Ok(DaemonRequest::PairedHostOperation { request }) => {
                    match self.session_service.paired_operation(&self.paired_hosts, request).await {
                        Ok(response) => DaemonResponse::PairedHostOperationOk { response },
                        Err(error) => DaemonResponse::PairedHostOperationError { error },
                    }
                }
                Ok(DaemonRequest::PairedExecAttach { host_id, generation }) => {
                    match crate::paired_host::client::MachineClient::new()
                        .attach_exec(&self.paired_hosts, host_id, generation)
                        .await
                    {
                        Ok(stream) => {
                            let mut resp_json =
                                serde_json::to_string(&DaemonResponse::PairedExecAttachOk).unwrap();
                            resp_json.push('\n');
                            if write_half.write_all(resp_json.as_bytes()).await.is_err()
                                || write_half.flush().await.is_err()
                            {
                                return;
                            }
                            bridge_paired_message_stream(
                                reader.into_inner(),
                                write_half,
                                stream.socket,
                                stream.lease,
                            )
                            .await;
                            return;
                        }
                        Err(error) => DaemonResponse::PairedHostOperationError { error },
                    }
                }
                Ok(DaemonRequest::PairedBrowserAttach {
                    host_id,
                    generation,
                    browser_id,
                }) => {
                    match Box::pin(crate::paired_host::client::MachineClient::new()
                        .attach_browser(&self.paired_hosts, host_id, generation, &browser_id))
                        .await
                    {
                        Ok(stream) => {
                            let mut resp_json =
                                serde_json::to_string(&DaemonResponse::PairedBrowserAttachOk).unwrap();
                            resp_json.push('\n');
                            if write_half.write_all(resp_json.as_bytes()).await.is_err()
                                || write_half.flush().await.is_err()
                            {
                                return;
                            }
                            Box::pin(bridge_paired_message_stream(
                                reader.into_inner(),
                                write_half,
                                stream.socket,
                                stream.lease,
                            ))
                            .await;
                            return;
                        }
                        Err(error) => DaemonResponse::PairedHostOperationError { error },
                    }
                }
                Ok(DaemonRequest::PairedTcpForwardAttach {
                    host_id,
                    generation,
                    remote_host,
                    remote_port,
                }) => {
                    // Boxed, like every byte-pump arm here: inline, these futures sit in the request
                    // loop's frame and overflow a 2 MiB debug test thread on Windows.
                    match Box::pin(crate::paired_host::client::MachineClient::new()
                        .attach_tcp_forward(&self.paired_hosts, host_id, generation, &remote_host, remote_port))
                        .await
                    {
                        Ok(forward) => {
                            let mut resp_json =
                                serde_json::to_string(&DaemonResponse::PairedTcpForwardAttachOk).unwrap();
                            resp_json.push('\n');
                            if write_half.write_all(resp_json.as_bytes()).await.is_err()
                                || write_half.flush().await.is_err()
                            {
                                return;
                            }
                            let mut lease_cancel = forward.lease.cancellation();
                            let mut uds_stream = tokio::io::join(reader, write_half);
                            let mut ws_stream =
                                crate::remote::attach_crypto::WebSocketByteStream::new(forward.socket);
                            tokio::select! {
                                biased;
                                _ = async {
                                    while !*lease_cancel.borrow() {
                                        if lease_cancel.changed().await.is_err() {
                                            break;
                                        }
                                    }
                                } => {}
                                _ = Box::pin(tokio::io::copy_bidirectional(&mut uds_stream, &mut ws_stream)) => {}
                            }
                            drop(forward.lease);
                            return;
                        }
                        Err(error) => DaemonResponse::PairedHostOperationError { error },
                    }
                }
                Ok(DaemonRequest::PairedSshAttach { host_id, generation }) => {
                    match Box::pin(crate::paired_host::client::MachineClient::new()
                        .attach_ssh(&self.paired_hosts, host_id, generation))
                        .await
                    {
                        Ok(ssh) => {
                            let mut resp_json =
                                serde_json::to_string(&DaemonResponse::PairedSshAttachOk).unwrap();
                            resp_json.push('\n');
                            if write_half.write_all(resp_json.as_bytes()).await.is_err()
                                || write_half.flush().await.is_err()
                            {
                                return;
                            }
                            let mut uds_stream = tokio::io::join(reader.into_inner(), write_half);
                            let mut ws_stream =
                                crate::remote::attach_crypto::WebSocketByteStream::new(ssh.socket);
                            let _ = Box::pin(tokio::io::copy_bidirectional(&mut uds_stream, &mut ws_stream)).await;
                            drop(ssh.lease);
                            return;
                        }
                        Err(error) => DaemonResponse::PairedHostOperationError { error },
                    }
                }
                Ok(DaemonRequest::PairedHostRead { request }) => match self.paired_hosts.read(request).await {
                    Ok(host) => DaemonResponse::PairedHostReadOk { host },
                    Err(error) => DaemonResponse::PairedHostError { error },
                },
                Ok(DaemonRequest::PairedHostSshRoute { host }) => {
                    match Box::pin(crate::ssh::daemon_route::route(&self.paired_hosts, &host)).await {
                        Ok(host) => DaemonResponse::PairedHostReadOk { host },
                        Err(error) => DaemonResponse::WorktreeError { error },
                    }
                }
                Ok(DaemonRequest::SshInstallProgress { host_id }) => DaemonResponse::SshInstallProgressOk {
                    phase: crate::ssh::daemon_route::install_progress(&host_id).map(str::to_string),
                },
                Ok(DaemonRequest::PairedHostList) => match self.paired_hosts.list().await {
                    Ok(hosts) => DaemonResponse::PairedHostListOk { hosts },
                    Err(error) => DaemonResponse::PairedHostError { error },
                },
                Ok(DaemonRequest::PairedHostPlatformList) => match self.paired_hosts.platform_list().await {
                    Ok(entries) => DaemonResponse::PairedHostPlatformListOk { entries },
                    Err(error) => DaemonResponse::PairedHostError { error },
                },
                Ok(DaemonRequest::PairedHostReachabilityList) => match self.paired_hosts.reachability_list().await {
                    Ok(entries) => {
                        // The caller now waits for reachability events: refresh what it just read.
                        crate::paired_host::client::request_probe();
                        DaemonResponse::PairedHostReachabilityListOk { entries }
                    }
                    Err(error) => DaemonResponse::PairedHostError { error },
                },
                Ok(DaemonRequest::PairedHostRouteList) => match self.paired_hosts.list().await {
                    Ok(hosts) => DaemonResponse::PairedHostRouteListOk {
                        entries: hosts
                            .into_iter()
                            .map(|host| crate::paired_host::route_view::HostRoute::current(
                                &crate::paired_host::direct_route::GLOBAL_DIRECT_ROUTES,
                                host.host_id,
                            ))
                            .collect(),
                    },
                    Err(error) => DaemonResponse::PairedHostError { error },
                },
                Ok(DaemonRequest::PairedHostMigrateLegacy { request }) => match self.paired_hosts.migrate_legacy(request).await {
                    Ok(receipt) => DaemonResponse::PairedHostMigrateLegacyOk { receipt },
                    Err(error) => DaemonResponse::PairedHostError { error },
                },
                Ok(DaemonRequest::PairedHostRedeemGrant { request, saved_session }) => {
                    let redeemed = if saved_session {
                        self.paired_hosts.redeem_saved_session_grant(request).await
                    } else {
                        self.paired_hosts.redeem_grant(request).await
                    };
                    match redeemed {
                        Ok(host) => DaemonResponse::PairedHostPairOk { host },
                        Err(error) => DaemonResponse::PairedHostError { error },
                    }
                }
                Ok(DaemonRequest::PairedHostReconcile) => {
                    let report = self
                        .reconcile_and_open_account_machines(self.paired_hosts.reconcile_account_machines())
                        .await;
                    DaemonResponse::PairedHostReconcileOk { report }
                }
                Ok(DaemonRequest::PairedHostAdoptAccountSession {
                    account_origin,
                    session_token,
                    forget_account_hosts,
                }) => {
                    let report = self
                        .reconcile_and_open_account_machines(
                            self.paired_hosts.adopt_account_session_with_options(
                                account_origin,
                                session_token,
                                forget_account_hosts,
                            ),
                        )
                        .await;
                    self.browser_sync.notify_account_changed();
                    DaemonResponse::PairedHostReconcileOk { report }
                }
                Ok(DaemonRequest::PairedHostClientAttachKey) => match ferryx_foundation::blocking::run_blocking(|| {
                    Ok(crate::paired_host::secure_http::client_attach_public_key())
                }).await {
                    Ok(Ok(public_key)) => DaemonResponse::PairedHostClientAttachKeyOk { public_key },
                    Ok(Err(error)) => DaemonResponse::PairedHostError {
                        error: crate::paired_host::service::ServiceError::new(error.code, "client attach identity unavailable"),
                    },
                    Err(_) => DaemonResponse::PairedHostError {
                        error: crate::paired_host::service::ServiceError::unavailable(),
                    },
                },
                Ok(DaemonRequest::PairedHostForget { host_id, expected_generation }) => {
                    tracing::info!(%host_id, generation = expected_generation.0, "a local client asked to forget a paired host");
                    match self.paired_hosts.forget(host_id, expected_generation).await {
                        Ok(()) => DaemonResponse::PairedHostForgetOk,
                        Err(error) => DaemonResponse::PairedHostError { error },
                    }
                }
                Ok(DaemonRequest::PairedHostRevoke { host_id, generation }) => {
                    // Sent only after an operation answered UNAUTHORIZED: revoked only when a
                    // fresh Capabilities re-check confirms the rejection.
                    crate::paired_host::client::MachineClient::new()
                        .confirm_and_revoke(&self.paired_hosts, host_id, generation, "UNAUTHORIZED")
                        .await;
                    DaemonResponse::PairedHostForgetOk
                }
                Ok(DaemonRequest::GetCapabilities) => {
                    DaemonResponse::CapabilitiesOk { capabilities: self.capabilities(is_local).await }
                },
                Ok(request @ (DaemonRequest::RemoteDesktopHostGet
                    | DaemonRequest::RemoteDesktopHostSet { .. }
                    | DaemonRequest::RemoteDesktopHostMicRefresh
                    | DaemonRequest::RemoteDesktopHostRespond { .. }
                    | DaemonRequest::RemoteDesktopHostKickAgent
                    | DaemonRequest::RemoteDesktopHostResolveHandoff { .. }
                    | DaemonRequest::RemoteDesktopLocalPair { .. })) => {
                    self.handle_remote_desktop(request).await
                }
                Ok(DaemonRequest::RemoteDesktopAgent {
                    host,
                    controller_id,
                    controller_label,
                    op,
                }) => {
                    self.handle_remote_desktop_agent(host, controller_id, controller_label, op)
                        .await
                }
                // Boxed like the pane gates: this loop's poll frame holds every arm's future.
                Ok(DaemonRequest::RemoteDesktopShare { host, op }) => {
                    Box::pin(self.handle_remote_desktop_share(host, op)).await
                }
                Ok(DaemonRequest::GetAgentIntegration) => DaemonResponse::AgentIntegrationOk {
                    enabled: self.agent_integration.enabled(),
                },
                Ok(DaemonRequest::GetScrollbackPersistence) => {
                    DaemonResponse::ScrollbackPersistenceOk {
                        enabled: self.session_service.scrollback_persistence_enabled(),
                    }
                }
                #[cfg(feature = "hub")]
                Ok(DaemonRequest::SupervisorSnapshot { .. }) => DaemonResponse::SupervisorSnapshotOk {
                    snapshot: crate::hub_runtime::supervisor_snapshot(self.remote_state()).await,
                },
                #[cfg(feature = "hub")]
                Ok(DaemonRequest::SupervisorDispatch { request, .. }) => {
                    match crate::hub_runtime::supervisor_dispatch(self.remote_state(), request).await {
                        Ok(result) => DaemonResponse::SupervisorDispatchOk { result },
                        Err(error) => DaemonResponse::Error {
                            message: error.to_string(),
                            code: Some(error.code().into()),
                            details: None,
                        },
                    }
                }
                Ok(DaemonRequest::AgentControlSettingsGet) => DaemonResponse::AgentControlSettingsOk {
                    settings: self.remote_state.agent_control_settings(),
                },
                Ok(DaemonRequest::AgentControlSettingsSet { enabled, excluded_device_ids }) => {
                    let state = Arc::clone(&self.remote_state);
                    match ferryx_foundation::task::spawn_blocking(move || state.set_agent_control(enabled, excluded_device_ids)).await {
                        Ok(Ok(settings)) => DaemonResponse::AgentControlSettingsOk { settings },
                        Ok(Err(error)) => DaemonResponse::Error {
                            message: format!("Failed to save the agent control setting: {error}"),
                            code: Some("IO_ERROR".into()),
                            details: None,
                        },
                        Err(error) => DaemonResponse::Error {
                            message: format!("Agent control setting task failed: {error}"),
                            code: Some("INTERNAL_ERROR".into()),
                            details: None,
                        },
                    }
                }
                Ok(DaemonRequest::AgentControlEnableOwner) => {
                    let state = Arc::clone(&self.remote_state);
                    match ferryx_foundation::task::spawn_blocking(move || state.enable_agent_control_for_owner()).await {
                        Ok(Ok(settings)) => DaemonResponse::AgentControlSettingsOk { settings },
                        Ok(Err(error)) => DaemonResponse::Error {
                            message: format!("Failed to save the agent control setting: {error}"),
                            code: Some("IO_ERROR".into()),
                            details: None,
                        },
                        Err(error) => DaemonResponse::Error {
                            message: format!("Agent control setting task failed: {error}"),
                            code: Some("INTERNAL_ERROR".into()),
                            details: None,
                        },
                    }
                }
                #[cfg(feature = "hub")]
                Ok(DaemonRequest::SupervisorGlobalPause { paused, .. }) => {
                    match crate::hub_runtime::set_supervisor_paused(self.remote_state(), paused, "desktop").await {
                        Ok(changed) => DaemonResponse::SupervisorControlOk {
                            result: serde_json::json!({ "paused": paused, "changed": changed }),
                        },
                        Err(error) => DaemonResponse::Error {
                            message: error.to_string(),
                            code: Some(error.code().into()),
                            details: None,
                        },
                    }
                }
                #[cfg(feature = "hub")]
                Ok(DaemonRequest::SupervisorSettings { enabled, .. }) => {
                    match crate::hub_runtime::supervisor_settings(self.remote_state(), enabled).await {
                        Ok(result) => DaemonResponse::SupervisorControlOk { result },
                        Err(error) => DaemonResponse::Error {
                            message: error.to_string(),
                            code: Some(error.code().into()),
                            details: None,
                        },
                    }
                }
                #[cfg(feature = "hub")]
                Ok(DaemonRequest::SupervisorActionUndo { id, .. }) => {
                    match crate::hub_runtime::undo_supervisor_action(self.remote_state(), id).await {
                        Ok(()) => DaemonResponse::SupervisorControlOk { result: serde_json::json!({ "undone": id }) },
                        Err(error) => DaemonResponse::Error {
                            message: error.to_string(),
                            code: Some(error.code().into()),
                            details: None,
                        },
                    }
                }
                #[cfg(feature = "hub")]
                Ok(DaemonRequest::SupervisorBots { .. }) if !is_local => DaemonResponse::Error {
                    message: "supervisor bots are managed over the local owner socket or the device routes".into(),
                    code: Some(crate::daemon::supervisor_peer::FORBIDDEN.into()),
                    details: None,
                },
                #[cfg(feature = "hub")]
                Ok(DaemonRequest::SupervisorBots { request }) => {
                    // Boxed for the reason the recovery future above is.
                    match Box::pin(crate::hub_runtime::bots::run(self.remote_state(), request, "local")).await {
                        Ok(result) => DaemonResponse::SupervisorControlOk { result },
                        Err(failure) => DaemonResponse::Error {
                            message: failure.message.clone(),
                            code: Some(failure.code.clone()),
                            details: Some(failure.to_json()),
                        },
                    }
                }
                #[cfg(feature = "hub")]
                Ok(DaemonRequest::SupervisorHubStart { .. }) => {
                    use crate::hub_runtime::HubStartError;
                    match crate::hub_runtime::start_supervisor(self.remote_state(), "desktop").await {
                        Ok(started) => DaemonResponse::SupervisorControlOk {
                            result: serde_json::json!({ "started": started }),
                        },
                        Err(error) => {
                            let (code, details) = match &error {
                                HubStartError::Unavailable => ("SUPERVISOR_UNAVAILABLE", None),
                                HubStartError::HandedOver => ("INVALID_STATE", None),
                                HubStartError::Storage(_) => ("INTERNAL_ERROR", None),
                                HubStartError::Standby { holder_machine_id, holder_label } => (
                                    "SUPERVISOR_STANDBY",
                                    Some(serde_json::json!({
                                        "holderMachineId": holder_machine_id,
                                        "holderLabel": holder_label,
                                    })),
                                ),
                            };
                            DaemonResponse::Error { message: error.to_string(), code: Some(code.into()), details }
                        }
                    }
                }
                #[cfg(feature = "hub")]
                Ok(DaemonRequest::SupervisorSetPaused { lane_key, paused, .. }) => {
                    let gate = crate::hub_runtime::PauseGate { peer_refusal: pause_peer_refusal.clone() };
                    match crate::hub_runtime::set_lane_paused_gated(self.remote_state(), &lane_key, paused, "desktop", gate).await {
                        Ok(_) => DaemonResponse::SupervisorSetPausedOk { paused },
                        Err(crate::hub_runtime::LanePauseError::Supervisor(failure)) => DaemonResponse::Error {
                            message: failure.message.clone(),
                            code: Some(failure.code.clone()),
                            details: Some(failure.to_json()),
                        },
                        Err(error) => DaemonResponse::Error {
                            message: error.to_string(),
                            code: Some("SUPERVISOR_UNAVAILABLE".into()),
                            details: None,
                        },
                    }
                }
                #[cfg(feature = "hub")]
                Ok(DaemonRequest::SupervisorHandOver { host_id, session_id, instruction, .. }) => {
                    match crate::hub_runtime::panel_autonomy::hand_to_supervisor(&host_id, &session_id, &instruction).await {
                        Some(Ok(admission)) => DaemonResponse::SupervisorHandOverOk { goal_id: admission.receipt.goal_id },
                        // No hub is open in this daemon: the answer an absent supervisor service gives,
                        // so the app's off/upgrade copy is the same as every other supervisor request.
                        None => DaemonResponse::Error {
                            message: "the supervisor hub is not open in this daemon".into(),
                            code: Some("SUPERVISOR_UNAVAILABLE".into()),
                            details: None,
                        },
                        Some(Err(error)) => DaemonResponse::Error {
                            message: error.to_string(),
                            code: Some(error.code().into()),
                            details: None,
                        },
                    }
                }
                #[cfg(feature = "hub")]
                Ok(DaemonRequest::SupervisorGoal { request, .. }) => {
                    match crate::hub_runtime::supervisor_goal(self.remote_state(), request).await {
                        Ok(snapshot) => DaemonResponse::SupervisorGoalOk { snapshot },
                        Err(error) => DaemonResponse::Error {
                            message: error.to_string(),
                            code: Some(error.code().into()),
                            details: None,
                        },
                    }
                }
                #[cfg(feature = "hub")]
                Ok(DaemonRequest::SupervisorEngine { request, .. }) => {
                    match crate::hub_runtime::supervisor_engine(self.remote_state(), request).await {
                        Ok(snapshot) => DaemonResponse::SupervisorEngineOk { snapshot },
                        Err(error) => DaemonResponse::Error {
                            message: error.to_string(),
                            code: Some(error.code().into()),
                            details: None,
                        },
                    }
                }
                #[cfg(feature = "hub")]
                Ok(DaemonRequest::SupervisorChatToken { sha256, .. }) => {
                    DaemonResponse::SupervisorChatTokenOk {
                        value: crate::hub_runtime::chat_token_request(self.remote_state(), sha256)
                            .await,
                    }
                }
                #[cfg(feature = "hub")]
                Ok(DaemonRequest::SupervisorMoveHere { force, replace_local, .. }) => {
                    match crate::supervisor_move::move_supervisor_here(
                        self.remote_state(),
                        &self.paired_hosts,
                        force,
                        replace_local,
                        "desktop",
                    )
                    .await
                    {
                        Ok(moved) => DaemonResponse::SupervisorMoveHereOk { moved },
                        Err(error) => DaemonResponse::Error {
                            message: error.message,
                            code: Some(error.code),
                            details: Some(serde_json::Value::Object(*error.details)),
                        },
                    }
                }
                #[cfg(feature = "hub")]
                Ok(DaemonRequest::SupervisorRequestV1 { envelope, cli, mcp, .. }) => {
                    let caller = if mcp {
                        crate::hub_runtime::SupervisorCaller::Mcp
                    } else if cli {
                        crate::hub_runtime::SupervisorCaller::Cli
                    } else {
                        crate::hub_runtime::SupervisorCaller::Desktop
                    };
                    match crate::hub_runtime::supervisor_request(self.remote_state(), caller, envelope).await {
                        Ok(receipt) => DaemonResponse::SupervisorRequestV1Ok { receipt },
                        Err(failure) => DaemonResponse::Error {
                            message: failure.message.clone(),
                            code: Some(failure.code.clone()),
                            details: Some(failure.to_json()),
                        },
                    }
                }
                #[cfg(feature = "hub")]
                Ok(DaemonRequest::LaneLifecycle { operation, body, .. }) => {
                    match crate::hub_runtime::lane_lifecycle(&operation, body).await {
                        Ok((status, value)) => DaemonResponse::LaneLifecycleOk { status, value },
                        Err(failure) => DaemonResponse::Error {
                            message: failure.message.clone(),
                            code: Some(failure.code.clone()),
                            details: Some(failure.to_json()),
                        },
                    }
                }
                #[cfg(feature = "hub")]
                Ok(DaemonRequest::SupervisorReadV1 { request, .. }) => {
                    match crate::hub_runtime::supervisor_read_apart(self.remote_state(), request).await {
                        Ok(value) => DaemonResponse::SupervisorReadV1Ok { value },
                        Err(failure) => DaemonResponse::Error {
                            message: failure.message.clone(),
                            code: Some(failure.code.clone()),
                            details: Some(failure.to_json()),
                        },
                    }
                }
                #[cfg(feature = "hub")]
                Ok(DaemonRequest::SupervisorConverseV1 { text, mentions, request_id, question_id, .. }) => {
                    let input = ferryx_hub::supervisor::transcript::ConverseInput { text, mentions, request_id, question_id };
                    match crate::hub_runtime::supervisor_converse(
                        self.remote_state(),
                        crate::hub_runtime::SupervisorCaller::Desktop,
                        input,
                    )
                    .await
                    {
                        Ok(value) => DaemonResponse::SupervisorConverseV1Ok { value },
                        Err(failure) => DaemonResponse::Error {
                            message: failure.message.clone(),
                            code: Some(failure.code.clone()),
                            details: Some(failure.to_json()),
                        },
                    }
                }
                #[cfg(feature = "hub")]
                Ok(DaemonRequest::SupervisorChatV1 { op, .. }) => {
                    match crate::hub_runtime::chat_dispatch::handle(
                        self.remote_state(),
                        op,
                        ferryx_hub::supervisor_chat::ops::ChatCaller::Owner,
                    )
                    .await
                    {
                        Ok(value) => DaemonResponse::SupervisorChatOk { value },
                        Err(failure) => DaemonResponse::Error {
                            message: failure.message.clone(),
                            code: Some(failure.code.clone()),
                            details: Some(failure.to_json()),
                        },
                    }
                }
                #[cfg(feature = "hub")]
                Ok(DaemonRequest::SupervisorSetup { request, .. }) => {
                    match crate::hub_runtime::supervisor_setup(self.remote_state(), request).await {
                        Ok(value) => DaemonResponse::SupervisorSetupOk { value },
                        Err(error) => DaemonResponse::Error {
                            message: error.to_string(),
                            code: Some(error.code().into()),
                            // A standby names the holder, as every SUPERVISOR_STANDBY refusal does.
                            details: match &error {
                                crate::hub_runtime::SetupError::Standby(failure) => Some(failure.to_json()),
                                _ => None,
                            },
                        },
                    }
                }
                #[cfg(not(feature = "hub"))]
                Ok(
                    DaemonRequest::SupervisorSnapshot { .. }
                    | DaemonRequest::SupervisorDispatch { .. }
                    | DaemonRequest::SupervisorGlobalPause { .. }
                    | DaemonRequest::SupervisorSettings { .. }
                    | DaemonRequest::SupervisorActionUndo { .. }
                    | DaemonRequest::SupervisorBots { .. }
                    | DaemonRequest::SupervisorHubStart { .. }
                    | DaemonRequest::SupervisorSetPaused { .. }
                    | DaemonRequest::SupervisorHandOver { .. }
                    | DaemonRequest::SupervisorGoal { .. }
                    | DaemonRequest::SupervisorEngine { .. }
                    | DaemonRequest::SupervisorChatToken { .. }
                    | DaemonRequest::SupervisorMoveHere { .. }
                    | DaemonRequest::SupervisorRequestV1 { .. }
                    | DaemonRequest::LaneLifecycle { .. }
                    | DaemonRequest::SupervisorReadV1 { .. }
                    | DaemonRequest::SupervisorConverseV1 { .. }
                    | DaemonRequest::SupervisorChatV1 { .. }
                    | DaemonRequest::SupervisorSetup { .. }
                ) => DaemonResponse::Error {
                    message: "supervisor hub is not compiled in this build".into(),
                    code: Some(crate::hub_runtime::HUB_FEATURE_NOT_COMPILED.into()),
                    details: None,
                },
                Ok(DaemonRequest::SetAgentIntegration { enabled }) => {
                    let setting = Arc::clone(&self.agent_integration);
                    let failure = match ferryx_foundation::task::spawn_blocking(move || setting.set(enabled)).await {
                        Ok(Ok(())) => None,
                        Ok(Err(error)) => {
                            Some(format!("Failed to save the agent integration setting: {error}"))
                        }
                        Err(error) => Some(format!("Agent integration setting task failed: {error}")),
                    };
                    match failure {
                        None => DaemonResponse::AgentIntegrationOk { enabled },
                        Some(message) => DaemonResponse::Error {
                            message,
                            code: Some(crate::daemon::protocol::AGENT_INTEGRATION_ERROR_CODE.into()),
                            details: None,
                        },
                    }
                }
                Ok(DaemonRequest::SetScrollbackPersistence { enabled }) => {
                    let setting = Arc::clone(self.session_service.scrollback_persistence.setting());
                    let saved = ferryx_foundation::blocking::run_blocking(move || {
                        setting.set_blocking(enabled).map_err(|error| {
                            ferryx_foundation::ipc_error::IpcError::internal(format!(
                                "Failed to save scrollback persistence setting: {error}"
                            ))
                        })
                    })
                    .await;
                    match saved {
                        Ok(()) => DaemonResponse::ScrollbackPersistenceOk { enabled },
                        Err(error) => DaemonResponse::Error {
                            message: error.message,
                            code: Some(
                                crate::daemon::protocol::SCROLLBACK_PERSISTENCE_ERROR_CODE.into(),
                            ),
                            details: None,
                        },
                    }
                }
                Ok(DaemonRequest::RemoteAllocateAttachSession) => {
                    let client = self.remote_state.relay_client.read().clone();
                    let relay_origin = self
                        .remote_state
                        .config
                        .read()
                        .relay_url
                        .clone()
                        .unwrap_or_default();
                    match client {
                        None => DaemonResponse::Error {
                            message: "relay mode is not running".into(),
                            code: Some("RELAY_OFF".into()),
                            details: None,
                        },
                        Some(client) => match client.allocate_opaque_session().await {
                        Ok(session_id) => {
                            let identity = crate::remote::auth::canonical_identity_dir()
                                .ok()
                                .and_then(|dir| {
                                    crate::remote::auth::load_or_generate_machine_identity(&dir).ok()
                                });
                            let attach = crate::remote::attach_identity::
                                load_or_generate_canonical_attach_identity();
                            match (identity, attach) {
                                (Some(identity), Ok(attach)) => {
                                    DaemonResponse::RemoteAttachSessionOk {
                                        session_id,
                                        machine_id: identity.machine_id,
                                        machine_attach_public_key: attach.public_key,
                                        enrollment_epoch: crate::account::enroll_client::
                                            load_enrollment_record()
                                            .map(|record| record.enrollment_epoch)
                                            .unwrap_or_default(),
                                        relay_origin,
                                    }
                                }
                                (None, _) => DaemonResponse::Error {
                                    message: "machine identity unavailable".into(),
                                    code: Some("IDENTITY_UNAVAILABLE".into()),
                                    details: None,
                                },
                                (_, Err(error)) => DaemonResponse::Error {
                                    message: error,
                                    code: Some("ATTACH_IDENTITY_UNAVAILABLE".into()),
                                    details: None,
                                },
                            }
                        }
                            Err(error) => DaemonResponse::Error {
                                message: error.to_string(),
                                code: Some("RELAY_ALLOCATE_FAILED".into()),
                                details: None,
                            },
                        },
                    }
                }
                Ok(DaemonRequest::RemoteIssueSshGrant { .. }) if !is_local => DaemonResponse::Error {
                    message: "An SSH login grant is issued only over the local owner socket".into(),
                    code: Some("SSH_GRANT_LOCAL_ONLY".into()),
                    details: None,
                },
                Ok(DaemonRequest::RemoteIssueSshGrant { attach_public_key }) => {
                    Box::pin(self.issue_ssh_login_grant(attach_public_key)).await
                }
                Ok(DaemonRequest::RemoteListDevices) => {
                    let devices = self.remote_state.auth_manager.list_devices();
                    DaemonResponse::RemoteListDevicesOk { devices }
                }
                Ok(DaemonRequest::RemoteRevokeDevice { device_id }) => {
                    match self.remote_state.auth_manager.revoke_device(&device_id) {
                        Ok(true) => DaemonResponse::RemoteRevokeDeviceOk,
                        Ok(false) => daemon_error(format!("Device '{device_id}' not found"),),
                        Err(err) => daemon_error(format!("Failed to persist revocation: {err}"),),
                    }
                }
                Ok(DaemonRequest::RemoteListGrants) => {
                    let grants = self.remote_state.list_device_grants();
                    DaemonResponse::RemoteListGrantsOk { grants }
                }
                Ok(DaemonRequest::RemoteApproveGrant { device_id, workspaces, sessions }) => {
                    let state = Arc::clone(&self.remote_state);
                    let target = device_id.clone();
                    match ferryx_foundation::blocking::run_blocking(move || {
                        Ok(state.approve_device_grant(&target, workspaces, sessions))
                    })
                    .await
                    {
                        Ok(Ok(true)) => DaemonResponse::RemoteApproveGrantOk,
                        Ok(Ok(false)) => daemon_error(format!("Device '{device_id}' not found"),),
                        Ok(Err(err)) => daemon_error(format!("Failed to persist grant: {err}"),),
                        Err(err) => daemon_error(format!("Failed to persist grant: {err}"),),
                    }
                }
                Ok(DaemonRequest::RemoteRevokeGrant { device_id }) => {
                    let state = Arc::clone(&self.remote_state);
                    let target = device_id.clone();
                    match ferryx_foundation::blocking::run_blocking(move || {
                        Ok(state.revoke_device_grant(&target))
                    })
                    .await
                    {
                        Ok(Ok(true)) => DaemonResponse::RemoteRevokeGrantOk,
                        Ok(Ok(false)) => daemon_error(format!("Device '{device_id}' has no grant"),),
                        Ok(Err(err)) => daemon_error(format!("Failed to persist revocation: {err}"),),
                        Err(err) => daemon_error(format!("Failed to persist revocation: {err}"),),
                    }
                }
                Ok(DaemonRequest::RemoteSetDevicePermission { device_id, permission }) => {
                    let auth = Arc::clone(&self.remote_state.auth_manager);
                    match ferryx_foundation::blocking::run_blocking(move || {
                        Ok(auth.set_device_permission(&device_id, permission))
                    })
                    .await
                    {
                        Ok(Ok(device)) => DaemonResponse::RemoteSetDevicePermissionOk { device },
                        Ok(Err(err)) => {
                            let code = match err {
                                crate::remote::auth::PermissionChangeError::NotFound => "NOT_FOUND",
                                crate::remote::auth::PermissionChangeError::MachineRequiresControl => {
                                    "INVALID_ARGUMENT"
                                }
                                crate::remote::auth::PermissionChangeError::Auth(_) => "IO_ERROR",
                            };
                            DaemonResponse::Error {
                                message: err.to_string(),
                                code: Some(code.to_string()),
                                details: None,
                            }
                        }
                        Err(err) => DaemonResponse::Error {
                            message: err.to_string(),
                            code: Some("INTERNAL_ERROR".into()),
                            details: None,
                        },
                    }
                }
                Ok(DaemonRequest::RemoteSetActiveSelection { selection, ssh_store_path }) => {
                    if let Some(path) = ssh_store_path {
                        *self.remote_state.ssh_store_path.write() = Some(path);
                    }
                    let prev_session_id = self
                        .remote_state
                        .active_selection
                        .read()
                        .as_ref()
                        .and_then(|sel| sel.session_id.clone());
                    let next_session_id = selection.as_ref().and_then(|sel| sel.session_id.clone());
                    self.remote_state.set_active_selection_opt(selection);
                    if let Some(prev) = prev_session_id.as_deref() {
                        if Some(prev) != next_session_id.as_deref() {
                            self.sync_remote_output_demand(prev);
                        }
                    }
                    if let Some(next) = next_session_id.as_deref() {
                        self.sync_remote_output_demand(next);
                    }
                    DaemonResponse::RemoteSetActiveSelectionOk
                }
                Ok(DaemonRequest::RemoteGetActiveSelection) => {
                    let selection = self.remote_state.active_selection.read().clone();
                    DaemonResponse::RemoteGetActiveSelectionOk { selection }
                }
                Ok(DaemonRequest::RemoteSetWindowFocused { focused }) => {
                    self.session_service
                        .desktop_presence
                        .set_legacy_focused(focused);
                    self.remote_state.set_desktop_window_focused(focused);
                    DaemonResponse::RemoteSetWindowFocusedOk
                }
                Ok(DaemonRequest::UpdateDesktopPresence { presence }) => {
                    self.session_service
                        .desktop_presence
                        .update(presence.clone());
                    self.remote_state.update_desktop_presence(presence);
                    DaemonResponse::UpdateDesktopPresenceOk
                }
                Ok(DaemonRequest::SetSessionVisibility { session_id, visible }) => {
                    self.stream_attachments
                        .set_desktop_visibility(&session_id, visible);
                    self.sync_remote_output_demand(&session_id);
                    DaemonResponse::SetSessionVisibilityOk
                }
                Ok(DaemonRequest::SessionMute { session_ref, muted }) => {
                    match self.remote_state.set_session_push_muted(&session_ref, muted).await {
                        Ok(()) => DaemonResponse::SessionMuteOk,
                        Err(error) => daemon_error(error.message),
                    }
                }
                Ok(DaemonRequest::SubscribeRemoteEvents {
                    client_capabilities,
                }) => {
                    let _inventory_watch = PairedInventoryWatch::begin(&self.paired_inventory_watchers);
                    let browser_sync_aware = client_capabilities
                        .iter()
                        .any(|cap| cap == crate::daemon::protocol::BROWSER_SYNC_CAPABILITY);
                    let mut browser_sync_attach = Some(
                        Box::pin(self.browser_sync.on_desktop_attached(browser_sync_aware)).await,
                    );
                    let mut events = self.remote_event_tx.subscribe();
                    // Watch retains epoch changes even when socket writes are delayed. Subscribe
                    // before open so every remaining desktop reconciles every presence boundary.
                    let mut sidebar_epoch = self.session_service.workspace_service.sidebar.desktop_epoch();
                    let mut desktop_stream = Some(self.session_service.workspace_service.desktop_stream_opened());
                    let mut desktop_profile_lock_guard = self
                        .remote_state
                        .headless_browser()
                        .map(|hb| hb.track_attached_desktop(announced_profile_lock));
                    if !announced_profile_lock && self.browser_registry.is_open() {
                        if matches!(
                            self.browser_registry.app_seen().await,
                            Ok(crate::daemon::protocol::AppSeenState::None)
                        ) {
                            let _ = self
                                .browser_registry
                                .set_app_seen(crate::daemon::protocol::AppSeenState::Old)
                                .await;
                        }
                    }
                    let mut resp_json =
                        serde_json::to_string(&DaemonResponse::SubscribeRemoteEventsOk).unwrap();
                    resp_json.push('\n');
                    if write_half.write_all(resp_json.as_bytes()).await.is_err()
                        || write_half.flush().await.is_err()
                    {
                        if let Some(guard) = browser_sync_attach.take() {
                            Box::pin(guard.detach()).await;
                        }
                        return;
                    }
                    loop {
                        // The desktop never writes after subscribing; EOF on its side means it is
                        // gone (app quit or crash). A client that half-closes right away only loses
                        // its live sidebar signals; its events keep flowing.
                        let received = tokio::select! {
                            read = reader.read_line(&mut line), if desktop_stream.is_some() => Err(read),
                            changed = sidebar_epoch.changed(), if desktop_stream.is_some() => {
                                if changed.is_err() {
                                    if let Some(guard) = browser_sync_attach.take() {
                                        Box::pin(guard.detach()).await;
                                    }
                                    return;
                                }
                                Ok(Ok(DaemonRemoteEvent {
                                    event: "desktop_local_projects_resync".into(),
                                    payload: serde_json::Value::Null,
                                }))
                            },
                            received = events.recv() => Ok(received),
                        };
                        let received = match received {
                            Ok(received) => received,
                            Err(read) => {
                                if matches!(read, Ok(0) | Err(_)) {
                                    if let Some(stream) = desktop_stream.take() {
                                        stream.close().await;
                                    }
                                    drop(desktop_profile_lock_guard.take());
                                    if let Some(guard) = browser_sync_attach.take() {
                                        Box::pin(guard.detach()).await;
                                    }
                                }
                                line.clear();
                                continue;
                            }
                        };
                        let event = match received {
                            Ok(event) => event,
                            // Frames were dropped for this subscriber: its panel reloads the
                            // snapshot instead of silently missing a change.
                            Err(broadcast::error::RecvError::Lagged(_)) => {
                                panel_resync_event("desktopEventsLagged")
                            }
                            Err(broadcast::error::RecvError::Closed) => {
                                if let Some(guard) = browser_sync_attach.take() {
                                    Box::pin(guard.detach()).await;
                                }
                                return;
                            }
                        };
                        let Ok(mut line) = serde_json::to_string(&event) else {
                            continue;
                        };
                        line.push('\n');
                        if write_half.write_all(line.as_bytes()).await.is_err()
                            || write_half.flush().await.is_err()
                        {
                            if let Some(guard) = browser_sync_attach.take() {
                                Box::pin(guard.detach()).await;
                            }
                            return;
                        }
                    }
                }
                Ok(DaemonRequest::UpgradeBinary { new_binary_path }) => {
                    self.handle_upgrade_binary(new_binary_path).await
                }
                Ok(DaemonRequest::PrepareHandover) => {
                    #[cfg(unix)]
                    {
                        match self.prepare_handover_shared().await {
                            Ok((legacy_path, active_sessions, listener)) => {
                                let legacy_path_str = legacy_path.to_string_lossy().into_owned();
                                Arc::clone(self).spawn_legacy_listener(listener);
                                Arc::clone(self).abandon_handover_if_never_transferred();
                                DaemonResponse::PrepareHandoverOk {
                                    legacy_socket_path: legacy_path_str,
                                    active_sessions,
                                }
                            }
                            Err(e) => handover_failure_response(None, e),
                        }
                    }
                    #[cfg(not(unix))]
                    {
                        DaemonResponse::HandoverRejected {
                            reason: "Handover is only supported on Unix platforms".to_string(),
                        }
                    }
                }
                #[cfg(unix)]
                Ok(DaemonRequest::TransferSessions { handover_socket_path }) => {
                    let status = self.handover_manager.status();
                    if status != crate::daemon::handover::HandoverStatus::Prepared {
                        // Exporting pauses every reader: without a prepared handover nothing would
                        // ever commit or abort it, and every session would freeze here.
                        handover_failure_response(None, format!("Cannot transfer sessions in state {status:?}"))
                    } else {
                        crate::daemon::handover_request::note_transfer_started();
                        self.export_input_ack_snapshots().await;
                        if let Err(e) = self.persist_remote_sessions_at(self.remote_sessions_path.clone()).await {
                            daemon_error(format!("Failed to persist remote sessions before handover: {e}"))
                        } else {
                            let path = std::path::PathBuf::from(handover_socket_path);
                            match crate::daemon::handover_socket::connect_handover_socket(&path) {
                                Ok((stream, _creds)) => {
                                    let sessions = self.terminal_service.pty_manager().list_sessions();
                                    let requested = sessions.len();
                                    let mut count = 0;
                                    let mut failures: Vec<String> = Vec::new();
                                    let transfer_id = uuid::Uuid::new_v4().to_string();
                                    let mut seq = 1;
                                    for session_id in sessions {
                                        // A session dropped here dies when this predecessor retires: it
                                        // has already promised the successor a handover, and nothing
                                        // downstream can recover a session that was never sent. Name
                                        // every casualty instead of silently skipping it.
                                        match self.terminal_service.pty_manager().export_session_off_runtime(&session_id).await {
                                            Ok(export) => {
                                                self.handover_manager.note_transferred_local(&session_id);
                                                // The successor can only take ownership of a session
                                                // with the record that proves who owns it, so the
                                                // owner's own record travels with the export. A
                                                // session exported without one is refused by the
                                                // successor, which keeps it here instead of losing it.
                                                let owner = {
                                                    let metadata = self.session_metadata.read();
                                                    metadata.get(&session_id)
                                                        .and_then(|meta| serde_json::to_value(meta).ok())
                                                };
                                                if owner.is_none() {
                                                    tracing::error!(
                                                        session_id = %session_id,
                                                        "No authoritative owner record for this session; the successor will refuse it"
                                                    );
                                                }
                                                match crate::daemon::handover_socket::send_session(&stream, &transfer_id, seq, export, owner) {
                                                    Ok(()) => {
                                                        count += 1;
                                                        seq += 1;
                                                        #[cfg(feature = "local-split-qa")]
                                                        crate::daemon::qa_producers::note_predecessor_export_off_runtime(
                                                            ferryx_foundation::qa_barrier::active_channel().as_ref(),
                                                            &session_id,
                                                        )
                                                        .await;
                                                    }
                                                    Err(error) => {
                                                        // Not the successor's: it stays out of the decision's inventory.
                                                        self.handover_manager.forget_transferred_local(&session_id);
                                                        tracing::error!(
                                                            session_id = %session_id,
                                                            %error,
                                                            "Failed to send a session to the successor; it will not survive this handover"
                                                        );
                                                        failures.push(format!("{session_id}: send failed: {error}"));
                                                    }
                                                }
                                            }
                                            Err(error) => {
                                                tracing::error!(
                                                    session_id = %session_id,
                                                    %error,
                                                    "Failed to export a session for handover; it will not survive this handover"
                                                );
                                                failures.push(format!("{session_id}: export failed: {error}"));
                                            }
                                        }
                                    }
                                    // A TRANSFER_DONE that never reached the candidate leaves it
                                    // without a complete transfer: record it, skip the authority
                                    // offer on the broken stream, and answer an error below so the
                                    // candidate aborts and this predecessor keeps serving.
                                    let done = send_transfer_done_recorded(&stream, &transfer_id, seq, &mut failures);
                                    if done {
                                        // Authority transfer (todo 8): the candidate keeps this stream
                                        // open and asks for the public listeners and lock fds once it
                                        // has adopted the sessions, before it sends CommitHandover. The
                                        // answer carries duplicates only; this daemon keeps serving on
                                        // its own copies until its commit decision is written. A
                                        // candidate that closes the stream without asking (a pre-plan
                                        // v5 successor) gets nothing.
                                        match self.handover_manager.authority_sources() {
                                            Ok(sources) => {
                                                #[cfg(feature = "local-split-qa")]
                                                let transfer_fault = crate::daemon::qa_producers::armed_transfer_fault();
                                                ferryx_foundation::task::spawn_blocking(move || {
                                                    #[cfg(feature = "local-split-qa")]
                                                    let mut sources = sources;
                                                    // QA only: todo 8's authority-transfer failure
                                                    // variants, armed by the runner for this handover.
                                                    // The stray listener lives until the send is done.
                                                    #[cfg(feature = "local-split-qa")]
                                                    let stray_path = get_runtime_dir().join(format!("qa-stray-{}.sock", std::process::id()));
                                                    #[cfg(feature = "local-split-qa")]
                                                    let _stray = match transfer_fault {
                                                        Some(fault) => match crate::daemon::qa_producers::apply_transfer_fault(
                                                            fault,
                                                            &mut sources,
                                                            &get_lock_path(),
                                                            &stray_path,
                                                        ) {
                                                            Ok(stray) => {
                                                                tracing::warn!(?fault, "QA transfer fault applied to the authority");
                                                                stray
                                                            }
                                                            Err(error) => {
                                                                tracing::warn!(%error, ?fault, "QA transfer fault could not be applied; authority not served");
                                                                return;
                                                            }
                                                        },
                                                        None => None,
                                                    };
                                                    // The authority request is read with the request's
                                                    // own TTL as its bound; without one the worker could
                                                    // block forever, so a failure ends this request.
                                                    if let Err(error) = stream.set_read_timeout(Some(Duration::from_millis(
                                                        crate::daemon::handover_request::REQUEST_TTL_MS,
                                                    ))) {
                                                        tracing::warn!(%error, "Authority request not served: could not bound its read with a timeout");
                                                        return;
                                                    }
                                                    match crate::daemon::handover_socket::serve_authority_request(&stream, sources) {
                                                        Ok(()) => tracing::info!("Sent authority descriptors to the handover candidate"),
                                                        Err(crate::daemon::handover_socket::HandoverSocketError::Wire(
                                                            crate::daemon::handover_wire::HandoverWireError::Closed,
                                                        )) => {}
                                                        Err(error) => tracing::warn!(%error, "Authority request was not served"),
                                                    }
                                                    #[cfg(feature = "local-split-qa")]
                                                    if _stray.is_some() {
                                                        let _ = std::fs::remove_file(&stray_path);
                                                    }
                                                });
                                            }
                                            Err(error) => tracing::warn!(%error, "No authority descriptors to offer the handover candidate"),
                                        }
                                    }
                                    // The gap between what this predecessor was asked for and what it
                                    // could actually export is the shape of a lossy handover.
                                    if !failures.is_empty() {
                                        tracing::error!(
                                            requested,
                                            transferred = count,
                                            lost = failures.len(),
                                            casualties = %failures.join("; "),
                                            "Handover will lose sessions: they could not be exported or sent"
                                        );
                                    }
                                    transfer_sessions_reply(done, count, requested, &failures)
                                }
                                Err(e) => daemon_error(format!("Failed to connect to handover socket: {e}")),
                            }
                        }
                    }
                }
                #[cfg(not(unix))]
                Ok(DaemonRequest::TransferSessions { .. }) => DaemonResponse::HandoverRejected {
                    reason: "Session transfer unsupported on non-Unix".to_string(),
                },
                Ok(DaemonRequest::CommitHandover { .. }) => {
                    let manager = Arc::clone(&self.handover_manager);
                    let service = Arc::clone(&self.terminal_service);
                    // Injected reply loss (tests / QA): before the decision is recorded the
                    // predecessor keeps serving; after it, the decision alone settles ownership.
                    let fault = manager.commit_fault();
                    if fault == Some(crate::daemon::handover::CommitFault::DropReplyBeforeRecord) {
                        tracing::warn!("Injected fault: CommitHandoverOk dropped before the decision");
                        break;
                    }
                    // A committed v5 predecessor exits once this handler has released the
                    // transferred sessions and the vault writer and written its answer (or given
                    // up): the sender is dropped at the end of this request.
                    commit_reply_sent = Some(manager.expect_commit_reply());
                    match ferryx_foundation::blocking::run_blocking(move || {
                        manager.commit_handover(&service).map_err(ferryx_foundation::ipc_error::IpcError::internal)
                    }).await {
                        Ok(()) if fault == Some(crate::daemon::handover::CommitFault::DropReplyAfterRecord) => {
                            tracing::warn!("Injected fault: CommitHandoverOk dropped after the decision");
                            let cron = self.hand_over_cron();
                            self.release_transferred_locals().await;
                            // Boxed, like every vault await this branch added to this loop: an
                            // inline vault future here deepens `handle_client`'s layout past
                            // rustc's query depth limit in the integration-test crates.
                            Box::pin(self.vault.drain_revocations()).await;
                            // The decision already transferred ownership: the vault is the
                            // successor's, so this generation must let go of the writer lock
                            // before it stops answering.
                            self.vault.drain_for_handover().await;
                            cron.await;
                            // Pause daemon browser sync, close `BrowserLibrary`, and release
                            // `sync.lock` before closing `registry.sqlite`.
                            Box::pin(self.browser_sync.pause_for_handover()).await;
                            // Flush WAL and release `registry.lock` so the successor can open
                            // `<data>/browser/registry.sqlite` without contention.
                            Box::pin(self.browser_registry.close_for_handover()).await;
                            break;
                        }
                        Ok(()) => {
                            let cron = self.hand_over_cron();
                            self.release_transferred_locals().await;
                            Box::pin(self.vault.drain_revocations()).await;
                            // Drain and release `broker.lock` before the successor is told the
                            // commit landed: it retries the lock for up to ten seconds, and no
                            // two generations may ever write `vault.db` or the audit chain.
                            self.vault.drain_for_handover().await;
                            cron.await;
                            // Pause daemon browser sync, close `BrowserLibrary`, and release
                            // `sync.lock` before closing `registry.sqlite`.
                            Box::pin(self.browser_sync.pause_for_handover()).await;
                            // Flush WAL and release `registry.lock` before answering
                            // `CommitHandoverOk` so the successor opens `registry.sqlite` cleanly.
                            Box::pin(self.browser_registry.close_for_handover()).await;
                            #[cfg(all(unix, feature = "local-split-qa"))]
                            crate::daemon::qa_producers::note_authority_stage("predecessor-committed", &self.handover_manager).await;
                            DaemonResponse::CommitHandoverOk
                        }
                        Err(e) => handover_failure_response(None, e.to_string()),
                    }
                }
                Ok(DaemonRequest::ReleaseRetainedSession { session_id }) => {
                    Box::pin(self.release_retained_session(&session_id)).await
                }
                Ok(DaemonRequest::AbortHandover) => {
                    // `abort_handover` writes the decision transaction with create_new + fsync +
                    // rename + parent-directory fsync, so it is offloaded exactly like the commit
                    // path above instead of stalling a worker of the runtime that serves this loop.
                    let manager = Arc::clone(&self.handover_manager);
                    match ferryx_foundation::blocking::run_blocking(move || {
                        manager.abort_handover().map_err(ferryx_foundation::ipc_error::IpcError::internal)
                    }).await {
                        Ok(()) => {
                            self.handover_manager.clear_transferred_locals();
                            // An aborted handover returns ownership to this daemon. If the vault
                            // broker was drained or is degraded while this process owns the
                            // broker, re-acquire `broker.lock` and restore `vaultBrokerV1` before
                            // answering `AbortHandoverOk`.
                            if !self.vault.is_ready()
                                && (self.vault.has_restart_target()
                                    || crate::vault::broker_starts_in_this_process())
                            {
                                self.vault.restart_after_abort().await;
                            }
                            if let Err(error) =
                                Box::pin(self.browser_registry.reopen_after_abort()).await
                            {
                                tracing::warn!(
                                    %error,
                                    "Could not reopen browser registry after AbortHandover"
                                );
                            }
                            Box::pin(self.browser_sync.resume_after_abort()).await;
                            #[cfg(all(unix, feature = "local-split-qa"))]
                            crate::daemon::qa_producers::note_authority_stage("predecessor-aborted", &self.handover_manager).await;
                            let resumed = self
                                .terminal_service
                                .pty_manager()
                                .resume_paused_readers();
                            tracing::warn!(
                                resumed_count = resumed,
                                "Predecessor resumed serving {resumed} exported session(s) after AbortHandover"
                            );
                            DaemonResponse::AbortHandoverOk
                        }
                        Err(e) => daemon_error(e.to_string()),
                    }
                }
                Ok(DaemonRequest::UploadClipboardImage { file_name, data }) => {
                    match crate::clipboard_image::save_paste_file(&file_name, &data) {
                        Ok(path) => DaemonResponse::UploadClipboardImageOk {
                            remote_path: path.to_string_lossy().into_owned(),
                            byte_length: data.len(),
                        },
                        Err(e) => daemon_error(e.message),
                    }
                }
                Ok(DaemonRequest::SubscribeDag { workspace_id, project_path, paired }) => {
                    let mut resp_json = serde_json::to_string(&DaemonResponse::SubscribeDagOk).unwrap();
                    resp_json.push('\n');
                    if write_half.write_all(resp_json.as_bytes()).await.is_err()
                        || write_half.flush().await.is_err()
                    {
                        return;
                    }
                    match paired {
                        // A paired workspace's journal lives on the remote machine.
                        // Scanning project_path here would read an unrelated local
                        // directory that happens to share the name, or nothing at all.
                        Some(binding) => {
                            self.serve_paired_dag_stream(&mut reader, &mut write_half, workspace_id, binding).await;
                        }
                        None => {
                            self.serve_dag_stream(&mut reader, &mut write_half, workspace_id, project_path).await;
                        }
                    }
                    return;
                }
                Ok(DaemonRequest::UnsubscribeDag { .. }) => {
                    DaemonResponse::UnsubscribeDagOk
                }
                // Mail is this machine's owner's: a paired peer never reads or sends it.
                Ok(
                    DaemonRequest::Mail { .. }
                        | DaemonRequest::MailStatus
                        | DaemonRequest::SubscribeMail
                        | DaemonRequest::SubscribeMailPassive
                        | DaemonRequest::MailImportLegacy { .. }
                ) if !is_local => {
                    DaemonResponse::Error {
                        message: "Mail is available only over the local owner socket".into(),
                        code: Some("MAIL_LOCAL_ONLY".into()),
                        details: None,
                    }
                }
                Ok(DaemonRequest::Mail { method, args }) => {
                    match crate::daemon::mail_service::call(&method, args).await {
                        Ok(value) => DaemonResponse::MailOk { value },
                        Err(error) => DaemonResponse::Error {
                            message: error.message,
                            code: Some(error.code.to_string()),
                            details: error.details,
                        },
                    }
                }
                Ok(DaemonRequest::MailImportLegacy { plain_copy, legacy_key }) => {
                    match crate::daemon::mail_service::import_legacy(plain_copy, legacy_key).await {
                        Ok(value) => DaemonResponse::MailOk { value },
                        Err(error) => DaemonResponse::Error {
                            message: error.message,
                            code: Some(error.code.to_string()),
                            details: error.details,
                        },
                    }
                }
                Ok(DaemonRequest::SubscribeGrid { session_id, cols, rows }) => {
                    if !is_local {
                        daemon_error("Grid subscription requires local owner socket")
                    } else {
                        let hub = self.terminal_service.output_hub();
                        let Some(mut output) = hub.subscribe_grid_updates(&session_id) else {
                            if let Ok(mut json) = serde_json::to_vec(&daemon_error("Session not found")) {
                                json.push(b'\n');
                                let _ = write_half.write_all(&json).await;
                                let _ = write_half.flush().await;
                            }
                            return;
                        };
                        let _grid_guard = self.stream_attachments.track_grid(self, &session_id);
                        let mut subscriber = crate::remote::mirror::GridSubscriber::new(cols, rows);
                        let Ok(mut ok) = serde_json::to_vec(&DaemonResponse::SubscribeGridOk) else { return; };
                        ok.push(b'\n');
                        if write_half.write_all(&ok).await.is_err() { return; }
                        let mut control = String::new();
                        // The output stream closed after output this subscriber has not seen yet.
                        let mut closed = false;
                        // Interactive-first + ~60 FPS coalescing window: the first chunk after an
                        // idle gap sends immediately (0 ms added latency), while continuous PTY
                        // bursts coalesce to one JSON grid frame per 16 ms instead of 500-3,000+ FPS.
                        const GRID_FRAME_INTERVAL: std::time::Duration =
                            std::time::Duration::from_millis(16);
                        loop {
                            let frame = match hub.grid_frame(&session_id, &mut subscriber) {
                                Ok(frame) => frame,
                                Err(_) => return,
                            };
                            let Ok(mut json) = serde_json::to_vec(&frame) else { return; };
                            json.push(b'\n');
                            if write_half.write_all(&json).await.is_err() || write_half.flush().await.is_err() { return; }
                            let last_frame_sent = tokio::time::Instant::now();
                            if closed { return; }
                            control.clear();
                            let mut resized = false;
                            tokio::select! {
                                read = reader.read_line(&mut control) => {
                                    if !matches!(read, Ok(n) if n > 0) { return; }
                                    let Ok(size) = serde_json::from_str::<crate::daemon::protocol::GridResize>(&control) else { return; };
                                    subscriber.resize(size.cols, size.rows);
                                    resized = true;
                                }
                                chunk = output.recv() => {
                                    match chunk {
                                        // Output already queued is folded into the same frame: the
                                        // mirror holds it all, so one frame covers the burst.
                                        Ok(_) => loop {
                                            match output.try_recv() {
                                                Ok(_) => {}
                                                Err(tokio::sync::broadcast::error::TryRecvError::Empty) => break,
                                                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => subscriber.invalidate(),
                                                Err(tokio::sync::broadcast::error::TryRecvError::Closed) => {
                                                    closed = true;
                                                    break;
                                                }
                                            }
                                        },
                                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => subscriber.invalidate(),
                                        Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                                    }
                                }
                            }
                            if !resized && !closed {
                                let deadline = last_frame_sent + GRID_FRAME_INTERVAL;
                                if tokio::time::Instant::now() < deadline {
                                    loop {
                                        control.clear();
                                        tokio::select! {
                                            biased;
                                            read = reader.read_line(&mut control) => {
                                                if !matches!(read, Ok(n) if n > 0) { return; }
                                                let Ok(size) = serde_json::from_str::<crate::daemon::protocol::GridResize>(&control) else { return; };
                                                subscriber.resize(size.cols, size.rows);
                                                break;
                                            }
                                            chunk = output.recv() => {
                                                match chunk {
                                                    Ok(_) => {}
                                                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => subscriber.invalidate(),
                                                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                                                        closed = true;
                                                        break;
                                                    }
                                                }
                                            }
                                            _ = tokio::time::sleep_until(deadline) => break,
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                Ok(DaemonRequest::MailStatus) => {
                    let status = crate::daemon::mail_service::status().await;
                    DaemonResponse::MailStatusOk {
                        configured: status.configured,
                        opened: status.opened,
                    }
                }
                Ok(DaemonRequest::SubscribeMail) => {
                    let events = match crate::daemon::mail_service::ensure_open().await {
                        Ok(events) => events,
                        Err(error) => {
                            let refusal = DaemonResponse::Error {
                                message: error.message,
                                code: Some(error.code.to_string()),
                                details: error.details,
                            };
                            if let Ok(mut json) = serde_json::to_string(&refusal) {
                                json.push('\n');
                                let _ = write_half.write_all(json.as_bytes()).await;
                                let _ = write_half.flush().await;
                            }
                            return;
                        }
                    };
                    let mut ok = serde_json::to_string(&DaemonResponse::SubscribeMailOk).unwrap_or_default();
                    ok.push('\n');
                    if write_half.write_all(ok.as_bytes()).await.is_err() || write_half.flush().await.is_err() {
                        return;
                    }
                    self.serve_mail_stream(&mut reader, &mut write_half, events.subscribe()).await;
                    return;
                }
                Ok(DaemonRequest::SubscribeMailPassive) => {
                    let mut ok = serde_json::to_string(&DaemonResponse::SubscribeMailOk).unwrap_or_default();
                    ok.push('\n');
                    if write_half.write_all(ok.as_bytes()).await.is_err() || write_half.flush().await.is_err() {
                        return;
                    }
                    self.serve_mail_stream_passive(&mut reader, &mut write_half).await;
                    return;
                }
                Ok(DaemonRequest::VaultStatusV1) => DaemonResponse::VaultStatusV1Ok {
                    status: self.vault.status(),
                },
                Ok(DaemonRequest::VaultOwnerV1 { op }) => {
                    // Boxed at the call site, like the machine-session arms below: the vault
                    // future only has to be opaque to `handle_client`'s layout, which otherwise
                    // overflows rustc's query depth limit in the integration-test crates.
                    let owner = async {
                        let remote_approvals = self.remote_state.remote_approvals();
                        if let Some(remote_res) = Box::pin(
                            ferryx_remote_gateway::remote::remote_approval::try_dispatch_owner_op(
                                remote_approvals.as_ref(),
                                &self.vault,
                                &op,
                                Some(&self.paired_hosts),
                            ),
                        )
                        .await
                        {
                            return remote_res;
                        }
                        Box::pin(self.vault.owner_with_paired_hosts(
                            uuid::Uuid::new_v4().to_string(),
                            op,
                            Some(self.paired_hosts.clone()),
                        ))
                        .await
                    };
                    match Box::pin(owner).await {
                        Ok(result) => DaemonResponse::VaultOwnerV1Ok { result },
                        Err(error) => {
                            let (message, code, details) = error.to_daemon_error();
                            DaemonResponse::Error {
                                message,
                                code,
                                details,
                            }
                        }
                    }
                }
                Ok(DaemonRequest::Shutdown) => {
                    tracing::info!("Daemon shutdown requested over the control socket");
                    match self.persist_remote_sessions_at(self.remote_sessions_path.clone()).await {
                        Ok(()) => {
                            crate::hub_runtime::settle_cron_before_exit().await;
                            std::process::exit(0)
                        }
                        Err(message) => daemon_error(message),
                    }
                }
                Ok(DaemonRequest::AgentControl { mut request, host_id, supervisor_fence, supervisor_account, supervisor_id }) => {
                    // A child a vault-off pane spawns without naming a parent is recorded below the
                    // caller's own pane, so it stays in the caller's reach (B2-5).
                    if let (
                        crate::agent_control::AgentControlOp::Spawn { parent_session_id: parent @ None, .. },
                        Some(own),
                    ) = (&mut request, vault_own.as_ref())
                    {
                        *parent = Some(own.clone());
                    }
                    // Each layer boxed: an inline layer holds the future it wraps, and the frame
                    // would double per layer past the worker stack (A16).
                    let serve = Box::pin(async {
                        // A card answer mutates the hosted bot's hub; the fence below keeps
                        // its own per-pane meaning of `supervisorId`.
                        #[cfg(feature = "hub")]
                        if crate::remote::server::agent_control_service::is_recovery_card_answer(&request) {
                            if let Err(failure) = crate::hub_runtime::require_hosted_bot_async(
                                Some(&self.remote_state),
                                supervisor_id.as_deref(),
                                crate::hub_runtime::AbsentBot::Hosted,
                            )
                            .await
                            {
                                return DaemonResponse::Error {
                                    message: failure.message.clone(),
                                    code: Some(failure.code.clone()),
                                    details: Some(failure.to_json()),
                                };
                            }
                        }
                        match crate::agent_control::fence::SupervisorFence::from_wire_for(supervisor_fence, supervisor_account, supervisor_id) {
                            Err(refusal) => crate::remote::server::agent_control_service::fence_response(&refusal),
                            Ok(fence) => {
                                // A recovery card is answered by this daemon's scheduler wherever its
                                // session lives: it is not a prompt in any pane.
                                if let Some(handled) =
                                    crate::remote::server::agent_control_service::recovery_card_answer(&request).await
                                {
                                    match handled {
                                        Ok(result) => DaemonResponse::AgentControlOk { result },
                                        Err(error) => crate::remote::server::agent_control_service::error_response(error),
                                    }
                                } else {
                                    match host_id {
                                        None => {
                                            crate::remote::server::agent_control_service::handle_fenced(
                                                &self.remote_state,
                                                request,
                                                fence,
                                            )
                                            .await
                                        }
                                        // One execute, on the caller's request id. A lost answer stays
                                        // outcome-unknown and is not issued again.
                                        Some(host_id) => {
                                            crate::remote::server::agent_control_service::forward_daemon(
                                                &self.remote_state,
                                                &self.paired_hosts,
                                                host_id,
                                                request,
                                                fence,
                                            )
                                            .await
                                        }
                                    }
                                }
                            }
                        }
                    });
                    // A request this daemon's own process sent (the hub launching or resuming its
                    // panes, the scheduler opening the pane of an agent job assigned here), known
                    // from the connection's peer: only such a request starts a role pane.
                    let this_daemon = crate::daemon::role_panes::is_this_daemon(origin);
                    let serve = Box::pin(async {
                        if this_daemon {
                            crate::daemon::role_panes::from_this_daemon(serve).await
                        } else {
                            serve.await
                        }
                    });
                    // A pane spawned on a vault-off pane's behalf is vault-off too.
                    let serve = Box::pin(async {
                        if barred {
                            crate::daemon::session_service::VAULT_BARRED_CALLER
                                .scope((), serve)
                                .await
                        } else {
                            serve.await
                        }
                    });
                    if long_poll_ask {
                        // Dropping the pending ask runs its caller guard: the caller is marked
                        // detached and a non-secret question falls back to the idle mailbox.
                        tokio::select! {
                            resp = serve => resp,
                            _ = wait_for_disconnect(&mut reader) => {
                                caller_gone = true;
                                daemon_error("Ask caller disconnected")
                            }
                            _ = abort_rx.recv() => {
                                caller_gone = true;
                                daemon_error("Daemon handover aborted the ask connection")
                            }
                        }
                    } else {
                        serve.await
                    }
                }
                Ok(DaemonRequest::Browser {
                    browser_id,
                    command,
                    params,
                    host_id,
                    document_generation,
                    browser_instance_id,
                    desktop_epoch,
                    lease_epoch,
                    device_id,
                    connection_id,
                }) => {
                    match host_id {
                        // This machine's own backend, the same one the remote UI drives.
                        None => {
                            let ctx = crate::remote::browser_backend::BrowserCommandContext {
                                browser_id,
                                command,
                                params,
                                document_generation,
                                browser_instance_id,
                                desktop_epoch,
                                lease_epoch,
                                device_id,
                                connection_id,
                            };
                            match self.remote_state.browser_backend().execute_command(ctx).await {
                                Ok(result) => DaemonResponse::BrowserOk {
                                    result: serde_json::to_value(result)
                                        .unwrap_or(serde_json::Value::Null),
                                },
                                Err(error) => {
                                    crate::remote::browser_command_service::browser_error_response(
                                        error,
                                    )
                                }
                            }
                        }
                        // One command on a paired host, through the same relay route the remote
                        // UI uses. A lost answer is outcome-unknown and is not issued again.
                        // Driver lease calls (`browser driver claim|release|heartbeat --host`)
                        // go through the lease service, which builds their fencing context.
                        Some(host_id) if command == "driverClaim" => {
                            crate::remote::browser_command_service::claim_driver(
                                &self.paired_hosts,
                                host_id,
                                browser_id,
                            )
                            .await
                        }
                        Some(host_id)
                            if command == "driverRelease" || command == "driverHeartbeat" =>
                        {
                            let number = |value: Option<String>| value.and_then(|v| v.parse().ok());
                            let lease = crate::daemon::browser_command::BrowserLeaseFields {
                                lease_epoch: number(lease_epoch),
                                device_id,
                                connection_id,
                                browser_instance_id,
                                desktop_epoch: number(desktop_epoch),
                                document_generation: number(document_generation),
                            };
                            if command == "driverRelease" {
                                crate::remote::browser_command_service::release_driver(
                                    &self.paired_hosts,
                                    host_id,
                                    browser_id,
                                    lease,
                                )
                                .await
                            } else {
                                crate::remote::browser_command_service::heartbeat_driver(
                                    &self.paired_hosts,
                                    host_id,
                                    browser_id,
                                    lease,
                                )
                                .await
                            }
                        }
                        Some(host_id) => {
                            crate::remote::browser_command_service::forward_browser(
                                &self.remote_state,
                                &self.paired_hosts,
                                host_id,
                                crate::remote::browser_backend::BrowserCommandContext {
                                    browser_id,
                                    command,
                                    params,
                                    document_generation,
                                    browser_instance_id,
                                    desktop_epoch,
                                    lease_epoch,
                                    device_id,
                                    connection_id,
                                },
                            )
                            .await
                        }
                    }
                }
                Ok(DaemonRequest::BrowserAgentForward {
                    host_id,
                    request,
                    is_agent,
                    controller_auth,
                }) => {
                    Box::pin(crate::remote::browser_command_service::forward_browser_agent(
                        &self.remote_state,
                        &self.paired_hosts,
                        host_id,
                        request,
                        is_agent,
                        controller_auth,
                    ))
                    .await
                }
                Ok(DaemonRequest::BrowserListAll { controller_auth }) => {
                    Box::pin(crate::remote::browser_command_service::list_all_browsers(
                        &self.remote_state,
                        &self.paired_hosts,
                        controller_auth,
                    ))
                    .await
                }
                Ok(DaemonRequest::BrowserLoginSend {
                    browser_id,
                    target_host,
                }) => {
                    match Box::pin(
                        self.remote_state
                            .login_handoff()
                            .send_login(&browser_id, &target_host),
                    )
                    .await
                    {
                        Ok(result) => match serde_json::to_value(&result) {
                            Ok(result) => DaemonResponse::BrowserLoginSendOk { result },
                            Err(error) => daemon_error(format!(
                                "failed to serialize login handoff result: {error}"
                            )),
                        },
                        Err(error) => DaemonResponse::Error {
                            message: error.to_string(),
                            code: Some(error.code().to_owned()),
                            details: None,
                        },
                    }
                }
                Ok(DaemonRequest::BrowserRegistryGet { since }) => {
                    match Box::pin(self.browser_registry.get(since)).await {
                        Ok(snapshot) => DaemonResponse::BrowserRegistryGetOk { snapshot },
                        Err(error) => {
                            let (message, code, details) = error.to_daemon_error();
                            DaemonResponse::Error {
                                message,
                                code,
                                details,
                            }
                        }
                    }
                }
                Ok(DaemonRequest::BrowserRegistryApply { ops, base_revision }) => {
                    let announces_lock_aware = ops.iter().any(|op| {
                        matches!(
                            op,
                            crate::daemon::protocol::BrowserRegistryOp::SetAppSeen {
                                state: crate::daemon::protocol::AppSeenState::Aware
                            }
                        )
                    });
                    let touches_app_seen = ops.iter().any(|op| {
                        matches!(op, crate::daemon::protocol::BrowserRegistryOp::SetAppSeen { .. })
                    });
                    match Box::pin(self.browser_registry.apply(ops, base_revision)).await {
                        Ok(result) => {
                            if announces_lock_aware {
                                announced_profile_lock = true;
                            }
                            if touches_app_seen {
                                Box::pin(self.browser_sync.refresh_old_app_pause()).await;
                            }
                            DaemonResponse::BrowserRegistryApplyOk { result }
                        }
                        Err(error) => {
                            let (message, code, details) = error.to_daemon_error();
                            DaemonResponse::Error {
                                message,
                                code,
                                details,
                            }
                        }
                    }
                }
                Ok(DaemonRequest::BrowserProfileHandover { profile_id }) => {
                    if !is_local {
                        DaemonResponse::Error {
                            code: Some("PERMISSION_DENIED".into()),
                            message: "Browser profile handover over daemon socket is local-only"
                                .into(),
                            details: None,
                        }
                    } else if let Some(headless) = self.remote_state.headless_browser() {
                        match headless.request_profile_handover(&profile_id).await {
                            Ok(result) => DaemonResponse::BrowserProfileHandoverOk { result },
                            Err(error) => {
                                crate::remote::browser_command_service::browser_error_response(
                                    error,
                                )
                            }
                        }
                    } else {
                        DaemonResponse::BrowserProfileHandoverOk {
                            result: crate::daemon::protocol::ProfileHandoverResult::HandedOver {
                                profile_id,
                                closed_browser_ids: Vec::new(),
                                closed_tab_ids: Vec::new(),
                            },
                        }
                    }
                }
                Ok(DaemonRequest::BrowserSyncCall { op }) => {
                    if !is_local {
                        DaemonResponse::Error {
                            code: Some("PERMISSION_DENIED".into()),
                            message: "Browser sync over daemon socket is local-only".into(),
                            details: None,
                        }
                    } else {
                        match Box::pin(self.browser_sync.handle_sync_op(op)).await {
                            Ok(value) => DaemonResponse::BrowserSyncCallOk { value },
                            Err(error) => DaemonResponse::Error {
                                message: error.message,
                                code: Some(error.code.to_string()),
                                details: error.details,
                            },
                        }
                    }
                }
                Ok(DaemonRequest::BrowserLibraryCall { op }) => {
                    if !is_local {
                        DaemonResponse::Error {
                            code: Some("PERMISSION_DENIED".into()),
                            message: "Browser library over daemon socket is local-only".into(),
                            details: None,
                        }
                    } else {
                        match Box::pin(self.browser_sync.handle_library_op(op)).await {
                            Ok(value) => DaemonResponse::BrowserLibraryCallOk { value },
                            Err(error) => DaemonResponse::Error {
                                message: error.message,
                                code: Some(error.code.to_string()),
                                details: error.details,
                            },
                        }
                    }
                }
                Ok(DaemonRequest::HostCapabilities { host_id }) => {
                    crate::remote::browser_command_service::forward_capabilities(
                        &self.paired_hosts,
                        host_id,
                    )
                    .await
                }
                Err(e) => daemon_error(format!("Malformed request: {e}"),),
            };
            drop(legacy_route_guard);
            if caller_gone {
                break;
            }
            if barred_listing {
                resp = vault_barred_listing(resp, vault_scope.as_ref());
            }
            #[cfg(feature = "hub")]
            if let Some(failure) = crate::hub_runtime::admission_override() {
                resp = DaemonResponse::Error {
                    message: failure.message.clone(),
                    code: Some(failure.code.clone()),
                    details: Some(failure.to_json()),
                };
            }

            response_buf.clear();
            serde_json::to_writer(&mut response_buf, &resp).unwrap();
            response_buf.push(b'\n');
            let written = write_half.write_all(&response_buf).await;
            response_buf.shrink_to(CONNECTION_BUFFER_RETAIN);
            if written.is_err() {
                break;
            }
            let _ = write_half.flush().await;
            if matches!(resp, DaemonResponse::ProtocolMismatch { .. }) {
                break;
            }
            if let Some(sent) = commit_reply_sent.take() {
                let _ = sent.send(());
            }
            if should_check_retirement {
                self.handover_manager
                    .check_retirement_if_empty(&self.terminal_service);
            }
            #[cfg(feature = "test-support")]
            if is_close {
                if let Some(park) = self.close_park.get() {
                    park.0.notify_one();
                    park.1.notified().await;
                }
            }
            // Dropping the last guard re-checks the retirement predicate (handover.rs).
            drop(retirement_guard);
                }
            }
        }
    }

    /// The pane gates of one request: what a vault-off pane may not do, an answer a pane may not
    /// give, and the owner's decisions (`owner_decision`, `mail_owner_method`) a pane process
    /// may not make. Returns the refusal, if any, and what a vault-off caller's listing is cut to.
    async fn pane_gates(
        &self,
        origin: crate::daemon::supervisor_peer::PeerOrigin,
        request: Option<&DaemonRequest>,
        is_local: bool,
        owner_decision: bool,
        mail_owner_method: Option<(String, &'static str)>,
    ) -> PaneGates {
        // A vault-off pane gets only what an agent needs for its own work: anything else could
        // type into a permitted pane, read its screen or hand this pane a credential. Standing is
        // read for every request that is not open to such a pane anyway: a pane can be barred
        // (or its process re-parented into one) after the connection opened. A spawn or
        // agent-control request is open, but what it opens inherits the caller's vault-off
        // standing, so that is read for it too.
        let standing_matters = request.is_some_and(|request| {
            !Self::open_to_vault_barred(request, None)
                || Self::lists_sessions_to_vault_barred(request)
                || matches!(
                    request,
                    DaemonRequest::Spawn { .. } | DaemonRequest::AgentControl { .. }
                )
        });
        let barred = standing_matters && self.peer_is_vault_barred(origin).await;
        // A pane's own core tool call (decision 3): its credential names a pane session, and the
        // caller runs in that session's pane. Only that call passes the pane gates below; every
        // other request of a pane process stays refused.
        let own_pane_tool_call = match request {
            Some(DaemonRequest::SupervisorRequestV1 { envelope, .. }) if is_local => {
                self.own_pane_tool_call(origin, envelope).await
            }
            _ => false,
        };
        // What a vault-off caller may reach, from its own verified process: its pane and the
        // panes spawned below it. Unknown reaches nothing.
        let (vault_own, vault_scope) = if barred {
            let gate = self.vault_gate();
            ferryx_foundation::task::spawn_blocking(move || gate.barred_scope(origin))
                .await
                .ok()
                .flatten()
                .unzip()
        } else {
            (None, None)
        };
        let barred_listing = barred && request.is_some_and(Self::lists_sessions_to_vault_barred);
        let vault_refused = barred
            && !own_pane_tool_call
            && request
                .is_some_and(|request| !Self::open_to_vault_barred(request, vault_scope.as_ref()));
        let answer_refusal = match request {
            Some(request) if is_local && !vault_refused => {
                self.answer_caller_refusal(origin, request).await
            }
            _ => None,
        };
        // A request no pane may make is refused the same way to every pane, vault on or off, so
        // clients that read FORBIDDEN (or a mail owner refusal) keep understanding it.
        let refused_to_every_pane = if owner_decision && !own_pane_tool_call {
            self.supervisor_peer_refusal(origin)
                .await
                .map(|message| DaemonResponse::Error {
                    code: Some(crate::daemon::supervisor_peer::FORBIDDEN.into()),
                    message,
                    details: None,
                })
        } else if let Some((method, reason)) = mail_owner_method {
            self.supervisor_peer_refusal(origin).await.map(|peer| {
                let refusal =
                    crate::daemon::mail_service::owner_only_refusal(&method, reason, peer);
                DaemonResponse::Error {
                    code: Some(refusal.code.to_string()),
                    message: refusal.message,
                    details: refusal.details,
                }
            })
        } else {
            None
        };
        let peer_refusal = if vault_refused {
            refused_to_every_pane.or_else(|| {
                Some(DaemonResponse::Error {
                    code: Some("denied".into()),
                    message: "a pane whose vault is off may not make this request".into(),
                    details: None,
                })
            })
        } else if let Some(refused) = answer_refusal {
            Some(DaemonResponse::Error {
                code: Some(crate::daemon::supervisor_peer::FORBIDDEN.into()),
                message: refused.into(),
                details: None,
            })
        } else {
            refused_to_every_pane
        };
        PaneGates {
            peer_refusal,
            barred,
            barred_listing,
            vault_scope,
            vault_own,
        }
    }

    /// Whether `envelope` is a core tool call carrying the credential of the very pane the peer
    /// process runs in (decision 3).
    async fn own_pane_tool_call(
        &self,
        origin: crate::daemon::supervisor_peer::PeerOrigin,
        envelope: &serde_json::Value,
    ) -> bool {
        #[cfg(feature = "hub")]
        {
            if !matches!(
                origin,
                crate::daemon::supervisor_peer::PeerOrigin::Process(_)
            ) {
                return false;
            }
            match crate::hub_runtime::work_credential_pane(envelope).await {
                Some(session) => self.peer_is_in_pane(origin, &session).await,
                None => false,
            }
        }
        #[cfg(not(feature = "hub"))]
        {
            let _ = (origin, envelope);
            false
        }
    }

    /// [`prompt_answer_refusal`] for an answer request, judged by the same pane ancestry that
    /// guards the owner's supervisor decisions. The prompt id an answer names is bound to the
    /// kind of prompt, so reading the kind first cannot be raced into an approval.
    async fn answer_caller_refusal(
        &self,
        origin: crate::daemon::supervisor_peer::PeerOrigin,
        request: &DaemonRequest,
    ) -> Option<&'static str> {
        let (session_id, prompt_id, local) = match request {
            DaemonRequest::AgentPromptAnswer {
                session_id,
                prompt_id,
                ..
            } => (session_id, prompt_id, true),
            DaemonRequest::AgentControl {
                request:
                    crate::agent_control::AgentControlOp::Answer {
                        session_id,
                        prompt_id,
                        ..
                    },
                host_id,
                ..
            } => (session_id, prompt_id, host_id.is_none()),
            _ => return None,
        };
        self.supervisor_peer_refusal(origin).await?;
        let own_pane = local && self.peer_is_in_pane(origin, session_id).await;
        // A prompt that cannot be read here (another host's, or gone) is not known to be a question.
        let question = local
            && crate::remote::server::agent_control_service::prompt_get(
                &self.remote_state,
                session_id,
                None,
            )
            .await
            .ok()
            .flatten()
            .is_some_and(|view| {
                view.prompt_id == *prompt_id
                    && view.kind != crate::daemon::protocol::AgentPromptViewKind::Approval
            });
        prompt_answer_refusal(true, own_pane, question)
    }

    pub fn handle_register_workspace(
        &self,
        workspace_id: &str,
        repo_root: &str,
    ) -> Result<(), String> {
        self.session_service
            .workspace_service
            .register(workspace_id, repo_root)
    }
}
