//! Binary upgrade: re-exec, successor spawn and post-handover drain.

use super::*;

#[cfg(unix)]
pub fn perform_daemon_exec_with_path(exe: &std::path::Path) -> Result<(), std::io::Error> {
    use std::os::unix::process::CommandExt;

    tracing::info!("Re-executing daemon with binary at: {}", exe.display());

    let mut cmd = std::process::Command::new(exe);
    cmd.arg("--daemon")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null());
    // The re-executed image keeps this pid, so it is still the unit's main process and reports
    // `READY=1` again at readiness.
    crate::daemon::supervisor_linux::forward_notify_socket(&mut cmd);
    let err = cmd.exec();
    tracing::error!("Daemon exec failed: {err}");
    Err(err)
}

#[cfg(unix)]
pub fn perform_daemon_exec() -> Result<(), std::io::Error> {
    let exe = std::env::current_exe()?;
    perform_daemon_exec_with_path(&exe)
}

impl DaemonServer {
    #[cfg(unix)]
    pub(super) async fn register_committed_login_generation(&self) {
        match ferryx_foundation::blocking::run_blocking(|| {
            crate::daemon::supervisor::register_running_generation_for_login()
                .map_err(ferryx_foundation::ipc_error::IpcError::internal)
        })
        .await
        {
            Ok(changed) => {
                tracing::info!(changed, "Registered the committed generation for login")
            }
            Err(error) => {
                tracing::warn!(%error, "Could not register the committed generation for login")
            }
        }
    }

    #[cfg(unix)]
    pub(super) async fn adopt_and_restore_post_commit_remote_sessions(
        &self,
        legacy_path: &Path,
        cross_rename: bool,
    ) -> crate::daemon::handover_request::PostCommitRestore {
        let mut route_errors: Vec<String> = Vec::new();
        // The predecessor wrote a direct route for every SSH/paired session it kept (todo 8).
        // Adopting it first makes the restore below skip them, so this daemon creates no
        // controller for a session the predecessor still serves.
        if let Err(error) = self.session_router.adopt_routes_from_manifest().await {
            tracing::error!(%error, "Could not adopt the retained-session routes after commit");
            route_errors.push(error);
        }
        if let Some(legacy_manifest) =
            cross_rename.then(|| legacy_path.with_file_name("handover_routes.json"))
        {
            if let Err(error) = self
                .session_router
                .adopt_routes_from_manifest_at(legacy_manifest)
                .await
            {
                tracing::error!(%error, "Could not adopt the pre-rename retained-session routes after commit");
                route_errors.push(error);
            }
        }
        let restore_error = self
            .restore_remote_sessions_at(self.remote_sessions_path.clone())
            .await
            .err();
        if let Some(error) = &restore_error {
            tracing::error!(%error, "Handover committed, but restoring the predecessor's SSH/remote sessions failed; they will reattach on the next daemon start");
        }
        crate::daemon::handover_request::PostCommitRestore {
            route_error: (!route_errors.is_empty()).then(|| route_errors.join("; ")),
            restore_error,
        }
    }

    /// Background post-handover cleanup:
    /// 1. Finishes draining any retained SSH/paired sessions that still remain on adopted legacy
    ///    peers so a retiring predecessor reaches zero live sessions and exits.
    /// 2. Waits (up to 15s) for the retiring predecessor (including pure local-PTY predecessors
    ///    with zero retained routes) to exit, then re-runs login generation registration so
    ///    `retire_older_generations()` prunes now-idle old LaunchAgent plists.
    pub(super) fn spawn_post_handover_drain(self: Arc<Self>, legacy_socket: Option<PathBuf>) {
        ferryx_foundation::task::spawn(async move {
            let peers = self.session_router.legacy_peers();
            if peers.iter().any(|peer| !peer.session_ids().is_empty()) {
                let drained = self
                    .session_service
                    .drain_retained_sessions(&self.paired_hosts)
                    .await;
                if drained > 0 {
                    tracing::info!(
                        drained,
                        "Cooperatively drained remaining retained SSH/paired sessions from retiring predecessor"
                    );
                }
            }
            #[cfg(unix)]
            {
                let mut watch_peers = peers;
                if let Some(legacy_path) = legacy_socket {
                    if !watch_peers
                        .iter()
                        .any(|peer| peer.socket_path() == legacy_path.as_path())
                    {
                        watch_peers.push(Arc::new(crate::daemon::proxy::LegacyPeer::new(
                            legacy_path,
                            Vec::new(),
                        )));
                    }
                }
                // Wait briefly for the retiring predecessor to exit so `launchctl print` sees
                // `RegisteredIdle` and `retire_older_generations()` can delete its stale plist.
                let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
                loop {
                    let mut all_dead = true;
                    for peer in &watch_peers {
                        if !peer.confirmed_dead().await {
                            all_dead = false;
                            break;
                        }
                    }
                    if all_dead || tokio::time::Instant::now() >= deadline {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
                match ferryx_foundation::blocking::run_blocking(|| {
                    crate::daemon::supervisor::register_running_generation_for_login()
                        .map_err(ferryx_foundation::ipc_error::IpcError::internal)
                })
                .await
                {
                    Ok(changed) => {
                        if changed {
                            tracing::info!(
                                "Pruned retired predecessor LaunchAgent plist after handover drain"
                            );
                        }
                    }
                    Err(error) => {
                        tracing::debug!(
                            %error,
                            "Post-handover LaunchAgent retirement sweep did not update plists"
                        );
                    }
                }
            }
        });
    }

    /// Retires older daemon generations this daemon still routes to, without asking anyone: each
    /// keeps its own scrollback budget and PTY state resident (on a 16 GB machine three of them
    /// held 2.5 GB). The first pass waits for a cooperative drain to finish on its own, then a
    /// pass runs every `PASS_INTERVAL` until no route is left. A daemon that is no longer the
    /// active generation stops: its successor retires it and its routes in turn.
    #[cfg(unix)]
    pub(super) fn spawn_predecessor_retirement(self: Arc<Self>) {
        use crate::daemon::session_service::predecessor_retire::{FIRST_PASS_DELAY, PASS_INTERVAL};
        ferryx_foundation::task::spawn(async move {
            tokio::time::sleep(FIRST_PASS_DELAY).await;
            loop {
                if self.handover_manager.status() != crate::daemon::handover::HandoverStatus::Active
                    || self.session_router.legacy_peers().is_empty()
                {
                    return;
                }
                self.session_service
                    .retire_predecessors(&self.paired_hosts)
                    .await;
                tokio::time::sleep(PASS_INTERVAL).await;
            }
        });
    }

    /// Protocol-5 UpgradeBinary path kept unchanged for pre-plan GUIs: the successor is this
    /// daemon's own child. GUIs of this plan never take it; they use control-v1 RequestUpgrade.
    #[cfg(unix)]
    pub fn spawn_legacy_handover_daemon(
        self: Arc<Self>,
        legacy_path: PathBuf,
        listener: UnixListener,
        exe: PathBuf,
    ) {
        // Nothing the successor prints reaches a terminal: its stderr is the pipe this process
        // inherited, and it writes no line to stdout. Its handover records go to `daemon.log` and
        // to `handover-successor.log`, which it writes itself; this line is the predecessor's half.
        tracing::info!(
            successor = %exe.display(),
            legacy_socket = %legacy_path.display(),
            "Spawning successor daemon for handover"
        );
        ferryx_foundation::task::spawn(async move {
            // The successor's stdout goes to its handover log as well, so anything printed there is
            // kept next to its handover records rather than lost in `Stdio::null()`.
            let successor_log =
                Some(get_runtime_dir().join(crate::daemon::logging::HANDOVER_LOG_FILE));
            let successor_stdout = successor_log
                .as_ref()
                .and_then(|path| crate::daemon::logging::open_successor_stdout(path).ok())
                .map(std::process::Stdio::from);
            let mut cmd = std::process::Command::new(exe);
            cmd.arg("--daemon")
                .arg("--handover-from")
                .arg(&legacy_path)
                .stdin(std::process::Stdio::null());
            #[cfg(feature = "local-split-qa")]
            crate::daemon::qa_producers::inject_handover_fault(
                ferryx_foundation::qa_barrier::active_channel().as_deref(),
                &mut cmd,
            );
            // The successor must outlive this predecessor, which retires as soon as the transfer
            // commits; a successor left inside the predecessor's process group would be killed by
            // whatever teardown reaches that group.
            crate::util::detach_launched_child(&mut cmd);
            // Lets the successor take over as the systemd unit's main process once it commits.
            crate::daemon::supervisor_linux::forward_notify_socket(&mut cmd);
            match successor_stdout {
                Some(target) => {
                    cmd.stdout(target);
                }
                None => {
                    cmd.stdout(std::process::Stdio::null());
                }
            }
            if let Err(e) = cmd.spawn() {
                // No successor will ever transfer or decide: leave Prepared now instead of
                // refusing every new session until the abandon timer fires.
                tracing::error!(
                    "Failed to spawn new daemon for handover: {e}; predecessor stays the owner"
                );
                drop(listener);
                self.abandon_prepared_handover(get_runtime_dir()).await;
                return;
            }

            while let Ok((stream, _)) = listener.accept().await {
                let s = Arc::clone(&self);
                ferryx_foundation::task::spawn(async move {
                    s.handle_unix_client(stream).await;
                });
            }
        });
    }

    #[cfg(unix)]
    pub(super) async fn handle_upgrade_binary(
        self: &Arc<Self>,
        new_binary_path: Option<String>,
    ) -> DaemonResponse {
        let Some(target_exe) = resolve_upgrade_target_exe(new_binary_path.as_deref()) else {
            tracing::error!(
                "Daemon upgrade aborted: no launchable executable on disk (requested {:?}, current_exe {:?})",
                new_binary_path,
                std::env::current_exe().ok()
            );
            return daemon_error(
                "Daemon upgrade unavailable: the running daemon's executable no longer \
                          exists on disk and no valid newBinaryPath was supplied",
            );
        };

        // If no explicit new binary path was provided by the GUI, check if upgrade is needed
        if new_binary_path.is_none() {
            let booted_mtime = self.binary_mtime_ms;
            let target_mtime = ferryx_foundation::task::spawn_blocking({
                let exe = target_exe.clone();
                move || get_file_mtime_ms(&exe)
            })
            .await
            .unwrap_or(None);

            if !crate::daemon::client::should_request_upgrade(
                None,
                env!("FERRYX_APP_VERSION"),
                booted_mtime,
                target_mtime,
            ) {
                return DaemonResponse::UpgradeNotNeeded;
            }
        }

        let active_sessions = self.terminal_service.list_sessions();
        // One line per accepted request, so a handover that fires twice stays visible: the desktop's
        // staleness probe and the installer both pass their own binary path, while `None` means the
        // caller left the choice of executable to this daemon.
        tracing::info!(
            requested_binary = ?new_binary_path,
            active_sessions = active_sessions.len(),
            "UpgradeBinary accepted"
        );
        if active_sessions.is_empty() {
            let exe = target_exe.clone();
            ferryx_foundation::task::spawn(async move {
                tokio::time::sleep(Duration::from_millis(200)).await;
                if let Err(e) = perform_daemon_exec_with_path(&exe) {
                    tracing::error!("Failed to re-exec daemon during upgrade: {e}");
                }
            });
            return DaemonResponse::UpgradeScheduled;
        }

        let (legacy_path, _, listener) = match self
            .handover_manager
            .prepare_handover(&self.terminal_service)
        {
            Ok(res) => res,
            Err(e) => return handover_failure_response(Some("Failed to prepare handover"), e),
        };

        Arc::clone(self).spawn_legacy_handover_daemon(legacy_path, listener, target_exe);
        Arc::clone(self).abandon_handover_if_never_transferred();

        DaemonResponse::UpgradeScheduled
    }

    #[cfg(not(unix))]
    pub(super) async fn handle_upgrade_binary(
        self: &Arc<Self>,
        _new_binary_path: Option<String>,
    ) -> DaemonResponse {
        let live_sessions = self.terminal_service.list_sessions().len();
        match crate::daemon::handover::upgrade_action(live_sessions, false) {
            crate::daemon::handover::UpgradeAction::Proceed => {
                if !crate::daemon::handover::idle_upgrade_requested() {
                    tracing::warn!(
                        live_sessions,
                        "Daemon upgrade requested on a platform without session transfer; \
                         Ferryx must be restarted to finish updating (set \
                         FERRYX_DAEMON_IDLE_UPGRADE=1 to allow an idle daemon restart)"
                    );
                    return DaemonResponse::UpgradeUnsupported;
                }
                let exe = match std::env::current_exe() {
                    Ok(exe) => exe,
                    Err(error) => {
                        tracing::warn!(%error, "Daemon upgrade aborted: current executable unknown");
                        return DaemonResponse::UpgradeUnsupported;
                    }
                };
                // The successor waits for our instance lock, so it must be running before we
                // release it. No session is live here, so the exit cannot cost a terminal.
                let mut successor = std::process::Command::new(&exe);
                successor
                    .arg("--daemon")
                    .env("FERRYX_DAEMON_SUCCESSOR", "1")
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null());
                crate::util::detach_launched_child(&mut successor);
                let spawned = successor.spawn();
                match spawned {
                    Ok(child) => {
                        tracing::warn!(
                            pid = child.id(),
                            live_sessions,
                            "Restarting idle daemon: successor spawned, releasing locks and exiting"
                        );
                        ferryx_foundation::task::spawn(async move {
                            let cron = crate::hub_runtime::settle_cron_before_exit();
                            tokio::time::sleep(Duration::from_millis(500)).await;
                            cron.await;
                            std::process::exit(0);
                        });
                        DaemonResponse::UpgradeScheduled
                    }
                    Err(error) => {
                        tracing::warn!(%error, live_sessions, "Idle daemon restart failed to spawn a successor");
                        DaemonResponse::UpgradeUnsupported
                    }
                }
            }
            crate::daemon::handover::UpgradeAction::Refuse { live_sessions } => {
                // `UpgradeUnsupported` carries no field, so the restart instruction has to
                // travel in the log: this is the only place the user learns why the update
                // did not finish.
                tracing::warn!(
                    live_sessions,
                    "Daemon upgrade refused: this platform cannot transfer live sessions; \
                     restart Ferryx to finish updating"
                );
                DaemonResponse::UpgradeUnsupported
            }
        }
    }
}
