//! Server side of the frozen control-v1 channel (see daemon/control.rs). Kept in its own file so
//! the data-protocol handler in server.rs stays untouched by control changes.

use super::*;
use crate::daemon::control::{
    self, ControlFailure, ControlReply, ControlRequest, HelloReply, InventoryReply,
    ShutdownDecision, CODE_UPGRADE_UNSUPPORTED,
};

#[cfg(test)]
#[path = "control_wire_tests.rs"]
mod control_wire_tests;

/// Under local-split-qa only: skip binding the control endpoint (todo 12, Q09).
#[cfg(feature = "local-split-qa")]
pub(crate) fn control_disabled_for_qa() -> bool {
    std::env::var("FERRYX_QA_DISABLE_CONTROL").as_deref() == Ok("1")
}

#[cfg(not(feature = "local-split-qa"))]
pub(crate) fn control_disabled_for_qa() -> bool {
    false
}

#[cfg(unix)]
pub(crate) fn control_socket_path() -> PathBuf {
    get_runtime_dir().join(control::CONTROL_SOCKET_FILE)
}

/// Process start time (unix ms), captured the first time the control channel is bound.
fn daemon_start_time_ms() -> u64 {
    static START: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *START.get_or_init(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    })
}

/// This daemon's generation key: the same value owner.json carries
/// (owner_admission::current_generation_key).
fn generation_key() -> Option<String> {
    Some(crate::daemon::owner_admission::current_generation_key())
}

/// What the connection handler must do after its response is written and flushed.
enum AfterFlush {
    Nothing,
    /// Re-check the retirement predicate (RetireWhenIdle).
    CheckRetirement,
    /// Shutdown accepted: hand the exit to the single retirement task.
    Shutdown,
}

impl DaemonServer {
    /// Binds the control endpoint on an ordinary start. Called right after the data listener is
    /// bound, i.e. only while this process holds the daemon locks. A HandoverCandidate never calls
    /// this.
    pub(crate) async fn bind_control_endpoint(self: &Arc<Self>) -> Result<(), String> {
        if control_disabled_for_qa() {
            tracing::warn!("FERRYX_QA_DISABLE_CONTROL=1: control endpoint not bound");
            return Ok(());
        }
        daemon_start_time_ms();
        // Resolve (and cache) the generation key off the workers; Hello reads it synchronously.
        ferryx_foundation::blocking::run_blocking(|| {
            Ok(crate::daemon::owner_admission::current_generation_key())
        })
        .await
        .map_err(|error| format!("Failed to resolve the generation key: {error}"))?;
        self.spawn_control_retirement_task_in(get_runtime_dir());

        #[cfg(unix)]
        {
            let path = control_socket_path();
            use crate::daemon::handover::AuthorityListenerRole;
            // A committed HandoverCandidate serves the control listener it inherited from its
            // predecessor (todo 8) instead of unlinking and re-binding the path.
            let listener = match self
                .handover_manager
                .take_inherited_listener(AuthorityListenerRole::Control)
            {
                Some(inherited) => UnixListener::from_std(inherited)
                    .map_err(|e| format!("Failed to serve the inherited control listener: {e}"))?,
                None => {
                    remove_stale_socket_after_lock(&path)?;
                    let listener = UnixListener::bind(&path).map_err(|e| {
                        format!("Failed to bind control socket at {}: {e}", path.display())
                    })?;
                    validate_safe_ownership_and_type(&path, RuntimeNodeKind::Socket)?;
                    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
                        .map_err(|error| format!("Failed to secure control socket: {error}"))?;
                    listener
                }
            };
            self.note_published_endpoint(&path);
            {
                use std::os::fd::AsRawFd;
                self.handover_manager.register_authority_listener(
                    AuthorityListenerRole::Control,
                    listener.as_raw_fd(),
                )?;
            }
            let server = Arc::clone(self);
            ferryx_foundation::task::spawn(async move {
                let manager = Arc::clone(&server.handover_manager);
                loop {
                    // None: the successor serves this listener now; close this copy.
                    let Some(accepted) = manager.gated_accept(|| listener.accept()).await else {
                        drop(listener);
                        break;
                    };
                    match accepted {
                        Ok((stream, _)) => {
                            manager.note_accept(AuthorityListenerRole::Control);
                            let server = Arc::clone(&server);
                            ferryx_foundation::task::spawn(async move {
                                server.handle_control_connection(stream, None).await;
                            });
                        }
                        Err(error) => {
                            tracing::error!("Control accept error: {error}");
                            break;
                        }
                    }
                }
            });
        }

        #[cfg(not(unix))]
        {
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .map_err(|e| format!("Failed to bind control listener on localhost: {e}"))?;
            let port = listener
                .local_addr()
                .map_err(|e| format!("Failed to get control port: {e}"))?
                .port();
            let token = generate_transport_token();
            let runtime_dir = get_runtime_dir();
            let port_path = runtime_dir.join(control::CONTROL_PORT_FILE);
            let token_path = runtime_dir.join(control::CONTROL_TOKEN_FILE);
            let published_token = token.clone();
            // Same order as the data rendezvous: old token dropped, token written, port last.
            ferryx_foundation::blocking::run_blocking(move || {
                publish_transport_rendezvous(&port_path, &token_path, port, &published_token)
                    .map_err(|e| ferryx_foundation::ipc_error::IpcError::internal(e.to_string()))
            })
            .await
            .map_err(|e| format!("Failed to publish control port and token: {e}"))?;
            self.note_published_endpoint(&runtime_dir.join(control::CONTROL_PORT_FILE));
            self.note_published_endpoint(&runtime_dir.join(control::CONTROL_TOKEN_FILE));
            let token = Arc::new(token);
            let server = Arc::clone(self);
            ferryx_foundation::task::spawn(async move {
                loop {
                    match listener.accept().await {
                        Ok((stream, _)) => {
                            let server = Arc::clone(&server);
                            let token = Arc::clone(&token);
                            ferryx_foundation::task::spawn(async move {
                                server
                                    .handle_control_connection(stream, Some(token.as_str()))
                                    .await;
                            });
                        }
                        Err(error) => {
                            tracing::error!("Control accept error: {error}");
                            break;
                        }
                    }
                }
            });
        }

        tracing::info!("daemon control-v1 endpoint bound");
        Ok(())
    }

    /// One task per daemon and the only retirement path for both RetireWhenIdle and Shutdown:
    /// waits until a Retiring daemon is empty (nothing spawning or in flight, every response
    /// already flushed, and nothing live unless a Shutdown confirmed those sessions), then writes
    /// the marker into runtime_dir, shuts down gracefully and exits 0. The retiring_signalled
    /// swap in handover.rs makes the signal one-shot, so this runs at most once.
    pub(crate) fn spawn_control_retirement_task_in(self: &Arc<Self>, runtime_dir: PathBuf) {
        let server = Arc::clone(self);
        let ready = self.handover_manager.retiring_ready();
        ferryx_foundation::task::spawn(async move {
            ready.notified().await;
            let reason = if server.handover_manager.control_shutdown_requested() {
                "control-v1 Shutdown"
            } else {
                "control-v1 RetireWhenIdle"
            };
            server.finish_control_retirement(&runtime_dir, reason).await;
        });
    }

    async fn finish_control_retirement(&self, runtime_dir: &Path, reason: &str) {
        let runtime_dir = runtime_dir.to_path_buf();
        let marker_reason = reason.to_string();
        if let Err(error) = ferryx_foundation::blocking::run_blocking(move || {
            // The watchdog reads retired-<generation_key>.json and checks the pid in its body.
            let key = crate::daemon::owner_admission::current_generation_key();
            let marker = runtime_dir.join(format!("retired-{key}.json"));
            let body = serde_json::json!({
                "pid": std::process::id(),
                "reason": marker_reason,
                "generation_key": key,
            })
            .to_string();
            fs::write(&marker, body)
                .map_err(|e| ferryx_foundation::ipc_error::IpcError::internal(e.to_string()))
        })
        .await
        {
            tracing::error!(%error, "Failed to write retirement marker");
        }
        self.shutdown_gracefully(reason).await;
        self.handover_manager.run_retirement_action();
    }

    async fn handle_control_connection<S>(self: Arc<Self>, stream: S, expected_token: Option<&str>)
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        let (read_half, mut write_half) = tokio::io::split(stream);
        let mut lines = BufReader::new(read_half).lines();
        let mut first_frame = true;
        while let Ok(Some(line)) = lines.next_line().await {
            if first_frame {
                first_frame = false;
                if let Some(expected) = expected_token {
                    let accepted = control::parse_object(&line)
                        .map(|frame| control::first_frame_token_matches(&frame, expected))
                        .unwrap_or(false);
                    if !accepted {
                        tracing::warn!("Control connection rejected: token mismatch");
                        return;
                    }
                }
            }
            // The guard is held until after write_all + flush, so a retirement never exits with
            // this response unwritten.
            let guard = match self
                .handover_manager
                .retain_request(Arc::clone(&self.terminal_service))
            {
                Ok(guard) => guard,
                Err(_) => return,
            };
            let (reply, after) = match control::decode_request(&line) {
                // RequestUpgrade needs the async handover path (todo 8); every other op is decided
                // synchronously below.
                Ok(ControlRequest::RequestUpgrade {
                    staged_executable,
                    generation_key,
                }) => (
                    self.control_request_upgrade(staged_executable, generation_key)
                        .await,
                    AfterFlush::Nothing,
                ),
                Ok(request) => self.dispatch_control(request),
                Err(error) => (error.reply(), AfterFlush::Nothing),
            };
            let frame = control::to_line(&control::encode_reply(&reply));
            if write_half.write_all(frame.as_bytes()).await.is_err() {
                return;
            }
            let _ = write_half.flush().await;
            match after {
                AfterFlush::Nothing => drop(guard),
                // Dropping the last request guard re-checks the predicate (handover.rs Drop).
                AfterFlush::CheckRetirement => {
                    drop(guard);
                    self.handover_manager
                        .check_retirement_if_empty(&self.terminal_service);
                }
                // The response is flushed; mark the Shutdown before this guard drops so the guard
                // drop (or the last other in-flight request) signals the retirement task.
                AfterFlush::Shutdown => {
                    self.handover_manager.mark_control_shutdown();
                    drop(guard);
                    return;
                }
            }
        }
    }

    fn dispatch_control(&self, request: ControlRequest) -> (ControlReply, AfterFlush) {
        match request {
            ControlRequest::Hello => {
                let mut ops: Vec<String> = control::FROZEN_OPS
                    .iter()
                    .map(|op| op.to_string())
                    .collect();
                // The handover wire is frozen as handover-v1 (tests/fixtures/handover-v1.json);
                // only unix daemons hand over.
                if cfg!(unix) {
                    ops.push(control::HANDOVER_V1_OP.to_string());
                }
                (
                    ControlReply::Hello(HelloReply {
                        daemon_version: env!("FERRYX_APP_VERSION").to_string(),
                        protocol_version: DAEMON_PROTOCOL_VERSION,
                        pid: std::process::id(),
                        start_time: daemon_start_time_ms(),
                        generation_key: generation_key(),
                        epoch: self.epoch,
                        ops,
                    }),
                    AfterFlush::Nothing,
                )
            }
            ControlRequest::Inventory => {
                let (live_local, live_remote, live_paired) =
                    crate::daemon::handover::live_session_counts(&self.terminal_service);
                (
                    ControlReply::Inventory(InventoryReply {
                        live_local,
                        live_remote,
                        live_paired,
                    }),
                    AfterFlush::Nothing,
                )
            }
            // Routed to control_request_upgrade by handle_control_connection; kept as the
            // Windows-equivalent answer for any other caller.
            ControlRequest::RequestUpgrade { .. } => (
                ControlReply::Failed(ControlFailure::code(CODE_UPGRADE_UNSUPPORTED)),
                AfterFlush::Nothing,
            ),
            ControlRequest::RetireWhenIdle => {
                let live = self
                    .handover_manager
                    .control_retire_when_idle(&self.terminal_service);
                (ControlReply::Live { live }, AfterFlush::CheckRetirement)
            }
            ControlRequest::Shutdown {
                confirm_live_sessions,
            } => match self
                .handover_manager
                .control_shutdown(&self.terminal_service, confirm_live_sessions)
            {
                ShutdownDecision::Refuse(code) => (
                    ControlReply::Failed(ControlFailure::code(code)),
                    AfterFlush::Nothing,
                ),
                ShutdownDecision::CountChanged { live, .. } => (
                    ControlReply::Failed(ControlFailure {
                        code: control::CODE_COUNT_CHANGED.to_string(),
                        live: Some(live),
                    }),
                    AfterFlush::Nothing,
                ),
                ShutdownDecision::Proceed { live } => {
                    (ControlReply::Live { live }, AfterFlush::Shutdown)
                }
            },
            ControlRequest::Unsupported { .. } => (
                ControlReply::Failed(ControlFailure::code(control::CODE_UNSUPPORTED_OP)),
                AfterFlush::Nothing,
            ),
        }
    }

    /// Windows has no handover candidate: the live owner is never replaced by an upgrade.
    #[cfg(not(unix))]
    async fn control_request_upgrade(
        self: &Arc<Self>,
        _staged_executable: String,
        _generation_key: Option<String>,
    ) -> ControlReply {
        ControlReply::Failed(ControlFailure::code(CODE_UPGRADE_UNSUPPORTED))
    }

    /// RequestUpgrade { staged_executable, generation_key } (todo 8). (a) the staged executable
    /// must lie under daemon_runtime_root() inside the generation dir named by generation_key;
    /// (b) prepare_handover, then handover-request.json (nonce, 30 s expiry, mode 0600);
    /// (c) supervisor::start_handover_candidate starts the successor generation's own OS job. The
    /// predecessor keeps serving everything until the candidate commits; any refusal leaves it
    /// Active. No in-place re-exec and no child process of this daemon is ever used here.
    #[cfg(unix)]
    async fn control_request_upgrade(
        self: &Arc<Self>,
        staged_executable: String,
        generation_key: Option<String>,
    ) -> ControlReply {
        use crate::daemon::handover_request::{
            self as request_file, CandidateStart, HandoverRequest,
        };
        let failed = |code: &str| ControlReply::Failed(ControlFailure::code(code));
        let Some(key) = generation_key else {
            tracing::warn!("RequestUpgrade refused: no generation_key");
            return failed(control::CODE_BAD_REQUEST);
        };
        let Some(root) = daemon_runtime_root() else {
            return failed(CODE_UPGRADE_UNSUPPORTED);
        };
        let executable = PathBuf::from(&staged_executable);
        // Everything that touches the filesystem or /proc runs off the Tokio workers: staged
        // executable validation, this daemon's own generation key (current_exe + canonicalize)
        // and its start time (/proc on Linux).
        let pid = std::process::id();
        let checked = {
            let (root, executable, key) = (root.clone(), executable.clone(), key.clone());
            ferryx_foundation::blocking::run_blocking(move || {
                request_file::validate_staged_executable(&root, &executable, &key)
                    .map_err(ferryx_foundation::ipc_error::IpcError::internal)?;
                Ok((
                    request_file::own_generation_key(),
                    crate::daemon::owner_admission::process_start_time(pid),
                ))
            })
            .await
        };
        let (own_key, start_time) = match checked {
            Ok(checked) => checked,
            Err(error) => {
                tracing::warn!(%error, staged_executable, "RequestUpgrade refused: staged executable rejected");
                return failed(control::CODE_BAD_REQUEST);
            }
        };
        if own_key.as_deref() == Some(key.as_str()) {
            tracing::info!(generation_key = %key, "RequestUpgrade refused: already running this generation");
            return failed(control::CODE_UPGRADE_REFUSED);
        }
        let Some(start_time) = start_time else {
            return failed(control::CODE_UPGRADE_REFUSED);
        };
        // The shared prepare path (server.rs): QA fault arm, prepare_handover off the workers,
        // predecessor-prepared receipt; the same one PrepareHandover uses.
        let (legacy_path, _, legacy_listener) = match self.prepare_handover_shared().await {
            Ok(prepared) => prepared,
            Err(error) => {
                tracing::warn!(%error, "RequestUpgrade refused: handover could not be prepared");
                return failed(control::CODE_UPGRADE_REFUSED);
            }
        };
        let request = HandoverRequest::new(
            legacy_path,
            pid,
            start_time,
            self.epoch,
            key,
            executable,
            crate::daemon::owner_admission::unix_now_ms(),
        );
        let snapshot = self.handover_session_snapshot(&request);
        let runtime_dir = get_runtime_dir();
        let outcome = {
            let (runtime_dir, request) = (runtime_dir.clone(), request.clone());
            #[cfg(test)]
            let test_starter = self.handover_manager.candidate_starter();
            ferryx_foundation::blocking::run_blocking(move || {
                let start = || -> Result<CandidateStart, String> {
                    // The before-list lands first, so a handover that dies anywhere after this
                    // point still leaves the predecessor's session ids on disk. It is evidence,
                    // not authority: a failed write costs only the record's session kinds (the
                    // successor then records snapshotFound=false), never the upgrade.
                    if let Err(error) = request_file::write_session_snapshot(&runtime_dir, &snapshot) {
                        tracing::warn!(%error, "Could not write the pre-handover session snapshot; continuing the upgrade");
                    }
                    request_file::write_request(&runtime_dir, &request)?;
                    #[cfg(test)]
                    if let Some(starter) = test_starter {
                        return request_file::start_handover_candidate_with(
                            &runtime_dir,
                            &crate::daemon::owner_admission::AdmissionPaths::for_runtime().admission_lock,
                            &request,
                            std::process::id(),
                            starter.as_ref(),
                            crate::daemon::owner_admission::ADMISSION_LOCK_DEADLINE,
                        );
                    }
                    crate::daemon::supervisor::start_handover_candidate(&request)
                };
                start().map_err(ferryx_foundation::ipc_error::IpcError::internal)
            })
            .await
        };
        match outcome {
            Ok(CandidateStart::Started) => {
                tracing::info!(
                    generation_key = %request.generation_key,
                    "RequestUpgrade accepted: successor generation job started as handover candidate"
                );
                static HANDOVER_ATTEMPT_SEQ: std::sync::atomic::AtomicU64 =
                    std::sync::atomic::AtomicU64::new(0);
                let attempt_seq =
                    HANDOVER_ATTEMPT_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                Arc::clone(self).serve_legacy_handover_socket(legacy_listener);
                Arc::clone(self).abandon_handover_if_never_claimed(
                    runtime_dir,
                    &HANDOVER_ATTEMPT_SEQ,
                    attempt_seq,
                );
                ControlReply::UpgradeAccepted
            }
            refused => {
                tracing::warn!(
                    ?refused,
                    "RequestUpgrade refused: successor job not started; predecessor keeps serving"
                );
                drop(legacy_listener);
                // The request may never have been written, so its snapshot is removed by key here;
                // abandon_prepared_handover removes it again from the request when there is one.
                let (dir, key) = (runtime_dir.clone(), request.generation_key.clone());
                let _ = ferryx_foundation::blocking::run_blocking(move || {
                    request_file::remove_session_snapshot(&dir, &key);
                    Ok(())
                })
                .await;
                self.abandon_prepared_handover(runtime_dir).await;
                failed(control::CODE_UPGRADE_REFUSED)
            }
        }
    }

    /// The predecessor's backend session ids for `request`'s generation, each tagged with the
    /// component that holds it. Taken after prepare (no new spawn is admitted) and before the
    /// successor's job starts, from in-memory state only: older predecessors' sessions come from
    /// the router's cached peer lists, not a live ListSessions round trip.
    #[cfg(unix)]
    fn handover_session_snapshot(
        &self,
        request: &crate::daemon::handover_request::HandoverRequest,
    ) -> crate::daemon::handover_request::HandoverSessionSnapshot {
        use crate::daemon::handover_request::{HandoverSessionSnapshot, SnapshotSessionKind};
        let terminals = &self.terminal_service;
        let mut listed = terminals.list_sessions();
        for peer in self.session_router.legacy_peers() {
            listed.extend(peer.session_ids());
        }
        let components = [
            (
                SnapshotSessionKind::Local,
                terminals.pty_manager().list_sessions(),
            ),
            (
                SnapshotSessionKind::Keeper,
                terminals
                    .keeper()
                    .map(|keeper| keeper.owned_sessions())
                    .unwrap_or_default(),
            ),
            (SnapshotSessionKind::Remote, terminals.remote().list()),
            (SnapshotSessionKind::Paired, terminals.paired().list()),
        ];
        HandoverSessionSnapshot::new(
            request.generation_key.clone(),
            request.predecessor_pid,
            request.predecessor_epoch,
            crate::daemon::owner_admission::unix_now_ms(),
            &listed,
            &components,
        )
    }

    /// A committed successor's accounting inputs, observed after its routes were adopted and its
    /// durable remote sessions restored. The keeper's part is added once the keeper pass ran.
    #[cfg(unix)]
    pub(crate) fn pending_handover_accounting(
        &self,
        legacy_path: &Path,
        offered: Vec<String>,
        offered_complete: bool,
        adopted: Vec<String>,
        durable_remote: std::collections::HashSet<String>,
        restore: crate::daemon::handover_request::PostCommitRestore,
    ) -> crate::daemon::handover_request::PendingAccounting {
        use crate::daemon::handover_request::{PendingAccounting, SuccessorObservation};
        let mut observed = SuccessorObservation {
            remote_restored: self.terminal_service.remote().list().into_iter().collect(),
            durable_remote,
            restore,
            ..SuccessorObservation::default()
        };
        for peer in self.session_router.legacy_peers() {
            let routed = if peer.socket_path() == legacy_path {
                &mut observed.routed_here
            } else {
                &mut observed.routed_older
            };
            routed.extend(peer.session_ids());
        }
        PendingAccounting {
            legacy_socket_path: legacy_path.to_path_buf(),
            offered,
            offered_complete,
            adopted,
            observed,
        }
    }

    /// Pre-commit rollback for a request no candidate acted on: removes the request, records the
    /// abort decision, returns to Active and hands every exported session back to this daemon.
    /// Only valid while still Prepared.
    #[cfg(unix)]
    pub(crate) async fn abandon_prepared_handover(&self, runtime_dir: PathBuf) {
        let manager = Arc::clone(&self.handover_manager);
        let result = ferryx_foundation::blocking::run_blocking(move || {
            // The snapshot of a handover that will not happen is removed with its request.
            if let Ok(Some(request)) =
                crate::daemon::owner_admission::read_record::<
                    crate::daemon::handover_request::HandoverRequest,
                >(&crate::daemon::handover_request::request_path(&runtime_dir))
            {
                crate::daemon::handover_request::remove_session_snapshot(
                    &runtime_dir,
                    &request.generation_key,
                );
            }
            crate::daemon::handover_request::remove_request(&runtime_dir);
            manager
                .abort_handover()
                .map_err(ferryx_foundation::ipc_error::IpcError::internal)
        })
        .await;
        if let Err(error) = result {
            tracing::warn!(%error, "Could not abandon the prepared handover");
            return;
        }
        // Mirrors the AbortHandover path: a candidate may have exported sessions before it died.
        // Without this the predecessor would keep them recorded as foreign and their readers
        // paused forever, which is exactly the non-self-healing state this rollback exists for.
        self.handover_manager.clear_transferred_locals();
        let resumed = self.terminal_service.pty_manager().resume_paused_readers();
        if resumed > 0 {
            tracing::warn!(
                resumed_count = resumed,
                "Predecessor resumed serving exported session(s) after an expired handover"
            );
        }
    }

    /// When the request expires and no candidate committed, the predecessor leaves Prepared on its
    /// own (the candidate exits 0 on an expired request).
    ///
    /// The transfer counter is deliberately not part of this decision: a candidate that exported
    /// some sessions and then died must still be abandoned, otherwise the predecessor stays in
    /// Prepared forever and refuses every later upgrade. `abort_handover` is Prepared-guarded, and
    /// the rollback above returns the exported sessions to this daemon.
    #[cfg(unix)]
    pub(crate) async fn maybe_abandon_stale_handover(
        &self,
        runtime_dir: PathBuf,
        attempt_counter: &std::sync::atomic::AtomicU64,
        attempt_seq: u64,
    ) -> bool {
        if self.handover_manager.status() == crate::daemon::handover::HandoverStatus::Prepared
            && attempt_counter.load(std::sync::atomic::Ordering::SeqCst) == attempt_seq
        {
            tracing::warn!(
                "Handover request expired without a commit; predecessor stays the owner"
            );
            self.abandon_prepared_handover(runtime_dir).await;
            return true;
        }
        false
    }

    /// Rollback for a handover prepared outside the control channel (the PrepareHandover request
    /// and the in-place UpgradeBinary successor): when no TransferSessions arrived for this prepare
    /// within the request TTL, its successor never started or died, and nothing would ever leave
    /// Prepared, which refuses every new session. Once a transfer started, the successor decides
    /// with CommitHandover or AbortHandover instead.
    #[cfg(unix)]
    pub(crate) fn abandon_handover_if_never_transferred(self: Arc<Self>) {
        let prepared = self.handover_manager.prepared_legacy_path();
        let transfers = crate::daemon::handover_request::transfers_started();
        ferryx_foundation::task::spawn(async move {
            tokio::time::sleep(Duration::from_millis(
                crate::daemon::handover_request::REQUEST_TTL_MS,
            ))
            .await;
            if prepared.is_some()
                && self.handover_manager.status()
                    == crate::daemon::handover::HandoverStatus::Prepared
                && self.handover_manager.prepared_legacy_path() == prepared
                && crate::daemon::handover_request::transfers_started() == transfers
            {
                tracing::warn!(
                    "Prepared handover received no transfer; predecessor stays the owner"
                );
                self.abandon_prepared_handover(get_runtime_dir()).await;
            }
        });
    }

    #[cfg(unix)]
    fn abandon_handover_if_never_claimed(
        self: Arc<Self>,
        runtime_dir: PathBuf,
        attempt_counter: &'static std::sync::atomic::AtomicU64,
        attempt_seq: u64,
    ) {
        ferryx_foundation::task::spawn(async move {
            tokio::time::sleep(Duration::from_millis(
                crate::daemon::handover_request::REQUEST_TTL_MS,
            ))
            .await;
            self.maybe_abandon_stale_handover(runtime_dir, attempt_counter, attempt_seq)
                .await;
        });
    }
}
