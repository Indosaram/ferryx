//! Startup, listener serving, owner publication and graceful shutdown.

use super::*;
use crate::daemon::pane_continuity::generation::{
    read_generation, read_previous_owner, DaemonStart, Generation, GenerationStart, PreviousOwner,
};

/// QA gate (local-split-qa): while the file named by FERRYX_QA_OWNER_PUBLISH_HOLD exists, every
/// owner.json publication attempt fails, so a test controls exactly how long the record stays
/// unpublished. Blocking (a stat); called only inside run_blocking.
pub(super) fn owner_publish_held() -> bool {
    #[cfg(feature = "local-split-qa")]
    {
        std::env::var_os("FERRYX_QA_OWNER_PUBLISH_HOLD")
            .is_some_and(|path| Path::new(&path).exists())
    }
    #[cfg(not(feature = "local-split-qa"))]
    {
        false
    }
}

/// When a new daemon starts inside a live GUI session (e.g. after a macOS
/// WindowServer restart or console re-login) while an existing live owner is
/// stranded in an older audit session, ask that predecessor to prepare a
/// rolling `SCM_RIGHTS` handover so PTYs and authority transfer cleanly into
/// the active GUI session.
#[cfg(unix)]
async fn maybe_prepare_stale_gui_session_handover(socket_path: &Path) -> Option<PathBuf> {
    use crate::daemon::owner_admission::{
        classify_owner, current_audit_session_id, current_process_has_live_gui_session,
        should_take_over_stale_gui_session, AdmissionPaths, OwnerProbe, OwnerState, RuntimeProbe,
    };

    let candidate_pid = std::process::id();
    let stale_owner = ferryx_foundation::blocking::run_blocking(move || {
        let candidate_asid = current_audit_session_id();
        let candidate_live_gui = current_process_has_live_gui_session();
        if !candidate_live_gui || candidate_asid.is_none() {
            return Ok(None);
        }
        let paths = AdmissionPaths::for_runtime();
        let probe = RuntimeProbe { paths: &paths };
        if !matches!(classify_owner(&probe), OwnerState::Alive { .. }) {
            return Ok(None);
        }
        let Ok(Some(owner)) = probe.read_record() else {
            return Ok(None);
        };
        if !should_take_over_stale_gui_session(
            &owner,
            candidate_pid,
            candidate_asid,
            candidate_live_gui,
        ) {
            return Ok(None);
        }
        Ok(Some((owner, candidate_asid)))
    })
    .await
    .ok()
    .flatten()?;

    let (owner, candidate_asid) = stale_owner;
    tracing::info!(
        target: crate::daemon::logging::HANDOVER_TARGET,
        predecessor_pid = owner.pid,
        predecessor_asid = ?owner.audit_session_id,
        candidate_asid = ?candidate_asid,
        "Live daemon belongs to a stale GUI audit session; requesting rolling handover into active session"
    );
    let peer = crate::daemon::proxy::LegacyPeer::new(socket_path.to_path_buf(), Vec::new());
    match tokio::time::timeout(
        Duration::from_secs(10),
        peer.send_request(&DaemonRequest::PrepareHandover),
    )
    .await
    {
        Ok(Ok(DaemonResponse::PrepareHandoverOk {
            legacy_socket_path,
            active_sessions,
        })) => {
            tracing::info!(
                target: crate::daemon::logging::HANDOVER_TARGET,
                predecessor_pid = owner.pid,
                active_sessions = active_sessions.len(),
                legacy_socket = %legacy_socket_path,
                "Predecessor prepared rolling handover for GUI session migration"
            );
            Some(PathBuf::from(legacy_socket_path))
        }
        Ok(Ok(other)) => {
            tracing::warn!(
                target: crate::daemon::logging::HANDOVER_TARGET,
                predecessor_pid = owner.pid,
                response = ?other,
                "Stale-GUI-session handover refused by predecessor; leaving predecessor intact"
            );
            None
        }
        Ok(Err(error)) => {
            tracing::warn!(
                target: crate::daemon::logging::HANDOVER_TARGET,
                predecessor_pid = owner.pid,
                %error,
                "Failed to request stale-GUI-session handover from predecessor; leaving predecessor intact"
            );
            None
        }
        Err(_) => {
            tracing::warn!(
                target: crate::daemon::logging::HANDOVER_TARGET,
                predecessor_pid = owner.pid,
                "Timed out requesting stale-GUI-session handover from predecessor; leaving predecessor intact"
            );
            None
        }
    }
}

impl DaemonServer {
    /// Stamps this daemon into the pane records after recording any gap an older daemon left, and
    /// watches the draining predecessors. A failure keeps the previous header, so the next start
    /// judges it again.
    async fn open_pane_generation(
        &self,
        handover: bool,
        predecessor: Option<(u32, u64)>,
        previous_owner: Option<PreviousOwner>,
    ) -> Option<Generation> {
        let mut held: std::collections::HashSet<String> =
            self.terminal_service.list_sessions().into_iter().collect();
        let mut predecessor_pids: Vec<u32> = predecessor.iter().map(|(pid, _)| *pid).collect();
        for peer in self.session_router.legacy_peers() {
            held.extend(peer.session_ids());
            predecessor_pids.extend(
                peer.handshake_identity()
                    .map(|(pid, _)| pid)
                    .or_else(|| peer.pid()),
            );
        }
        predecessor_pids.retain(|pid| *pid != std::process::id());
        let start = if handover {
            DaemonStart::Handover {
                predecessor_epoch: predecessor.map_or(0, |(_, epoch)| epoch),
            }
        } else {
            DaemonStart::Cold
        };
        let stamper = self.session_service.remote_sessions_stamper();
        let (store, epoch) = (Arc::clone(&stamper.store), stamper.epoch);
        let remote_sessions = stamper.remote_sessions.clone();
        let read = ferryx_foundation::task::spawn_blocking(move || {
            let start = GenerationStart {
                epoch,
                start,
                crash_log: crate::daemon::crash_supervisor::RestartLog::for_runtime()
                    .map(|log| log.path().to_path_buf()),
                remote_sessions,
                previous_owner,
                held,
                predecessor_pids,
            };
            read_generation(&store, start)
        })
        .await;
        match read {
            Ok(pending) => {
                self.session_service
                    .open_pane_generation_or_defer(Arc::new(pending))
                    .await
            }
            Err(error) => {
                tracing::warn!(%error, "Reading the pane records failed");
                None
            }
        }
    }

    /// Records why this daemon is going away, then flushes the state that outlives it.
    ///
    /// Local PTYs die with the process, so the only durable state worth writing is the remote
    /// session table: it is what lets a successor re-attach those sessions to the same ids. The
    /// reason is written first because a daemon death with no record at all is the state the
    /// 2026-10-07 incident had to be reconstructed from, and it could not be.
    pub async fn shutdown_gracefully(&self, reason: &str) {
        tracing::warn!(reason, "Daemon shutting down");
        // First, so PTYs that exit because the machine is going down keep their records.
        // Records another daemon stamped, with no stamp of ours held, have not been judged yet:
        // writing them would hide from the next start that an older daemon ran in between.
        let store = Arc::clone(&self.session_service.pane_continuity);
        let header_epoch = store.records().header.daemon_epoch;
        if header_epoch != 0 && header_epoch != self.epoch && !store.holds_generation() {
            self.session_service.pane_records.stop_recording_exits();
        } else {
            self.session_service.pane_records.mark_stopping().await;
        }
        // Panes that end from here on are the shutdown's doing: their logs stay for the next start.
        if let Some(store) = self.terminal_service.output_hub().scrollback_store() {
            let scrollback_dir = self.remote_sessions_path.with_file_name("scrollback");
            let settled = ferryx_foundation::task::spawn_blocking(move || {
                crate::terminal::scrollback_store::release_dir(&scrollback_dir);
                store.suspend(false);
            });
            if let Err(error) = settled.await {
                tracing::warn!(%error, "Could not settle the scrollback logs while shutting down");
            }
        }
        // Runs beside the other steps; the exit waits for it below.
        let cron = crate::hub_runtime::settle_cron_before_exit();
        // Stop the daemon browser agent endpoint and flush/release the single-writer authority
        // file lock so a desktop app or successor daemon can take over cleanly.
        if let Some(handle) = self.browser_agent_server.lock().take() {
            handle.stop();
        }
        if let Some(headless) = self.remote_state.headless_browser() {
            headless.shutdown_all_profiles().await;
        }
        if let Err(error) =
            ferryx_browser_host::browser::agent::runtime::release_authority_for_handover().await
        {
            tracing::warn!(%error, "Failed to release browser agent authority lock on shutdown");
        }
        // A pane can close and the daemon shut down before its spawned revoker runs. Wait for
        // those close-time revocations before the broker drains, so a live capability cannot
        // survive into the successor generation.
        self.vault.drain_revocations().await;
        // The broker drains in-flight requests and flushes leases and audit before its writer
        // lock is dropped, so the next daemon generation starts on a settled vault.
        self.vault.stop().await;
        // Stop the daemon browser sync loop, close BrowserLibrary, and release `sync.lock`
        // before closing `registry.sqlite`.
        self.browser_sync.shutdown().await;
        // Flush the browser registry WAL, close SQLite, and release `registry.lock` before exit.
        self.browser_registry.close_for_handover().await;
        if let Err(message) = self
            .persist_remote_sessions_at(self.remote_sessions_path.clone())
            .await
        {
            tracing::error!(%message, "Failed to persist remote sessions while shutting down");
        }
        // Orderly exit reaps every tunnel child before the process is gone. This is
        // the only shutdown hook that runs; a SIGKILL leaves the runtimes sidecar
        // for the next daemon's sweep.
        if let Err(error) = self.tunnel_dispatch.shutdown().await {
            tracing::error!(?error, "Failed to reap tunnel children while shutting down");
        }
        // A clean exit takes its public endpoint with it, so the next launcher sees Missing.
        // Only an owner (it still holds the daemon locks) published the files on disk; a
        // draining predecessor handed its locks and listeners to the successor and leaves them.
        if self.handover_manager.holds_lock_files() {
            let artifacts = self.published_endpoints.lock().clone();
            let removed = ferryx_foundation::blocking::run_blocking(move || {
                Ok(remove_owned_endpoint_artifacts(&artifacts))
            })
            .await;
            tracing::info!(?removed, "Removed this owner's public endpoint artifacts");
        }
        cron.await;
    }

    /// Records a public endpoint file this owner serves (data/control socket, or on loopback
    /// transports the port and token files), with the identity it has right now.
    pub(crate) fn note_published_endpoint(&self, path: &Path) {
        if let Some(identity) = endpoint_artifact_identity(path) {
            self.published_endpoints.lock().push(EndpointArtifact {
                path: path.to_path_buf(),
                identity,
            });
        }
    }

    pub async fn run_server(self: Arc<Self>) -> Result<(), String> {
        self.run_server_with_handover_and_readiness(None, None)
            .await
    }

    pub async fn run_server_with_handover(
        self: Arc<Self>,
        handover_from: Option<PathBuf>,
    ) -> Result<(), String> {
        self.run_server_with_handover_and_readiness(handover_from, None)
            .await
    }

    pub async fn run_server_with_handover_and_readiness(
        self: Arc<Self>,
        #[cfg_attr(not(unix), allow(unused_mut))] mut handover_from: Option<PathBuf>,
        ready_tx: Option<tokio::sync::oneshot::Sender<()>>,
    ) -> Result<(), String> {
        let runtime_dir = get_runtime_dir();
        ensure_runtime_directory(&runtime_dir)?;

        // HandoverCandidate admission (todo 8). A successor generation's OS job runs plain
        // `--daemon`; before any lock is taken it reads the predecessor's handover-request.json.
        // A valid request for this generation from a live predecessor makes this start the
        // existing --handover-from path; an invalid, expired or foreign request is deleted and
        // this process exits 0 holding no lock; no request means an ordinary start.
        #[cfg(unix)]
        let mut handover_expires_at: Option<u64> = None;
        // The conversations the predecessor showed for its sessions, for one whose commit record
        // does not carry them.
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut described = Vec::new();
        // A committed handover's session accounting, finished and written once the keeper pass
        // below has run, so keeper ownership is checked against what this successor reattached.
        #[cfg(unix)]
        let mut pending_accounting: Option<
            crate::daemon::handover_request::PendingAccounting,
        > = None;
        #[cfg(unix)]
        if handover_from.is_none() {
            let dir = runtime_dir.clone();
            // A daemon from before the rename writes its request for this generation into its
            // own runtime dir; only a request for this generation is taken from there.
            let legacy_dir = get_legacy_runtime_dir().filter(|legacy| *legacy != dir);
            let role = ferryx_foundation::blocking::run_blocking(move || {
                use crate::daemon::handover_request::{
                    own_generation_key, request_path, take_startup_request, HandoverRequest,
                    StartupRole,
                };
                let own_key = own_generation_key();
                let take = |dir: &Path| {
                    take_startup_request(
                        dir,
                        own_key.as_deref(),
                        crate::daemon::owner_admission::unix_now_ms(),
                        &crate::daemon::owner_admission::process_start_time,
                    )
                };
                let role = take(dir.as_path());
                if role != StartupRole::Ordinary {
                    return Ok(role);
                }
                let Some(legacy_dir) = legacy_dir else {
                    return Ok(role);
                };
                let for_this_generation = matches!(
                    crate::daemon::owner_admission::read_record::<HandoverRequest>(&request_path(&legacy_dir)),
                    Ok(Some(request)) if own_key.as_deref() == Some(request.generation_key.as_str())
                );
                Ok(if for_this_generation { take(legacy_dir.as_path()) } else { role })
            })
            .await
            .map_err(|error| error.to_string())?;
            match role {
                crate::daemon::handover_request::StartupRole::Ordinary => {}
                crate::daemon::handover_request::StartupRole::Candidate {
                    legacy_socket_path,
                    expires_at_unix_ms,
                } => {
                    tracing::info!(
                        target: crate::daemon::logging::HANDOVER_TARGET,
                        legacy_socket = %legacy_socket_path.display(),
                        "Starting as HandoverCandidate from the predecessor's handover request"
                    );
                    handover_from = Some(legacy_socket_path);
                    handover_expires_at = Some(expires_at_unix_ms);
                }
                crate::daemon::handover_request::StartupRole::Exit { reason } => {
                    tracing::warn!(target: crate::daemon::logging::HANDOVER_TARGET, %reason, "Handover request rejected; exiting 0 without taking any lock");
                    // A Type=notify unit that exits before READY=1 counts as failed; report
                    // ready so this clean exit is not restarted.
                    crate::daemon::supervisor_linux::notify_ready();
                    return Ok(());
                }
            }
        }

        #[cfg(feature = "local-split-qa")]
        crate::daemon::qa_producers::install_and_start(&self).await;
        #[cfg(feature = "local-split-qa")]
        self.handover_manager
            .inject_commit_fault(crate::daemon::qa_producers::commit_fault_from_env());

        let socket_path = get_socket_path();
        let lock_path = get_lock_path();
        #[cfg(unix)]
        if handover_from.is_none() {
            if let Some(legacy_socket_path) =
                maybe_prepare_stale_gui_session_handover(&socket_path).await
            {
                handover_from = Some(legacy_socket_path);
                handover_expires_at = Some(
                    crate::daemon::owner_admission::unix_now_ms()
                        .saturating_add(crate::daemon::handover_request::REQUEST_TTL_MS),
                );
            }
        }
        // A committed HandoverCandidate serves the predecessor's own public listener and holds
        // its locks through the descriptors it inherited (todo 8): no bind and no lock
        // acquisition happen after commit, so the locks are never free and the public socket
        // path never disappears.
        #[cfg(unix)]
        let mut inherited_canonical: Option<std::os::unix::net::UnixListener> = None;
        // Set when the predecessor ran before the rename: its public socket is the legacy one,
        // which this daemon keeps serving for one release, and its locks are already installed.
        #[cfg(unix)]
        let mut inherited_legacy_compat: Option<std::os::unix::net::UnixListener> = None;
        #[cfg(unix)]
        let mut cross_rename_locks_installed = false;
        #[cfg(unix)]
        let cross_rename = handover_from
            .as_deref()
            .and_then(Path::parent)
            .is_some_and(|parent| {
                parent != runtime_dir.as_path()
                    && get_legacy_runtime_dir().as_deref() == Some(parent)
            });

        // The daemon handing over to this one; its handshake names its pid and epoch.
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut predecessor: Option<Arc<crate::daemon::proxy::LegacyPeer>> = None;

        if let Some(ref legacy_path) = handover_from {
            crate::daemon::logging::mark_handover_successor();
            if let Some(pid) = crate::daemon::handover_request::legacy_socket_pid(legacy_path) {
                crate::daemon::logging::set_handover_predecessor(pid);
            }
            tracing::info!(
                target: crate::daemon::logging::HANDOVER_TARGET,
                "Starting daemon with handover from {}",
                legacy_path.display()
            );
            // Strictly validate that legacy socket is in the expected runtime directory,
            // owned by current user, mode 0700 parent directory, and not a symlink.
            validate_runtime_socket_path(legacy_path)?;
            // Only unix can be handed sessions: `spawn_legacy_handover_daemon` and the
            // `--handover-from` producer are unix-only, so the peer has no other consumer.
            #[cfg(unix)]
            let legacy_peer = Arc::new(crate::daemon::proxy::LegacyPeer::new(
                legacy_path.clone(),
                Vec::new(),
            ));
            #[cfg(unix)]
            {
                predecessor = Some(Arc::clone(&legacy_peer));
            }

            #[cfg(unix)]
            if crate::daemon::handover::is_v5_ownership_transfer_enabled() {
                // False when the listing failed: the accounting then cannot treat a missing id as ended.
                let mut listed_complete = true;
                let listed = match legacy_peer.list_sessions().await {
                    Ok(sessions) => sessions,
                    Err(error) => {
                        tracing::warn!(
                            target: crate::daemon::logging::HANDOVER_TARGET,
                            %error,
                            "Failed to list predecessor sessions before handover transfer"
                        );
                        listed_complete = false;
                        Vec::new()
                    }
                };

                let transfer_id = uuid::Uuid::new_v4().to_string();
                let expected_owners = legacy_peer.describe_sessions_for_handover(&listed).await?;
                described = described_conversations(&legacy_peer, &listed).await;
                let mut adopted_sessions = Vec::new();
                #[cfg(feature = "local-split-qa")]
                let mut adopted_records: Vec<
                    crate::daemon::qa_producers::HandoverSessionRecord,
                > = Vec::new();
                let mut commit_started = false;
                // Set when the request's expiry passed before CommitHandover: the candidate then
                // aborts and exits 0, and the predecessor keeps serving (todo 8).
                let mut expired_before_commit = false;
                // The CommitHandover answer never arrived (timeout, closed connection): the
                // predecessor may still be writing its decision.
                let mut commit_reply_lost = false;
                // The predecessor refused CommitHandover with its retryable busy outcome (its
                // in-flight requests did not drain in time): the GUI that asked retries later.
                let mut commit_refused_busy = false;
                // Backend ids in the durable remote-session snapshot, read during the transfer;
                // the post-commit session accounting credits them as restored, not lost.
                let mut durable_remote: std::collections::HashSet<String> =
                    std::collections::HashSet::new();
                // The predecessor's authority descriptors, validated but not yet used. Dropping
                // them only closes this process's copies: the predecessor keeps serving.
                let mut received_authority: Option<
                    crate::daemon::handover_socket::TransferredAuthority,
                > = None;
                #[cfg(feature = "local-split-qa")]
                crate::daemon::qa_producers::note_authority_stage(
                    "candidate-admitted",
                    &self.handover_manager,
                )
                .await;
                let handover_socket_path =
                    crate::daemon::handover_socket::get_handover_socket_path(&transfer_id);
                let listener = crate::daemon::handover_socket::HandoverSocketListener::bind(
                    &handover_socket_path,
                )
                .map_err(|e| format!("Failed to bind handover socket: {e}"))?;

                let accept_handle = ferryx_foundation::task::spawn_blocking(move || {
                    let (stream, _creds) = listener.accept().map_err(|error| (error, 0usize))?;
                    let mut exports = Vec::new();
                    // Stopping at the first error silently strands every session behind it: the
                    // predecessor has already given up ownership of them, so an early break here
                    // is what turns a transport hiccup into dead terminals. Surface the error
                    // instead, and let the caller decide whether the handover may proceed.
                    loop {
                        match crate::daemon::handover_socket::recv_session_with_owner(&stream) {
                            Ok(Some(frame)) => exports.push(frame),
                            Ok(None) => break,
                            Err(error) => return Err((error, exports.len())),
                        }
                    }
                    Ok::<_, (crate::daemon::handover_socket::HandoverSocketError, usize)>((
                        stream, exports,
                    ))
                });

                let transfer_outcome: Result<(usize, usize, usize, u64), String> = async {
                    let transfer_sessions = DaemonRequest::TransferSessions {
                        handover_socket_path: handover_socket_path
                            .to_string_lossy()
                            .into_owned(),
                    };
                    let transfer_request = legacy_peer.send_request(&transfer_sessions);
                    // The request's expiry bounds the predecessor's answer as well (todo 8).
                    let transfer_resp = match handover_expires_at {
                        Some(expires) => {
                            let budget = crate::daemon::handover_request::pre_commit_remaining(
                                expires,
                                crate::daemon::owner_admission::unix_now_ms(),
                            )
                            .inspect_err(|_| expired_before_commit = true)?;
                            match tokio::time::timeout(budget, transfer_request).await {
                                Ok(answer) => answer,
                                Err(_) => {
                                    expired_before_commit = true;
                                    return Err(expiry_abort_reason(
                                        &handover_socket_path,
                                        "handover request expired during TransferSessions",
                                    )
                                    .await);
                                }
                            }
                        }
                        None => transfer_request.await,
                    }
                    .map_err(|e| format!("TransferSessions request failed: {e}"))?;

                    let (offered, owned) = match transfer_resp {
                        DaemonResponse::TransferSessionsOk {
                            transferred_count,
                            requested_count,
                        } => (transferred_count, requested_count),
                        other => return Err(format!("TransferSessions failed: {other:?}")),
                    };

                    // A transfer that stalls past the request's expiry is abandoned before commit.
                    let transfer_budget = match handover_expires_at {
                        Some(expires) => crate::daemon::handover_request::pre_commit_remaining(
                            expires,
                            crate::daemon::owner_admission::unix_now_ms(),
                        )
                        .inspect_err(|_| expired_before_commit = true)?,
                        None => std::time::Duration::MAX,
                    };
                    // QA only: todo 8's request-expiry variant, armed by the runner for this
                    // handover. The real mid-transfer expiry path below runs, deterministically.
                    #[cfg(feature = "local-split-qa")]
                    if handover_expires_at.is_some() && crate::daemon::qa_producers::request_expiry_requested() {
                        expired_before_commit = true;
                        return Err(expiry_abort_reason(
                            &handover_socket_path,
                            "handover request expired mid-transfer (QA request-expired-mid-transfer)",
                        )
                        .await);
                    }
                    let received = match tokio::time::timeout(transfer_budget, accept_handle).await {
                        Ok(received) => received,
                        Err(_) => {
                            expired_before_commit = true;
                            // Wake the blocking accept so its worker returns instead of
                            // keeping this process alive after the clean exit.
                            return Err(expiry_abort_reason(
                                &handover_socket_path,
                                "handover request expired mid-transfer",
                            )
                            .await);
                        }
                    };
                    let (handover_stream, exports) = received
                        .map_err(|e| format!("Handover worker panicked: {e}"))?
                        .map_err(|(error, received)| {
                            format!(
                                "Handover socket receive error after {received} of {offered} session(s): {error}"
                            )
                        })?;
                    let accepted = exports.len();
                    #[cfg(feature = "local-split-qa")]
                    crate::daemon::qa_producers::note_authority_stage("sessions-received", &self.handover_manager).await;
                    if let Some(expires) = handover_expires_at {
                        crate::daemon::handover_request::pre_commit_remaining(
                            expires,
                            crate::daemon::owner_admission::unix_now_ms(),
                        )
                        .inspect_err(|_| expired_before_commit = true)?;
                    }
                    let exported: std::collections::HashSet<String> =
                        exports.iter().map(|(export, _owner)| export.session_id.clone()).collect();
                    let durable_path = self.remote_sessions_path.clone();
                    let durable = ferryx_foundation::blocking::run_blocking(move || {
                        if !durable_path.exists() {
                            return Ok(std::collections::HashSet::new());
                        }
                        let raw = match std::fs::read_to_string(&durable_path) {
                            Ok(r) => r,
                            Err(error) => {
                                tracing::warn!(
                                    %error,
                                    path = %durable_path.display(),
                                    "Failed to read durable remote sessions snapshot for \
                                     handover accounting"
                                );
                                return Ok(std::collections::HashSet::new());
                            }
                        };
                        let value: serde_json::Value = match serde_json::from_str(&raw) {
                            Ok(v) => v,
                            Err(error) => {
                                tracing::warn!(
                                    %error,
                                    path = %durable_path.display(),
                                    "Failed to parse durable remote sessions snapshot for \
                                     handover accounting"
                                );
                                return Ok(std::collections::HashSet::new());
                            }
                        };
                        let set = value["remoteSessions"]
                            .as_array()
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|record| {
                                        record["descriptor"]["backendSessionId"]
                                            .as_str()
                                            .map(ToString::to_string)
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();
                        Ok::<_, ferryx_foundation::ipc_error::IpcError>(set)
                    })
                    .await
                    .unwrap_or_else(|error| {
                        tracing::warn!(
                            %error,
                            "Durable remote snapshot read failed during handover accounting"
                        );
                        std::collections::HashSet::new()
                    });
                    let restorable =
                        handover_restorable_unexported(&listed, &exported, &durable);
                    durable_remote = durable;
                    let listed_unique = listed
                        .iter()
                        .collect::<std::collections::HashSet<_>>()
                        .len();
                    let effective_owned =
                        handover_effective_owned(owned, listed_unique, restorable);
                    // A predecessor that reports more than it delivered is the shape of a lossy
                    // handover: the sessions missing from `accepted` are the ones that lose their
                    // PTY owner when the predecessor retires. `owned` is what the predecessor
                    // actually held; `offered` already excludes sessions it failed to export, so
                    // checking `accepted` against `offered` alone cannot see those casualties.
                    tracing::info!(
                        target: crate::daemon::logging::HANDOVER_TARGET,
                        owned,
                        listed_unique,
                        offered,
                        accepted,
                        restorable,
                        effective_owned,
                        "Received session exports over the handover socket"
                    );
                    // Do NOT proceed on error. Committing here retires the predecessor, and every
                    // session it offered but did not deliver dies with the PTY master fd it
                    // still owned. Aborting leaves the predecessor serving all of them instead.
                    handover_delivery_verdict_owned(effective_owned, offered, accepted)?;

                    for (export, owner) in exports {
                        tracing::info!(target: crate::daemon::logging::HANDOVER_TARGET, session_id = %export.session_id, "Adopting transferred session from predecessor");
                        let (master, snapshot) = export.into_parts();
                        let session_id = snapshot.session_id.clone();
                        let expected = expected_owners.get(&session_id).ok_or_else(||
                            format!("Predecessor cannot prove identity domain of '{session_id}'"))?;
                        if expected.incarnation.is_none() || expected.incarnation != snapshot.incarnation {
                            return Err(format!("Predecessor incarnation does not match export '{session_id}'; source retained"));
                        }
                        // This daemon has never spawned the session, so it holds no spawn record of
                        // its own: ownership transfers only through the record the predecessor
                        // exported, checked against the predecessor's own describe answer. Until
                        // that record is installed here this daemon is not an authoritative owner
                        // and must not take the PTY master.
                        adopt_transferred_ownership(&self.session_metadata, &session_id, expected, owner)?;
                        self.terminal_service.pty_manager().expect_transferred_owner(snapshot.clone())
                            .map_err(|error| {
                                release_adopted_ownership(&self.session_metadata, std::slice::from_ref(&session_id));
                                error.to_string()
                            })?;
                        let output_rx = match self
                            .terminal_service
                            .pty_manager()
                            .adopt_transferred_session(master, snapshot)
                        {
                            Ok(output_rx) => output_rx,
                            Err(error) => {
                                // The session stays with the predecessor, so this daemon must not
                                // keep claiming its workspace, nor keep the predecessor identity it
                                // installed just above: only a successful adopt removes that entry,
                                // so leaving it would hold the moved snapshot for the daemon's
                                // lifetime.
                                release_adopted_ownership(&self.session_metadata, std::slice::from_ref(&session_id));
                                self.terminal_service.pty_manager().forget_transferred_owner(&session_id);
                                return Err(format!("Failed to adopt transferred session: {error}"));
                            }
                        };
                        adopted_sessions.push(session_id.clone());
                        #[cfg(feature = "local-split-qa")]
                        {
                            let mut record =
                                crate::daemon::qa_producers::HandoverSessionRecord::new(
                                    session_id.clone(),
                                    expected.incarnation.clone(),
                                );
                            record.adopted_incarnation =
                                crate::daemon::qa_producers::describe_incarnation(self.as_ref(), &session_id);
                            record.adopted_readers_installed = 1;
                            record.adopted_reader_live =
                                crate::daemon::qa_producers::adopted_reader_live(
                                    &self.terminal_service,
                                    &session_id,
                                );
                            adopted_records.push(record);
                            if let Some(channel) = crate::daemon::qa_producers::channel().await {
                                crate::daemon::qa_producers::note_successor_adopt_off_runtime(
                                    &channel,
                                    &session_id,
                                )
                                .await;
                            }
                        }
                        // The receiver must be held and pumped for as long as the adopted child runs.
                        // Dropping it here marks the session's output channel closed, and the lifecycle
                        // watcher would then close the session -- terminating the very child this
                        // handover exists to preserve.
                        let ended = self
                            .terminal_service
                            .pump_adopted_output(session_id.clone(), output_rx);
                        // Detached: the task ends with the pane.
                        drop(
                            self.session_service
                                .watch_adopted_launch_profile(session_id, ended),
                        );
                    }

                    #[cfg(feature = "local-split-qa")]
                    {
                        if crate::daemon::qa_producers::abort_after_adopt_requested() {
                            // The runner's partial-adopt abort variant: the sessions really
                            // arrived and were really adopted, so the rollback below is the
                            // production relinquish-then-resume path, not a simulated one.
                            return Err("QA-injected abort after adopt".to_string());
                        }
                    }

                    // Authority transfer (todo 8): over the same handover socket, before
                    // CommitHandover, the candidate receives duplicates of the predecessor's
                    // public listeners and lock fds and validates every one of them. It accepts on
                    // none. Any failure here aborts before commit and the predecessor keeps
                    // serving. A pre-plan predecessor closes the stream without answering; only
                    // then does this candidate fall back to taking the locks after commit.
                    // A predecessor from before the rename serves every endpoint from the legacy
                    // runtime dir, so its authority is validated against those paths.
                    let authority_dir = if cross_rename {
                        legacy_path.parent().map(Path::to_path_buf).unwrap_or_else(|| runtime_dir.clone())
                    } else {
                        runtime_dir.clone()
                    };
                    let expected = crate::daemon::handover_socket::ExpectedAuthority {
                        canonical_socket: if cross_rename { authority_dir.join("daemon.sock") } else { socket_path.clone() },
                        legacy_lock: if cross_rename { authority_dir.join("daemon.lock") } else { lock_path.clone() },
                        persistent_lock: get_persistent_lock_path(),
                        control_socket: (!control_server::control_disabled_for_qa()).then(|| {
                            if cross_rename {
                                authority_dir.join(crate::daemon::control::CONTROL_SOCKET_FILE)
                            } else {
                                control_server::control_socket_path()
                            }
                        }),
                        agent_state_socket: Some(if cross_rename {
                            authority_dir.join("agent-state.sock")
                        } else {
                            get_agent_state_socket_path()
                        }),
                    };
                    let authority_transfer_id = transfer_id.clone();
                    received_authority = ferryx_foundation::task::spawn_blocking(move || {
                        use crate::daemon::handover_socket::{
                            predecessor_closed_without_authority, request_authority, validate_authority,
                        };
                        match request_authority(&handover_stream, &authority_transfer_id) {
                            Ok(authority) => {
                                validate_authority(&authority, &expected)
                                    .map_err(|error| format!("Predecessor authority rejected: {error}"))?;
                                Ok(Some(authority))
                            }
                            // A pre-plan predecessor hangs up instead of answering; depending on
                            // timing that is EOF on the reply or EPIPE/ECONNRESET on the request.
                            Err(error) if predecessor_closed_without_authority(&error) => {
                                tracing::info!(
                                    target: crate::daemon::logging::HANDOVER_TARGET,
                                    %error,
                                    "Predecessor sent no authority (pre-plan daemon); taking the locks after commit"
                                );
                                Ok(None)
                            }
                            Err(error) => Err(format!("Predecessor authority transfer failed: {error}")),
                        }
                    })
                    .await
                    .map_err(|error| format!("Authority worker panicked: {error}"))??;
                    #[cfg(feature = "local-split-qa")]
                    crate::daemon::qa_producers::note_authority_stage(
                        "authority-validated",
                        &self.handover_manager,
                    )
                    .await;

                    // The last pre-commit check: an expired request never commits.
                    if let Some(expires) = handover_expires_at {
                        crate::daemon::handover_request::pre_commit_remaining(
                            expires,
                            crate::daemon::owner_admission::unix_now_ms(),
                        )
                        .inspect_err(|_| expired_before_commit = true)?;
                    }
                    commit_started = true;
                    #[cfg(feature = "local-split-qa")]
                    crate::daemon::qa_producers::note_authority_stage("commit-sent", &self.handover_manager).await;
                    let commit_started_at = tokio::time::Instant::now();
                    let commit_resp = legacy_peer
                        .send_request(&DaemonRequest::CommitHandover {
                            legacy_socket_path: None,
                        })
                        .await
                        .inspect_err(|_| commit_reply_lost = true)
                        .map_err(|e| format!("CommitHandover request failed: {e}"))?;
                    if !matches!(commit_resp, DaemonResponse::CommitHandoverOk) {
                        // HandoverRejected has no code field on the frozen wire; its reason starts
                        // with the HANDOVER_BUSY token, the predecessor's typed retry contract
                        // (handover.rs `is_spawn_gate_busy`).
                        commit_refused_busy = matches!(
                            &commit_resp,
                            DaemonResponse::HandoverRejected { reason }
                                if crate::daemon::handover::is_spawn_gate_busy(reason)
                        );
                        return Err(format!("CommitHandover failed: {commit_resp:?}"));
                    }
                    // The predecessor retires with exit 0 right after confirming; systemd must be
                    // supervising this successor before then, or it would stop tracking the daemon.
                    crate::daemon::supervisor_linux::notify_main_pid_ready();
                    let commit_latency_ms = commit_started_at.elapsed().as_millis() as u64;
                    Ok::<(usize, usize, usize, u64), String>((
                        offered,
                        accepted,
                        restorable,
                        commit_latency_ms,
                    ))
                }
                .await;

                match transfer_outcome {
                    Ok((offered, accepted, restorable, commit_latency_ms)) => {
                        if let Some(authority) = received_authority.take() {
                            self.install_committed_authority(
                                authority,
                                cross_rename,
                                &mut inherited_legacy_compat,
                                &mut cross_rename_locks_installed,
                                &mut inherited_canonical,
                            );
                            #[cfg(feature = "local-split-qa")]
                            crate::daemon::qa_producers::note_authority_stage(
                                "authority-adopted",
                                &self.handover_manager,
                            )
                            .await;
                        }
                        tracing::info!(
                            target: crate::daemon::logging::HANDOVER_TARGET,
                            accepted,
                            offered,
                            restorable,
                            commit_latency_ms,
                            "Handover committed after adopting the transferred sessions"
                        );
                        // QA fault (adoption todo 15): Q03b's failure case kills every adopted
                        // child right after commit. Read only under local-split-qa + QA marker env.
                        #[cfg(feature = "local-split-qa")]
                        if crate::daemon::qa_producers::kill_adopted_requested() {
                            crate::daemon::qa_producers::kill_adopted_children(
                                &self.terminal_service,
                                &adopted_sessions,
                            );
                        }
                        // This successor now owns the sessions, so the next login must start its
                        // generation, not the retiring predecessor's. A GUI-free upgrade has no GUI
                        // that would register it, and the candidate job was started without login
                        // autostart. A failure only costs the login registration, never the commit.
                        self.register_committed_login_generation().await;
                        #[cfg(feature = "local-split-qa")]
                        {
                            if let Some(channel) = crate::daemon::qa_producers::channel().await {
                                crate::daemon::qa_producers::observe_reader_state(
                                    &self.terminal_service,
                                    &mut adopted_records,
                                );
                                crate::daemon::qa_producers::emit_handover_transfer_off_runtime(
                                    &channel,
                                    &transfer_id,
                                    &legacy_path,
                                    self.epoch(),
                                    crate::daemon::qa_producers::HandoverAccounting {
                                        offered,
                                        accepted,
                                        restorable,
                                    },
                                    commit_latency_ms,
                                    &adopted_records,
                                )
                                .await;
                            }
                        }
                        let restore = self
                            .adopt_and_restore_post_commit_remote_sessions(
                                &legacy_path,
                                cross_rename,
                            )
                            .await;
                        pending_accounting = Some(self.pending_handover_accounting(
                            legacy_path,
                            listed.clone(),
                            listed_complete,
                            adopted_sessions.clone(),
                            std::mem::take(&mut durable_remote),
                            restore,
                        ));
                    }
                    Err(reason) => {
                        if commit_started {
                            let decision =
                                await_commit_decision(&legacy_path, commit_reply_lost).await?;
                            if crate::daemon::handover::resolve_commit(false, decision)
                                == crate::daemon::handover::CommitResolution::Owner
                            {
                                tracing::info!(target: crate::daemon::logging::HANDOVER_TARGET, "Recovered committed handover from recorded transaction decision");
                                if let Some(authority) = received_authority.take() {
                                    self.install_committed_authority(
                                        authority,
                                        cross_rename,
                                        &mut inherited_legacy_compat,
                                        &mut cross_rename_locks_installed,
                                        &mut inherited_canonical,
                                    );
                                }
                                #[cfg(feature = "local-split-qa")]
                                crate::daemon::qa_producers::note_authority_stage(
                                    "authority-recovered",
                                    &self.handover_manager,
                                )
                                .await;
                                // The predecessor committed and is retiring with exit 0; take over as
                                // the unit's main process exactly as the confirmed path does.
                                crate::daemon::supervisor_linux::notify_main_pid_ready();
                                // QA fault (adoption todo 15): the recovered path also makes this
                                // successor the committed owner, so Q03b's fault applies here too.
                                #[cfg(feature = "local-split-qa")]
                                if crate::daemon::qa_producers::kill_adopted_requested() {
                                    crate::daemon::qa_producers::kill_adopted_children(
                                        &self.terminal_service,
                                        &adopted_sessions,
                                    );
                                }
                                self.register_committed_login_generation().await;
                                let restore = self
                                    .adopt_and_restore_post_commit_remote_sessions(
                                        &legacy_path,
                                        cross_rename,
                                    )
                                    .await;
                                pending_accounting = Some(self.pending_handover_accounting(
                                    legacy_path,
                                    listed.clone(),
                                    listed_complete,
                                    adopted_sessions.clone(),
                                    std::mem::take(&mut durable_remote),
                                    restore,
                                ));
                            } else {
                                // Not Retired: the predecessor never closed its authority. Closing
                                // these copies releases nothing it holds.
                                drop(received_authority.take());
                                release_after_unconfirmed_commit(
                                    async {
                                        for session_id in &adopted_sessions {
                                            self.terminal_service
                                                .pty_manager()
                                                .relinquish_transferred_session(session_id)
                                                .await
                                                .map_err(|error| error.to_string())?;
                                            release_adopted_ownership(
                                                &self.session_metadata,
                                                std::slice::from_ref(session_id),
                                            );
                                        }
                                        Ok(())
                                    },
                                    || async {
                                        legacy_peer
                                            .send_request(&DaemonRequest::AbortHandover)
                                            .await
                                    },
                                )
                                .await?;
                                #[cfg(feature = "local-split-qa")]
                                {
                                    if let Some(channel) =
                                        crate::daemon::qa_producers::channel().await
                                    {
                                        crate::daemon::qa_producers::observe_reader_state(
                                            &self.terminal_service,
                                            &mut adopted_records,
                                        );
                                        crate::daemon::qa_producers::emit_rollback_relinquishment_off_runtime(
                                            &channel,
                                            &transfer_id,
                                            &legacy_path,
                                            self.epoch(),
                                            &adopted_records,
                                            false,
                                            &reason,
                                        )
                                        .await;
                                    }
                                }
                                if let Some(expires_at) = handover_expires_at {
                                    // The decision is not Retired: the predecessor kept its
                                    // authority and resumed; this candidate exits 0.
                                    tracing::warn!(target: crate::daemon::logging::HANDOVER_TARGET, %reason, ?decision, "Unconfirmed commit aborted; exiting 0");
                                    crate::daemon::handover_request::record_candidate_outcome(
                                        legacy_path,
                                        if commit_refused_busy {
                                            crate::daemon::handover::HANDOVER_BUSY
                                        } else {
                                            crate::daemon::handover_request::OUTCOME_ABORTED
                                        },
                                        expires_at,
                                    )
                                    .await;
                                    crate::daemon::supervisor_linux::notify_ready();
                                    return Ok(());
                                }
                                return Err(format!("{reason}; recorded decision: {decision:?}"));
                            }
                        } else {
                            drop(received_authority.take());
                            let rollback = rollback_transferred_readers(async {
                            for session_id in &adopted_sessions {
                                self.terminal_service.pty_manager().relinquish_transferred_session(session_id)
                                    .await.map_err(|failure| format!("{reason}; relinquish failed: {failure}; predecessor remains frozen"))?;
                                release_adopted_ownership(&self.session_metadata, std::slice::from_ref(session_id));
                            }
                            Ok(())
                        }, || async {
                            legacy_peer.send_request(&DaemonRequest::AbortHandover).await
                        }, || async {
                            let path = legacy_path.clone();
                            ferryx_foundation::blocking::run_blocking(move || HandoverManager::recorded_decision(&path)
                                .map_err(ferryx_foundation::ipc_error::IpcError::internal)).await.map_err(|error| error.to_string())
                        }).await;
                            let rolled_back = rollback.is_ok();
                            #[cfg(feature = "local-split-qa")]
                            crate::daemon::qa_producers::note_authority_stage(
                                "candidate-aborted",
                                &self.handover_manager,
                            )
                            .await;
                            match rollback {
                                Ok(()) => {
                                    tracing::warn!(
                                        target: crate::daemon::logging::HANDOVER_TARGET,
                                        %reason,
                                        "Handover transfer aborted; predecessor confirmed AbortHandover and resumed serving sessions"
                                    );
                                    #[cfg(feature = "local-split-qa")]
                                    {
                                        if let Some(channel) =
                                            crate::daemon::qa_producers::channel().await
                                        {
                                            crate::daemon::qa_producers::observe_reader_state(
                                                &self.terminal_service,
                                                &mut adopted_records,
                                            );
                                            crate::daemon::qa_producers::emit_rollback_relinquishment_off_runtime(
                                            &channel,
                                            &transfer_id,
                                            &legacy_path,
                                            self.epoch(),
                                            &adopted_records,
                                            true,
                                            &reason,
                                        )
                                        .await;
                                        }
                                    }
                                }
                                other => {
                                    tracing::error!(
                                        target: crate::daemon::logging::HANDOVER_TARGET,
                                        %reason,
                                        abort_result = ?other,
                                        "Handover transfer failed ({reason}) and predecessor AbortHandover returned {other:?}; exported sessions stay paused on the predecessor"
                                    );
                                }
                            }
                            if crate::daemon::handover_request::candidate_exits_cleanly(
                                handover_expires_at.is_some(),
                                rolled_back,
                            ) {
                                tracing::warn!(target: crate::daemon::logging::HANDOVER_TARGET, %reason, expired_before_commit, "HandoverCandidate aborted before commit; predecessor resumed, exiting 0");
                                if let Some(expires_at) = handover_expires_at {
                                    crate::daemon::handover_request::record_candidate_outcome(
                                        legacy_path,
                                        crate::daemon::handover_request::OUTCOME_ABORTED,
                                        expires_at,
                                    )
                                    .await;
                                }
                                crate::daemon::supervisor_linux::notify_ready();
                                return Ok(());
                            }
                            return Err(reason);
                        }
                    }
                }
            } else {
                let sessions = legacy_peer.list_sessions().await?;
                let route = crate::daemon::manifest::HandoverRoute {
                    legacy_socket_path: legacy_path.clone(),
                    sessions,
                };
                ferryx_foundation::blocking::run_blocking(move || {
                    crate::daemon::manifest::HandoverManifest::update_at_path(
                        &crate::daemon::manifest::get_manifest_path(),
                        |manifest| manifest.add_or_update_route(route),
                    )
                    .map_err(|error| {
                        ferryx_foundation::ipc_error::IpcError::internal(format!(
                            "Failed to persist predecessor route before handover: {error}"
                        ))
                    })?;
                    Ok(())
                })
                .await
                .map_err(|error| error.to_string())?;

                let commit_resp = legacy_peer
                    .send_request(&DaemonRequest::CommitHandover {
                        legacy_socket_path: None,
                    })
                    .await?;
                if !matches!(commit_resp, DaemonResponse::CommitHandoverOk) {
                    return Err(format!("CommitHandover failed: {commit_resp:?}"));
                }
                crate::daemon::supervisor_linux::notify_main_pid_ready();
                self.session_router.add_legacy_peer(legacy_peer);
            }
        }

        #[cfg(unix)]
        let adopted_authority = inherited_canonical.is_some();
        #[cfg(not(unix))]
        let adopted_authority = false;
        #[cfg(unix)]
        let locks_installed = adopted_authority || cross_rename_locks_installed;
        #[cfg(not(unix))]
        let locks_installed = adopted_authority;
        // The ordinary acquire/bind path is skipped when authority was adopted: the inherited
        // lock fds were already installed by install_adopted_authority.
        if !locks_installed {
            let lock_files = acquire_daemon_locks_off_runtime(
                get_persistent_lock_path(),
                lock_path.clone(),
                crate::daemon::handover::successor_wait_from_env()
                    .map(|wait| std::time::Instant::now() + wait),
            )
            .await?;
            self.handover_manager.set_lock_files(lock_files);
        }
        // The store was read at construction. The previous owner may have written since, and
        // writes nothing once its locks are ours, so this read is the one to serve. A committed
        // successor must not end its start over it.
        if let Err(error) = self.session_service.pane_continuity.reload().await {
            tracing::error!(%error, "Could not reload the pane continuity files");
        }
        // Publish who owns the locks so launchers can tell this daemon from a reused pid, and
        // clear the launcher's pending-start marker. A failure only weakens admission to
        // Unknown (never a second start), so it is logged rather than fatal.
        let admission_paths = crate::daemon::owner_admission::AdmissionPaths::for_runtime();
        // A failed publication is retried every second on its own task (todo 8); serving does
        // not wait for it.
        // Read first: the publication replaces what the previous daemon left.
        let owner_path = admission_paths.owner.clone();
        let previous_owner =
            ferryx_foundation::task::spawn_blocking(move || read_previous_owner(&owner_path))
                .await
                .unwrap_or_default();
        Arc::clone(&self).spawn_owner_publication(admission_paths, previous_owner);

        // Durable admission opens before a single listener exists: the data listener, the
        // one-release legacy listener and the control endpoint all start accepting below, and a
        // reservation left in the log by a daemon that died mid-spawn must already be charged when
        // the first create can arrive. A log that cannot be read is never replaced by an empty one
        // -- an empty ledger would claim the count is zero -- so the hub is left refusing every
        // create with `ADMISSION_STORE_UNUSABLE` while the sessions already running keep being
        // served.
        //
        // Disk I/O, so it runs on a blocking worker.
        let admission_path = crate::terminal::admission_store::admission_path_for(&runtime_dir);
        let admission_log = admission_path.display().to_string();
        let opening_hub = Arc::clone(self.terminal_service.output_hub());
        let opened = ferryx_foundation::blocking::run_blocking(move || {
            Ok(opening_hub.open_durable_admission(&admission_path))
        })
        .await;
        let hub = Arc::clone(self.terminal_service.output_hub());
        match opened {
            Ok(Ok(ledger)) => tracing::info!(
                path = %admission_log,
                budget_bytes = ?hub.budget_bytes(),
                min_session_bytes = ?hub.min_session_bytes(),
                admission_limit = ?hub.admission_ceiling().map(|ceiling| ceiling.limit),
                charged = ledger.charged(),
                pending = ledger.pending(),
                "durable admission opened"
            ),
            Ok(Err(error)) => tracing::error!(
                path = %admission_log,
                %error,
                "ADMISSION_STORE_UNUSABLE: the durable reservation log cannot be read; every \
                 create will be refused while the running sessions keep being served"
            ),
            // The blocking worker itself failed. That is not a reason to abort a boot that can
            // still serve its running sessions, but it does mean the charge was never
            // reconstructed, so admission is refused exactly as for a corrupt log.
            Err(error) => {
                tracing::error!(
                    path = %admission_log,
                    %error,
                    "ADMISSION_STORE_UNUSABLE: the durable reservation log could not be opened \
                     off the runtime; every create will be refused"
                );
                hub.refuse_admission(crate::terminal::admission_store::StoreError::Io {
                    op: "run_blocking",
                    message: error.to_string(),
                });
            }
        }

        // The previous owner stopped writing before its locks were ours. Opened before the listeners
        // and the restores, which read what that daemon left. A pane without a log still works.
        // The test-support constructor shares `remote_sessions_path` with a daemon that already
        // holds these logs: `open` would take them over, so a second owner of the same path keeps
        // none.
        let scrollback_dir = self.remote_sessions_path.with_file_name("scrollback");
        if crate::terminal::scrollback_store::claim_dir(&scrollback_dir) {
            let opened = ferryx_foundation::task::spawn_blocking(move || {
                use crate::terminal::scrollback_store::{ScrollbackLimits, ScrollbackStore};
                ScrollbackStore::open(&scrollback_dir, ScrollbackLimits::default())
            })
            .await;
            match opened {
                Ok(Ok(store)) => hub.install_scrollback(store),
                Ok(Err(error)) => {
                    tracing::error!(%error, "scrollback will not survive a crash of this daemon")
                }
                Err(error) => {
                    tracing::error!(%error, "scrollback will not survive a crash of this daemon")
                }
            }
        }

        // Keeper startup fills these in on a platform that has a keeper; elsewhere they stay
        // empty and only the local PTYs are reconciled below.
        #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
        let mut recovered_keeper_sessions: Vec<String> = Vec::new();
        #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
        let mut vanished_keeper_sessions: Vec<String> = Vec::new();
        #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
        let mut vanished_keeper_principals: Vec<String> = Vec::new();
        // Sessions the keeper pass attached; None until it completes. A committed handover's
        // accounting credits a keeper session only when this pass really attached it.
        #[cfg(target_os = "macos")]
        let mut keeper_attached: Option<std::collections::HashSet<String>> = None;

        // The vault broker starts before the keeper pass, not merely before readiness.
        // `getCapabilities` advertises `vaultBrokerV1` only while this generation holds the writer
        // lock, so a client released by the readiness signal must already see the final capability
        // set. The keeper pass also revokes the capability of any keeper pane it finds gone, and
        // that revocation can only reach a broker that is already serving: with the broker started
        // afterwards, every such revocation would be recorded for the next generation instead.
        //
        // A successor here retries the predecessor's still-held `broker.lock` for up to ten
        // seconds. A broker that cannot start (no keychain, a foreign owner) is recorded and the
        // daemon serves on.
        //
        // Tests that pin the capability list never start it unless they isolate a home: the
        // broker's writer lock is per home, not per runtime dir, so an unisolated test would take
        // the developer's real vault.
        if crate::vault::broker_starts_in_this_process() {
            #[cfg(feature = "hub")]
            ferryx_hub::vault_pass::install(Arc::new(crate::vault::SupervisorPasses(Arc::clone(
                &self.vault,
            ))));
            let terminal_service = Arc::clone(&self.terminal_service);
            self.vault.set_on_ready(Arc::new(move || {
                #[cfg(unix)]
                if let Some(keeper) = terminal_service.keeper() {
                    let handed_off = keeper.replay_pending_vault_revocations();
                    if !handed_off.is_empty() {
                        tracing::info!(
                            handed_off = handed_off.len(),
                            "replayed queued keeper vault revocations on broker readiness"
                        );
                    }
                }
                #[cfg(not(unix))]
                let _ = &terminal_service;
                // Vault MCP server registration is explicitly user-triggered from Settings
                // (`mcp.install_detected` / `mcp.set`), never mutated silently on cold boot.
            }));
            // Install the browser fill handler before the holder and the broker use it. Desktop tabs
            // go to the app over a metadata-only local socket (DENIED without the app); this
            // daemon's own headless tabs are filled here.
            self.vault
                .set_browser_fill_handler(Some(Arc::new(crate::vault::TabFillHandler::new(
                    crate::vault::GuiBrowserFillProxy::for_runtime(),
                    self.remote_state.headless_browser(),
                    &self.vault,
                ))));
            // Before the first start: no agent connection is ever served ungated.
            self.vault.set_peer_gate(Arc::new(self.vault_gate()));
            let vault_home = crate::vault::vault_home();
            self.vault
                .restore_holder(&vault_home, &self.paired_hosts)
                .await;
            self.vault.start(vault_home).await;
            // Enrolls this vault on paired machines and keeps them in sync from here on.
            crate::vault::auto_sync::spawn(Arc::clone(&self.vault), self.paired_hosts.clone());
        }
        // Open the daemon-owned browser registry after handover commit (and daemon locks) and
        // before listeners accept clients, so `browserRegistryV1` reflects real lock ownership
        // and a handover successor inherits the predecessor's exact revision once `registry.lock`
        // is released.
        let _ = self
            .browser_registry
            .open_for_serving(handover_from.is_some())
            .await;
        // Start the daemon's browser sync loop now that `registry.sqlite` is open and daemon
        // locks are held. It holds `<data>/browser/sync.lock` and pauses automatically if an
        // older desktop app without `browserSyncV1` attaches.
        self.browser_sync.start_background_loop();
        // Keeper startup runs on a blocking worker because it touches the filesystem, and it is
        // finished before readiness, so every session the keeper still holds from an earlier build
        // has its pump here before a client released by the readiness signal can ask for it. New
        // panes never go to the keeper: this daemon opens every master itself.
        #[cfg(target_os = "macos")]
        {
            let terminal_service = Arc::clone(&self.terminal_service);
            let vault = Arc::clone(&self.vault);
            let discovery = ferryx_foundation::blocking::run_blocking(move || {
                crate::daemon::keeper_startup::start_production(
                    Arc::clone(&terminal_service),
                    vault,
                )
                .map_err(ferryx_foundation::ipc_error::IpcError::internal)
            })
            .await;
            match discovery {
                Ok(report) => {
                    recovered_keeper_sessions = report.sessions.clone();
                    vanished_keeper_sessions = report.vanished.clone();
                    vanished_keeper_principals = report.vanished_principals.clone();
                    keeper_attached = Some(report.attached.iter().cloned().collect());
                    tracing::info!(
                        keeper_live = report.keeper_live,
                        sessions = report.sessions.len(),
                        adopted = report.adopted.len(),
                        kept = report.kept.len(),
                        retired = report.retired,
                        exit_pending = report.exit_pending,
                        vanished = report.vanished.len(),
                        "keeper startup pass finished"
                    )
                }
                Err(error) => tracing::warn!(%error, "keeper startup pass did not complete"),
            }
        }
        // The handover's session accounting: written off the startup path, after the keeper pass,
        // so a keeper session counts as reattached only when this successor attached it. Without
        // a keeper (every platform but macOS) no session is keeper-owned.
        #[cfg(unix)]
        if let Some(pending) = pending_accounting.take() {
            #[cfg(target_os = "macos")]
            let keeper_attached = keeper_attached.take();
            #[cfg(not(target_os = "macos"))]
            let keeper_attached = Some(std::collections::HashSet::new());
            ferryx_foundation::task::spawn(
                crate::daemon::handover_request::record_session_accounting(
                    pending,
                    keeper_attached,
                ),
            );
        }

        // Sessions this boot inherited are already running, so charging them must not consult the
        // ceiling: recovery is not a new admission. This runs after the keeper pass because the
        // keeper's sessions are only known once it has answered, and still before a listener can
        // accept a create, so no spawn can observe a half-reconciled charge. Counting is
        // set-based, so a session that a previous boot already charged is not charged twice, and a
        // session that is both keeper-owned and locally listed is counted once.
        //
        // The keeper pass spawns nothing, so nothing is admitted between it and this charge.
        //
        // The call is made even when the log is unusable: the budget accounting is independent of
        // the ledger, and skipping it would leave recovered panes outside the budget entirely. It
        // writes nothing when there is no ledger, so it cannot claim a durable charge that does
        // not exist.
        let mut recovered = self.terminal_service.list_sessions();
        recovered.extend(recovered_keeper_sessions);
        recovered.sort();
        recovered.dedup();
        let durable_reconcile = hub.admission_refusal().is_none();
        let reconcile_hub = Arc::clone(&hub);
        match ferryx_foundation::blocking::run_blocking(move || {
            Ok(reconcile_hub.note_recovered_sessions(&recovered))
        })
        .await
        {
            Ok(Ok(accounting)) => tracing::info!(
                counted = accounting.counted,
                bound_reservations = accounting.bound_reservations,
                durable = durable_reconcile,
                "durable admission reconciled against the live sessions"
            ),
            Ok(Err(error)) => tracing::error!(
                %error,
                "ADMISSION_STORE_UNUSABLE: recovered sessions could not be charged; every create \
                 will be refused"
            ),
            Err(error) => tracing::error!(%error, "recovered sessions could not be charged"),
        }

        // A session the durable table expected and the keeper no longer holds is gone. Its
        // reservation is `Bound`, which proves the spawn was acknowledged, so no delayed request
        // can still fork and the slot is safe to release -- leaving it charged would leak
        // capacity for the life of every future boot. Still-reserved entries are not released:
        // for those the request may yet land.
        if !vanished_keeper_sessions.is_empty() {
            let vanished_count = vanished_keeper_sessions.len();
            let release_hub = Arc::clone(&hub);
            let _ = ferryx_foundation::blocking::run_blocking(move || {
                let Some(ledger) = release_hub.admission() else {
                    return Ok(());
                };
                for session_id in &vanished_keeper_sessions {
                    if let Err(error) = ledger.end_session(session_id) {
                        tracing::warn!(
                            %session_id,
                            %error,
                            "a vanished session's admission slot could not be released"
                        );
                    }
                }
                Ok(())
            })
            .await;
            tracing::info!(
                vanished = vanished_count,
                "released admission slots for sessions the keeper no longer holds"
            );
        }

        // A vanished session's record was forgotten by the reconcile above. Reconcile already
        // queued these principals durably in the same save, so a broker that cannot record the
        // revocation here is retried from that queue rather than losing the capability.
        for principal in vanished_keeper_principals {
            if !self
                .vault
                .spawn_revocation(principal.clone(), String::new(), String::new())
            {
                tracing::warn!(
                    principal,
                    "a vanished session's revocation was not recorded durably; it stays queued \
                     for the next pass"
                );
            }
        }

        // Clean up stale socket only after lock acquisition and safe ownership check.
        if !adopted_authority {
            remove_stale_socket_after_lock(&socket_path)?;
        }

        #[cfg(unix)]
        let listener = match inherited_canonical.take() {
            Some(inherited) => UnixListener::from_std(inherited)
                .map_err(|e| format!("Failed to serve the inherited daemon listener: {e}"))?,
            None => UnixListener::bind(&socket_path).map_err(|e| {
                format!(
                    "Failed to bind UDS socket at {}: {e}",
                    socket_path.display()
                )
            })?,
        };
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            self.handover_manager.register_authority_listener(
                crate::daemon::handover::AuthorityListenerRole::Canonical,
                listener.as_raw_fd(),
            )?;
        }

        #[cfg(not(unix))]
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| format!("Failed to bind TCP listener on localhost: {e}"))?;

        #[cfg(not(unix))]
        {
            let port = listener
                .local_addr()
                .map_err(|e| format!("Failed to get local port: {e}"))?
                .port();
            // Publish the pair as one unit, in the order the reader depends on: the token is this
            // boot's only client credential and is on disk before the accept loop admits a
            // connection, and the port is the marker a client keys on, so it is published last.
            publish_transport_rendezvous(
                &socket_path,
                &get_transport_token_path(),
                port,
                &self.transport_token,
            )
            .map_err(|e| format!("Failed to publish daemon port and token: {e}"))?;
        }

        // Ensure 0600 mode
        validate_safe_ownership_and_type(&socket_path, RuntimeNodeKind::Socket)?;
        #[cfg(unix)]
        fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600))
            .map_err(|error| format!("Failed to secure daemon socket: {error}"))?;
        self.note_published_endpoint(&socket_path);
        #[cfg(not(unix))]
        self.note_published_endpoint(&get_transport_token_path());

        tracing::info!("Ferryx daemon listening on {}", socket_path.display());
        if handover_from.is_some() {
            tracing::info!(
                target: crate::daemon::logging::HANDOVER_TARGET,
                socket = %socket_path.display(),
                "Handover successor is serving"
            );
        }
        self.spawn_workspace_boot_scan();

        // control-v1: bound right after the data listener, only while this process holds the
        // daemon locks. A committed HandoverCandidate binds it here too: without it the next GUI
        // would see a pre-plan daemon and could never upgrade it again.
        self.bind_control_endpoint().await?;

        // Every start adopts every route in the manifest, handover or not (todo 8): routes are
        // direct, so a successor talks to each generation that still owns sessions over that
        // generation's own legacy socket. adopt_routes_from_manifest skips peers already added.
        if let Err(error) = self.session_router.adopt_routes_from_manifest().await {
            // A committed successor already owns the adopted sessions; ending its start here
            // would kill them, so only the routes to older generations are lost.
            if handover_from.is_none() {
                return Err(error);
            }
            tracing::error!(target: crate::daemon::logging::HANDOVER_TARGET, %error, "Could not adopt the handover routes after a committed handover");
        }
        // Routes a daemon from before the rename wrote live in its own runtime dir.
        if let Some(legacy_manifest) =
            get_legacy_runtime_dir().map(|dir| dir.join("handover_routes.json"))
        {
            // Only a pre-rename daemon writes this file; a bad one must not stop this start.
            if let Err(error) = self
                .session_router
                .adopt_routes_from_manifest_at(legacy_manifest)
                .await
            {
                tracing::warn!(%error, "Could not adopt the pre-rename handover routes");
            }
        }

        // Before anything below writes `remote_sessions.json`.
        let identity = predecessor.and_then(|peer| peer.handshake_identity());
        let generation = self
            .open_pane_generation(handover_from.is_some(), identity, previous_owner)
            .await;
        #[cfg(unix)]
        self.session_service
            .record_adopted_panes(self.terminal_service.take_adopted_ends())
            .await;

        if handover_from.is_none() {
            self.restore_remote_sessions_at(self.remote_sessions_path.clone())
                .await?;
        } else if let Some(legacy) = handover_from.clone() {
            // The committed predecessor wrote its supervisor lease into the decision record;
            // the lease client started with the hub renews it (plan todo 9). The conversations it
            // learned from its agents are taken before anything here observes those agents.
            let manager = Arc::clone(&self.handover_manager);
            match ferryx_foundation::blocking::run_blocking(move || {
                manager.adopt_recorded_supervisor_lease(&legacy);
                Ok(HandoverManager::recorded_agent_conversations(&legacy))
            })
            .await
            {
                Ok(conversations) => self.adopt_learned_conversations(conversations),
                Err(error) => {
                    tracing::warn!(%error, "Could not read the state handed over at commit");
                }
            }
            self.adopt_described_conversations(described).await;
        }
        if handover_from.is_some() {
            self.import_input_ack_snapshots().await;
        }
        self.follow_adopted_panes();
        // Until the role panes an earlier run left are known, every pane counts as one the hub
        // may resume: no queued send fails as if its pane were gone.
        ferryx_agent_control::resume_hold::holds().begin_loading();
        self.session_service.hold_role_panes_for_resume().await;

        // Every session this daemon has is known by now, and nothing has been accepted yet.
        self.session_service
            .plan_pane_recovery(handover_from.is_some(), generation)
            .await;
        // One release of compatibility: GUIs from before the rename dial /tmp/rorca-{uid}. This
        // listener accepts at once, so it opens only now that recovery is planned.
        #[cfg(unix)]
        Arc::clone(&self).spawn_legacy_socket_listener(inherited_legacy_compat.take());

        // Both platform listeners share this call site: unix binds the socket path, every other
        // platform binds a loopback TCP port. This runs before the readiness signal below: a
        // client released by that signal can spawn a pane immediately, and the pane reads its
        // agent-state endpoint from disk as it spawns, so a listener started afterwards leaves
        // that pane with no endpoint for its whole lifetime.
        // Crash recovery runs before readiness admits the first spawn: custody that panes of an
        // earlier run still hold in the ledger is released unless their session lives on.
        self.reconcile_pane_custody().await;
        self.session_service.watch_launch_profiles();
        let agent_state_ingress = self.spawn_agent_state_listener();
        self.spawn_foreground_observer();
        self.session_service.spawn_pane_record_sync();
        // A pane spawned as another pane's child reports its block or stall to that parent.
        crate::daemon::parent_notice::spawn(&self.remote_state);
        // The typing gate's record of which panes hold a started agent.
        crate::remote::server::agent_control_service::typing_gate::spawn_presence_feed(
            &self.remote_state,
        );
        // Sessions are restored: turns recorded before a restart are judged and watched again,
        // whether or not the remote gateway is on.
        let turn_state = Arc::clone(&self.remote_state);
        ferryx_foundation::task::spawn(async move {
            crate::remote::server::agent_control_service::turns::start(&turn_state).await;
        });
        #[cfg(feature = "mail")]
        crate::daemon::mail_watcher_host::spawn(&self.remote_state);
        self.spawn_paired_host_probe(crate::paired_host::client::PROBE_CADENCE);
        self.spawn_account_reconcile(ACCOUNT_RECONCILE_INTERVAL);
        self.spawn_account_probe_scheduler(crate::agent_accounts::PROBE_SCHEDULER_TICK);
        self.spawn_paired_host_route_forwarder();
        self.start_paired_fleet();
        // Reconcile an external remote desktop worker. The in-process host starts on the first
        // request that needs it, never here. This may block on the worker pipe, so it runs on a
        // blocking worker and never delays readiness.
        #[cfg(feature = "remote-desktop")]
        {
            let host = Arc::clone(&self.remote_state.remote_desktop);
            drop(ferryx_foundation::task::spawn_blocking(move || {
                host.restore()
            }));
        }
        // A successor of a handover leaves the installed reporter, plugin and hooks alone while an
        // adopted pane runs an agent: those agents watch the folders and reload what changes
        // under them, and a message typed while one reloads is lost (sps-fix3-queue,
        // nirvana-build: a handover rewrote ferryx-agent-state.ts, maho hot-reloaded it and never
        // saw the next message). It installs this build's copies once no agent runs, so later
        // panes get them; a cold start, which has no running agents, installs them at once.
        if handover_from.is_none() {
            crate::daemon::agent_extension::install_agent_state_extension_if_enabled(
                &self.agent_integration,
            );
        } else {
            self.spawn_install_once_no_agent_runs();
        }
        self.spawn_git_guard_staging();
        self.spawn_trash_sweeper(TRASH_SWEEP_INTERVAL);
        self.start_browser_agent_server(handover_from.is_some());

        // Cooperatively drain retained SSH/paired sessions from adopted legacy peers after all
        // successor runtime services (agent-state listener, paired-host probes) are running and
        // before releasing readiness / accepting public connections. Bounded to 3s so a slow or
        // unresponsive peer never stalls boot; `spawn_post_handover_drain` completes any remainder
        // and sweeps the retired predecessor's LaunchAgent plist once its PID exits.
        if let Some(ref legacy) = handover_from {
            if !self.session_router.legacy_peers().is_empty() {
                if let Ok(drained) = tokio::time::timeout(
                    Duration::from_secs(3),
                    self.session_service
                        .drain_retained_sessions(&self.paired_hosts),
                )
                .await
                {
                    if drained > 0 {
                        tracing::info!(
                            drained,
                            "Cooperatively drained retained SSH/paired sessions before opening public accept loop"
                        );
                    }
                }
            }
            self.clone().spawn_post_handover_drain(Some(legacy.clone()));
        }
        #[cfg(unix)]
        self.clone().spawn_predecessor_retirement();

        // The ingress outcome is observed and recorded before readiness is released, so a boot
        // that announces itself ready without a usable ingress is reported rather than inferred.
        self.settle_agent_state_ingress(agent_state_ingress, || {
            if let Some(tx) = ready_tx {
                let _ = tx.send(());
            }
        });
        // Planned panes come back once clients can watch them.
        let restoring = Arc::clone(&self.session_service);
        ferryx_foundation::task::spawn(async move {
            Arc::clone(&restoring).run_pane_restores().await;
            // After the restores: the pane records are open for writing by then.
            restoring.finish_recorded_removals().await;
        });

        ferryx_foundation::task::spawn(async {
            let mut ticks = tokio::time::interval(Duration::from_secs(30));
            ticks.tick().await;
            loop {
                ticks.tick().await;
                if let Some(line) = crate::daemon::perf_counters::take_summary_line() {
                    if let Err(error) = ferryx_foundation::blocking::run_blocking(move || {
                        crate::daemon::logging::append_record(&line);
                        Ok(())
                    })
                    .await
                    {
                        tracing::warn!(%error, "Failed to append daemon performance summary");
                    }
                }
            }
        });

        if self.remote_state.config.read().mode != RemoteNetworkMode::Off
            || self
                .remote_state
                .auth_manager
                .holds_live_ssh_login_grant_device()
        {
            match effective_gateway_port() {
                Ok(port) => {
                    if let Some(error) = self.restore_remote_gateway_once(port).await {
                        ferryx_foundation::task::spawn(
                            Arc::clone(&self).retry_remote_gateway_restore(
                                port,
                                error,
                                crate::daemon::gateway_restore::FIRST_DELAY,
                            ),
                        );
                    }
                }
                Err(error) => {
                    tracing::warn!("Failed to restore daemon remote gateway listener: {error}");
                }
            }
        }

        loop {
            // Public accepts stop while a commit is decided and forever once this daemon has
            // handed its listener to a successor (todo 8); the legacy socket is not gated. Once
            // handed over, this copy is closed: a draining predecessor that kept it left the
            // path connectable with nobody accepting after the successor retired (run-int1
            // Q08b), and it keeps serving its retained sessions on the legacy socket until
            // check_retirement_if_empty exits the process.
            let Some(accepted) = self
                .handover_manager
                .gated_accept(|| listener.accept())
                .await
            else {
                drop(listener);
                std::future::pending::<()>().await;
                unreachable!("pending never resolves");
            };
            match accepted {
                Ok((stream, _)) => {
                    self.handover_manager
                        .note_accept(crate::daemon::handover::AuthorityListenerRole::Canonical);
                    let server = Arc::clone(&self);
                    ferryx_foundation::task::spawn(async move {
                        #[cfg(unix)]
                        server.handle_unix_client(stream).await;
                        #[cfg(windows)]
                        server.handle_tcp_client(stream).await;
                        #[cfg(not(any(unix, windows)))]
                        server.handle_client(stream).await;
                    });
                }
                Err(e) => {
                    tracing::error!("Daemon accept error: {e}");
                    break;
                }
            }
        }

        Ok(())
    }

    /// Starts the daemon's local browser agent endpoint (`browser-daemon.sock` /
    /// `browser-daemon.port`) backed by `HeadlessBrowserBackend` (or `NoEngineBrowserAgentHost`
    /// when built without `desktop`) and coordinates single-writer authority lock handover
    /// whenever the desktop app attaches or detaches.
    fn start_browser_agent_server(self: &Arc<Self>, is_handover: bool) {
        let event_tx = self.remote_event_tx.clone();
        let event_sink: crate::browser::agent::EventSink = Arc::new(move |event, payload| {
            let _ = event_tx.send(DaemonRemoteEvent {
                event: event.to_string(),
                payload,
            });
        });
        let data_dir = ferryx_browser_host::browser::agent::runtime::production_data_dir();

        #[cfg(all(
            feature = "desktop-host",
            any(target_os = "windows", target_os = "macos", target_os = "linux")
        ))]
        let host: Arc<dyn crate::browser::agent::BrowserAgentHost> =
            match self.remote_state.headless_browser() {
                Some(headless) => Arc::new(crate::browser::agent::DaemonBrowserAgentHost::new(
                    headless,
                    Some(event_sink),
                    data_dir.clone(),
                )),
                None => Arc::new(crate::browser::agent::NoEngineBrowserAgentHost::new(
                    Some(event_sink),
                    data_dir.clone(),
                )),
            };

        #[cfg(not(all(
            feature = "desktop-host",
            any(target_os = "windows", target_os = "macos", target_os = "linux")
        )))]
        let host: Arc<dyn crate::browser::agent::BrowserAgentHost> =
            Arc::new(crate::browser::agent::NoEngineBrowserAgentHost::new(
                Some(event_sink),
                data_dir.clone(),
            ));

        self.remote_state.set_browser_agent_host(Arc::clone(&host));

        let endpoint_path = ferryx_browser_host::browser_cli::daemon_browser_cli_socket_path();
        match ferryx_browser_host::browser_cli::start_browser_agent_server_at_path_managed(
            Arc::clone(&host),
            &endpoint_path,
        ) {
            Ok((
                ferryx_browser_host::browser_cli::BrowserCliServerStart::Serving,
                Some(handle),
            )) => {
                self.note_published_endpoint(&endpoint_path);
                self.note_published_endpoint(
                    &ferryx_browser_host::browser_cli::browser_cli_endpoint_token_path(
                        &endpoint_path,
                    ),
                );
                *self.browser_agent_server.lock() = Some(handle);
                tracing::info!(
                    path = %endpoint_path.display(),
                    "Daemon browser agent endpoint listening"
                );
            }
            Ok((ferryx_browser_host::browser_cli::BrowserCliServerStart::ServedByPeer, _))
                if is_handover =>
            {
                // During handover, the retiring predecessor stops its browser agent listener in
                // `on_commit`; wait briefly for it to drop the endpoint lock and claim it.
                let server = Arc::clone(self);
                let endpoint_path = endpoint_path.clone();
                ferryx_foundation::task::spawn(async move {
                    for _ in 0..40 {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        match ferryx_browser_host::browser_cli::start_browser_agent_server_at_path_managed(
                            Arc::clone(&host),
                            &endpoint_path,
                        ) {
                            Ok((
                                ferryx_browser_host::browser_cli::BrowserCliServerStart::Serving,
                                Some(handle),
                            )) => {
                                server.note_published_endpoint(&endpoint_path);
                                server.note_published_endpoint(
                                    &ferryx_browser_host::browser_cli::browser_cli_endpoint_token_path(
                                        &endpoint_path,
                                    ),
                                );
                                *server.browser_agent_server.lock() = Some(handle);
                                tracing::info!(
                                    path = %endpoint_path.display(),
                                    "Daemon browser agent endpoint listening after handover"
                                );
                                return;
                            }
                            Ok((
                                ferryx_browser_host::browser_cli::BrowserCliServerStart::ServedByPeer,
                                _,
                            )) => continue,
                            Ok((ferryx_browser_host::browser_cli::BrowserCliServerStart::Serving, None)) => {
                                return;
                            }
                            Err(error) => {
                                tracing::warn!(
                                    %error,
                                    path = %endpoint_path.display(),
                                    "Daemon could not start browser agent endpoint after handover"
                                );
                                return;
                            }
                        }
                    }
                    tracing::warn!(
                        path = %endpoint_path.display(),
                        "Predecessor held daemon browser agent endpoint lock past handover window"
                    );
                });
            }
            Ok((ferryx_browser_host::browser_cli::BrowserCliServerStart::ServedByPeer, _)) => {
                tracing::info!(
                    path = %endpoint_path.display(),
                    "Another daemon already serves the browser agent endpoint"
                );
            }
            Ok((ferryx_browser_host::browser_cli::BrowserCliServerStart::Serving, None)) => {}
            Err(error) => {
                tracing::warn!(
                    %error,
                    path = %endpoint_path.display(),
                    "Daemon could not start browser agent endpoint"
                );
            }
        }

        // Hand over `<data>/browser/agent-authority.lock` whenever a desktop app attaches or
        // leaves, so there is always a single writer for `<data>/browser/agent-authority.json`.
        let mut desktop_streams = self
            .session_service
            .workspace_service
            .desktop_stream_count();
        ferryx_foundation::task::spawn(async move {
            let initial_count = *desktop_streams.borrow_and_update();
            if initial_count == 0 {
                if let Err(error) =
                    ferryx_browser_host::browser::agent::runtime::reacquire_authority(
                        data_dir.as_deref(),
                        ferryx_browser_host::browser::agent::runtime::AUTHORITY_HANDOVER_TIMEOUT,
                    )
                    .await
                {
                    tracing::warn!(
                        %error,
                        "daemon browser agent authority initial acquire failed"
                    );
                }
            }
            let mut had_desktop = initial_count > 0;
            while desktop_streams.changed().await.is_ok() {
                let has_desktop = *desktop_streams.borrow_and_update() > 0;
                if has_desktop == had_desktop {
                    continue;
                }
                had_desktop = has_desktop;
                if has_desktop {
                    if let Err(error) =
                        ferryx_browser_host::browser::agent::runtime::release_authority_for_handover().await
                    {
                        tracing::warn!(
                            %error,
                            "daemon could not release browser agent authority lock on desktop attach"
                        );
                    }
                } else if let Err(error) =
                    ferryx_browser_host::browser::agent::runtime::reacquire_authority(
                        data_dir.as_deref(),
                        ferryx_browser_host::browser::agent::runtime::AUTHORITY_HANDOVER_TIMEOUT,
                    )
                    .await
                {
                    tracing::warn!(
                        %error,
                        "daemon could not reacquire browser agent authority lock after desktop detach"
                    );
                }
            }
        });
    }

    pub(super) fn resource_probes(&self) -> Vec<crate::daemon::resource_usage::SessionProbe> {
        self.terminal_service
            .list_sessions()
            .into_iter()
            .filter_map(|session_id| {
                let session = self.terminal_service.get_session(&session_id)?;
                Some(crate::daemon::resource_usage::SessionProbe {
                    session_id,
                    pid: session.pid(),
                    worktree_path: session
                        .worktree_path()
                        .map(|path| path.to_string_lossy().into_owned()),
                })
            })
            .collect()
    }

    /// Publishes owner.json naming this daemon; failures are retried on a 1 s task.
    pub(super) fn spawn_owner_publication(
        self: Arc<Self>,
        paths: crate::daemon::owner_admission::AdmissionPaths,
        unmarked: Option<PreviousOwner>,
    ) -> tokio::task::JoinHandle<u32> {
        use crate::daemon::owner_admission::{
            current_generation_key, publish_owner, publish_owner_until_published,
            OWNER_PUBLISH_RETRY,
        };
        let epoch = self.epoch;
        ferryx_foundation::task::spawn(async move {
            let generation_key =
                ferryx_foundation::blocking::run_blocking(|| Ok(current_generation_key()))
                    .await
                    .unwrap_or_else(|_| env!("FERRYX_APP_VERSION").to_string());
            publish_owner_until_published(
                || {
                    let paths = paths.clone();
                    let generation_key = generation_key.clone();
                    let fault = self.owner_publish_fault();
                    async move {
                        if fault {
                            return Err("Injected owner.json publication failure".to_string());
                        }
                        ferryx_foundation::blocking::run_blocking(move || {
                            if owner_publish_held() {
                                return Err(ferryx_foundation::ipc_error::IpcError::internal(
                                    "Injected owner.json publication hold",
                                ));
                            }
                            publish_owner(&paths, &generation_key, epoch, unmarked)
                                .map_err(ferryx_foundation::ipc_error::IpcError::internal)
                        })
                        .await
                        .map_err(|error| error.to_string())
                    }
                },
                || -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
                    Box::pin(tokio::time::sleep(OWNER_PUBLISH_RETRY))
                },
            )
            .await
        })
    }

    /// Consumes one injected owner.json publication failure, if armed (QA:
    /// FERRYX_QA_OWNER_PUBLISH_FAILURES=n under local-split-qa).
    pub(super) fn owner_publish_fault(&self) -> bool {
        #[cfg(feature = "local-split-qa")]
        {
            static REMAINING: std::sync::OnceLock<std::sync::atomic::AtomicU32> =
                std::sync::OnceLock::new();
            let remaining = REMAINING.get_or_init(|| {
                std::sync::atomic::AtomicU32::new(
                    std::env::var("FERRYX_QA_OWNER_PUBLISH_FAILURES")
                        .ok()
                        .and_then(|value| value.parse().ok())
                        .unwrap_or(0),
                )
            });
            let mut left = remaining.load(std::sync::atomic::Ordering::SeqCst);
            loop {
                let Some(next) = left.checked_sub(1) else {
                    break false;
                };
                match remaining.compare_exchange_weak(
                    left,
                    next,
                    std::sync::atomic::Ordering::SeqCst,
                    std::sync::atomic::Ordering::SeqCst,
                ) {
                    Ok(_) => break true,
                    Err(current) => left = current,
                }
            }
        }
        #[cfg(not(feature = "local-split-qa"))]
        {
            false
        }
    }
}
