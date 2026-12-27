//! Handover replies, legacy listeners and transferred lock/listener authority.

use super::*;

/// Sends TRANSFER_DONE to the handover candidate. A failure is logged and recorded in failures;
/// returns whether the frame was sent.
#[cfg(unix)]
pub(super) fn send_transfer_done_recorded(
    stream: &std::os::unix::net::UnixStream,
    transfer_id: &str,
    seq: u64,
    failures: &mut Vec<String>,
) -> bool {
    match crate::daemon::handover_socket::send_transfer_done(stream, transfer_id, seq) {
        Ok(()) => true,
        Err(error) => {
            tracing::error!(
                %error,
                "Failed to send TRANSFER_DONE to the successor; the transfer is incomplete and this daemon keeps serving"
            );
            failures.push(format!("transfer done not sent: {error}"));
            false
        }
    }
}

/// The TransferSessions answer. Without a delivered TRANSFER_DONE the transfer is not complete,
/// so it is an error rather than TransferSessionsOk; the candidate then aborts and the
/// predecessor, which never stopped serving, keeps every session.
#[cfg(unix)]
pub(super) fn transfer_sessions_reply(
    done: bool,
    count: usize,
    requested: usize,
    failures: &[String],
) -> DaemonResponse {
    if !done {
        return daemon_error(format!(
            "Session transfer incomplete ({count} of {requested} sent): {}",
            failures.join("; ")
        ));
    }
    tracing::info!(
        requested,
        transferred = count,
        "Transferred sessions to the successor over the handover socket"
    );
    DaemonResponse::TransferSessionsOk {
        transferred_count: count,
        requested_count: requested,
    }
}

/// Maps a handover failure to its typed outcome. A refusal produced by the in-flight spawn
/// gate is the retryable busy outcome -- `HandoverRejected` carrying the guard identity in
/// `reason` -- because the gate reopens as soon as that spawn's guard drops, and the caller
/// (the installer's upgrade poll, the desktop staleness probe) is expected to retry rather
/// than treat the handover as structurally failed. Every other failure stays a generic
/// error, prefixed with `context` when one is given.
pub(super) fn handover_failure_response(context: Option<&str>, message: String) -> DaemonResponse {
    if crate::daemon::handover::is_spawn_gate_busy(&message) {
        return DaemonResponse::HandoverRejected { reason: message };
    }
    match context {
        Some(context) => daemon_error(format!("{context}: {message}")),
        None => daemon_error(message),
    }
}

/// Connects once to the candidate's own handover socket so its blocking accept worker returns
/// after an expiry abort (todo 8). The connect is a socket syscall, so it runs off the workers.
/// A failed connect or a failed join is returned: the accept worker may then stay parked and
/// keep this process from exiting, so the caller must report it.
#[cfg(unix)]
pub(super) async fn wake_handover_accept(path: PathBuf) -> std::io::Result<()> {
    ferryx_foundation::task::spawn_blocking(move || {
        std::os::unix::net::UnixStream::connect(&path).map(drop)
    })
    .await
    .map_err(std::io::Error::other)?
}

/// Expiry abort: wakes the parked accept worker and returns the abort reason, extended with the
/// wake failure when the wake did not happen.
#[cfg(unix)]
pub(super) async fn expiry_abort_reason(handover_socket_path: &Path, reason: &str) -> String {
    match wake_handover_accept(handover_socket_path.to_path_buf()).await {
        Ok(()) => reason.to_string(),
        Err(error) => {
            tracing::warn!(
                %error,
                path = %handover_socket_path.display(),
                "Could not wake the handover accept worker after the request expired"
            );
            format!(
                "{reason}; waking the handover accept worker at {} failed: {error}",
                handover_socket_path.display()
            )
        }
    }
}

/// Decides whether a v5 handover may commit after the successor has drained the transfer socket.
///
/// The predecessor gives up ownership of every session it offers BEFORE the commit. So a delivery
/// shortfall is not a warning: committing retires the predecessor, and each undelivered session
/// dies with the PTY master fd it still owned. Aborting instead leaves the predecessor serving all
/// of them, which is always the survivable outcome.
#[cfg(unix)]
pub(crate) fn handover_delivery_verdict(offered: usize, accepted: usize) -> Result<(), String> {
    if accepted >= offered {
        return Ok(());
    }
    Err(format!(
        "Aborting handover: predecessor offered {offered} session(s) but delivered {accepted}. \
         Committing would terminate the {} undelivered session(s).",
        offered.saturating_sub(accepted)
    ))
}

/// Gate the commit on what the predecessor OWNED, not merely on what it managed to send.
///
/// `offered` counts only the sessions the predecessor successfully exported. A session that
/// fails to export is therefore absent from BOTH sides of an `offered`/`accepted` comparison,
/// so that check passes while the session dies with the predecessor's PTY master fd. This was
/// observed in production: `requested=20 transferred=18` followed by `offered=18 accepted=18`
/// and a commit -- two sessions lost with the check reporting success.
///
/// `owned == 0` means the peer is an older daemon that does not send the field; fall back to
/// the delivery-only check rather than aborting every handover with such a predecessor.
#[cfg(unix)]
pub(crate) fn handover_delivery_verdict_owned(
    owned: usize,
    offered: usize,
    accepted: usize,
) -> Result<(), String> {
    handover_delivery_verdict(offered, accepted)?;
    if owned == 0 || accepted >= owned {
        return Ok(());
    }
    Err(format!(
        "Aborting handover: predecessor owned {owned} session(s) but only {accepted} survived the \
         transfer. Committing would terminate the {} session(s) it could not export.",
        owned.saturating_sub(accepted)
    ))
}

/// Sessions the predecessor listed but did not export, whose durable remote snapshot lets the
/// successor restore them after commit. An older predecessor counts these in `owned` even
/// though only local PTYs travel over the handover socket.
#[cfg(unix)]
pub(crate) fn handover_restorable_unexported(
    listed: &[String],
    exported: &std::collections::HashSet<String>,
    durable: &std::collections::HashSet<String>,
) -> usize {
    let mut seen = std::collections::HashSet::new();
    let mut count = 0;
    for id in listed {
        if seen.insert(id) && !exported.contains(id) && durable.contains(id) {
            count += 1;
        }
    }
    count
}

/// `owned` as the verdict should see it. An older predecessor counts SSH/remote sessions in
/// `owned` although only local PTYs travel; those that the successor restores from the durable
/// snapshot are not casualties. A newer predecessor already reports local PTYs only, so nothing
/// is credited, and crediting it anyway would zero `owned` and disable the owned check.
#[cfg(unix)]
pub(crate) fn handover_effective_owned(
    owned: usize,
    listed_unique: usize,
    restorable: usize,
) -> usize {
    if owned >= listed_unique && listed_unique > 0 {
        owned.saturating_sub(restorable)
    } else {
        owned
    }
}

impl DaemonServer {
    /// Writes every sequenced remote input stream into the companion state before the sessions
    /// leave for the successor, so a client's retried input is not applied twice there.
    pub(super) async fn export_input_ack_snapshots(&self) {
        let Some(data_dir) =
            crate::worktree::naming::data_dir_with_env(|key| std::env::var_os(key))
        else {
            return;
        };
        let exported = ferryx_foundation::blocking::run_blocking(move || {
            let store = crate::remote::companion_state::CompanionStateStore::open(
                crate::attribution::companion_state_path(&data_dir),
            )
            .map_err(ferryx_foundation::ipc_error::IpcError::internal)?;
            crate::remote::server::input_ack_authority()
                .lock()
                .export_handover_snapshots(&store, crate::agent_accounts::now_ms())
                .map_err(ferryx_foundation::ipc_error::IpcError::internal)
        })
        .await;
        match exported {
            Ok(streams) => tracing::info!(streams, "Exported input ack snapshots for the handover"),
            Err(error) => {
                tracing::warn!(error = %error.message, "Could not export input ack snapshots")
            }
        }
    }

    /// Takes the input streams a predecessor exported, keeping those whose PTY arrived here on
    /// the same incarnation.
    pub(super) async fn import_input_ack_snapshots(&self) {
        let Some(data_dir) =
            crate::worktree::naming::data_dir_with_env(|key| std::env::var_os(key))
        else {
            return;
        };
        let pty = self.terminal_service.pty_manager();
        let live: HashMap<String, String> = pty
            .list_sessions()
            .into_iter()
            .filter_map(|id| {
                let incarnation = pty.get_session(&id)?.incarnation()?.to_owned();
                Some((id, incarnation))
            })
            .collect();
        let imported = ferryx_foundation::blocking::run_blocking(move || {
            let store = crate::remote::companion_state::CompanionStateStore::open(
                crate::attribution::companion_state_path(&data_dir),
            )
            .map_err(ferryx_foundation::ipc_error::IpcError::internal)?;
            crate::remote::server::input_ack_authority()
                .lock()
                .import_handover_snapshots(&store, crate::agent_accounts::now_ms(), &live)
                .map_err(ferryx_foundation::ipc_error::IpcError::internal)
        })
        .await;
        match imported {
            Ok(streams) => {
                tracing::info!(streams, "Imported the predecessor's input ack snapshots")
            }
            Err(error) => {
                tracing::warn!(error = %error.message, "Could not import input ack snapshots")
            }
        }
    }

    /// The one prepare path of a predecessor: the PrepareHandover request and control
    /// RequestUpgrade both call it. Under local-split-qa it first arms the runner's handover faults
    /// for this handover and, once prepared, writes the predecessor-prepared receipt (todo 12 Q08).
    /// prepare_handover removes, binds and chmods the legacy socket, so it runs off the workers.
    #[cfg(unix)]
    pub(crate) async fn prepare_handover_shared(
        self: &Arc<Self>,
    ) -> Result<(PathBuf, Vec<String>, UnixListener), String> {
        #[cfg(feature = "local-split-qa")]
        crate::daemon::qa_producers::arm_handover_faults(&self.handover_manager).await;
        let (manager, terminals) = (
            Arc::clone(&self.handover_manager),
            Arc::clone(&self.terminal_service),
        );
        let prepared = ferryx_foundation::blocking::run_blocking(move || {
            manager
                .prepare_handover(&terminals)
                .map_err(ferryx_foundation::ipc_error::IpcError::internal)
        })
        .await
        .map_err(|error| error.to_string())?;
        #[cfg(feature = "local-split-qa")]
        crate::daemon::qa_producers::note_authority_stage(
            "predecessor-prepared",
            &self.handover_manager,
        )
        .await;
        Ok(prepared)
    }

    #[cfg(unix)]
    pub fn spawn_legacy_listener(self: Arc<Self>, listener: UnixListener) {
        ferryx_foundation::task::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let s = Arc::clone(&self);
                ferryx_foundation::task::spawn(async move {
                    s.handle_unix_client(stream).await;
                });
            }
        });
    }

    /// Serves the predecessor's legacy handover socket created by prepare_handover. A
    /// HandoverCandidate started by its own generation job (todo 8) connects here for
    /// DescribeSession / TransferSessions / CommitHandover / AbortHandover; after commit only
    /// sessions this daemon still owns are served on it.
    #[cfg(unix)]
    pub(crate) fn serve_legacy_handover_socket(self: Arc<Self>, listener: UnixListener) {
        ferryx_foundation::task::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let s = Arc::clone(&self);
                ferryx_foundation::task::spawn(async move {
                    s.handle_unix_client(stream).await;
                });
            }
        });
    }

    /// Serves the data protocol on `/tmp/rorca-{uid}/daemon.sock` for one release, so a GUI from
    /// before the rename still reaches this daemon. `inherited` is the listener a predecessor from
    /// before the rename handed over. Otherwise the socket is bound right away when the legacy
    /// `daemon.lock` is free, or once a daemon from before the rename that still holds it exits.
    /// Public accepts follow the canonical socket's gate, and a commit hands the legacy lock and
    /// path to the successor.
    #[cfg(unix)]
    pub(crate) fn spawn_legacy_socket_listener(
        self: Arc<Self>,
        inherited: Option<std::os::unix::net::UnixListener>,
    ) {
        let Some(legacy_socket) = get_legacy_socket_path() else {
            return;
        };
        if legacy_socket == get_socket_path() {
            return;
        }
        // On commit the successor takes the legacy path over: release the lock it waits for.
        self.handover_manager.on_commit(|| {
            LEGACY_COMPAT_LOCK.lock().take();
        });
        let runtime = tokio::runtime::Handle::current();
        let listener = match inherited {
            Some(listener) => Some(listener),
            None => match self.bind_legacy_socket(&legacy_socket, false) {
                Ok(listener) => listener,
                Err(error) => {
                    tracing::warn!(%error, path = %legacy_socket.display(), "Legacy daemon socket not served");
                    return;
                }
            },
        };
        if let Some(listener) = listener {
            self.serve_legacy_socket(&runtime, listener, &legacy_socket);
            return;
        }
        // A plain thread, not the blocking pool: the lock wait can last for the daemon's whole
        // life, and runtime shutdown must not wait for it.
        let spawned = std::thread::Builder::new()
            .name("legacy-socket".to_string())
            .spawn(move || match self.bind_legacy_socket(&legacy_socket, true) {
                Ok(Some(listener)) => self.serve_legacy_socket(&runtime, listener, &legacy_socket),
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(%error, path = %legacy_socket.display(), "Legacy daemon socket not served");
                }
            });
        if let Err(error) = spawned {
            tracing::warn!(%error, "Could not start the legacy daemon socket thread");
        }
    }

    #[cfg(unix)]
    pub(super) fn serve_legacy_socket(
        self: Arc<Self>,
        runtime: &tokio::runtime::Handle,
        listener: std::os::unix::net::UnixListener,
        path: &Path,
    ) {
        let _entered = runtime.enter();
        let listener = match UnixListener::from_std(listener) {
            Ok(listener) => listener,
            Err(error) => {
                tracing::warn!(%error, "Failed to serve the legacy daemon socket");
                return;
            }
        };
        tracing::info!(path = %path.display(), "Also serving the pre-rename daemon socket");
        runtime.spawn(ferryx_foundation::task::boxed(async move {
            let manager = Arc::clone(&self.handover_manager);
            loop {
                // None: this daemon handed over; the successor binds the legacy path itself.
                let Some(accepted) = manager.gated_accept(|| listener.accept()).await else {
                    drop(listener);
                    break;
                };
                match accepted {
                    Ok((stream, _)) => {
                        let server = Arc::clone(&self);
                        ferryx_foundation::task::spawn(async move {
                            server.handle_unix_client(stream).await;
                        });
                    }
                    Err(error) => {
                        tracing::error!("Legacy daemon socket accept error: {error}");
                        break;
                    }
                }
            }
        }));
    }

    /// Takes the legacy lock (see [`take_legacy_lock`]), then binds the legacy socket with the
    /// same 0700 dir and 0600 socket modes as the canonical one. Ok(None) when the lock is held
    /// and `wait` is false, or when this daemon handed its listeners over while it waited.
    /// Blocking.
    #[cfg(unix)]
    pub(super) fn bind_legacy_socket(
        &self,
        legacy_socket: &Path,
        wait: bool,
    ) -> Result<Option<std::os::unix::net::UnixListener>, String> {
        let dir = legacy_socket
            .parent()
            .ok_or_else(|| format!("{} has no parent", legacy_socket.display()))?;
        ensure_runtime_directory(dir)?;
        let Some(lock) = take_legacy_lock(&dir.join("daemon.lock"), wait)? else {
            return Ok(None);
        };
        if !self.handover_manager.holds_lock_files() {
            return Ok(None);
        }
        remove_stale_socket_after_lock(legacy_socket)?;
        let listener = std::os::unix::net::UnixListener::bind(legacy_socket)
            .map_err(|error| format!("Failed to bind {}: {error}", legacy_socket.display()))?;
        listener
            .set_nonblocking(true)
            .map_err(|error| format!("Failed to configure the legacy socket: {error}"))?;
        validate_safe_ownership_and_type(legacy_socket, RuntimeNodeKind::Socket)?;
        fs::set_permissions(legacy_socket, fs::Permissions::from_mode(0o600))
            .map_err(|error| format!("Failed to secure the legacy socket: {error}"))?;
        self.note_published_endpoint(legacy_socket);
        *LEGACY_COMPAT_LOCK.lock() = Some(lock);
        Ok(Some(listener))
    }

    #[cfg(unix)]
    pub(super) fn install_committed_authority(
        &self,
        authority: crate::daemon::handover_socket::TransferredAuthority,
        cross_rename: bool,
        legacy_compat: &mut Option<std::os::unix::net::UnixListener>,
        cross_rename_locks_installed: &mut bool,
        canonical: &mut Option<std::os::unix::net::UnixListener>,
    ) {
        // The decision is Retired: this daemon owns the adopted sessions and the predecessor is
        // exiting. Failing the start here would kill every one of them, so a refused authority
        // falls back to the ordinary lock-and-bind path below, which waits out the predecessor.
        let installed = if cross_rename {
            self.install_cross_rename_authority(authority)
                .map(|listener| {
                    *legacy_compat = Some(listener);
                    *cross_rename_locks_installed = true;
                })
        } else {
            self.install_adopted_authority(authority)
                .map(|listener| *canonical = Some(listener))
        };
        if let Err(error) = installed {
            tracing::error!(%error, "Committed handover: the transferred authority was refused; acquiring locks and binding instead");
        }
    }

    /// Takes over the authority of a predecessor from before the rename, whose locks are the
    /// persistent lock and the legacy dir's `daemon.lock`. The persistent lock plus a freshly
    /// taken canonical `daemon.lock` become this daemon's lock files, the legacy lock is kept for
    /// the legacy socket, and the returned legacy listener keeps serving older GUIs. Its control
    /// and agent-state listeners are closed; this daemon binds its own in the new runtime dir.
    #[cfg(unix)]
    pub(super) fn install_cross_rename_authority(
        &self,
        authority: crate::daemon::handover_socket::TransferredAuthority,
    ) -> Result<std::os::unix::net::UnixListener, String> {
        let adopted = crate::daemon::handover_socket::adopt_validated_authority(authority)
            .map_err(|error| format!("Failed to adopt the pre-rename authority: {error}"))?;
        let (persistent, legacy) = adopted.lock_files.detach_without_unlock();
        let canonical_lock = lock_file_with_optional_wait(
            &get_lock_path(),
            crate::daemon::handover::successor_wait_from_env()
                .map(|wait| std::time::Instant::now() + wait),
        )?;
        self.handover_manager
            .set_lock_files(DaemonLockFiles::from_locked_files(
                persistent,
                canonical_lock.detach_without_unlock(),
            ));
        *LEGACY_COMPAT_LOCK.lock() = Some(DaemonLockFile::from_locked_file(legacy));
        drop(adopted.control_listener);
        drop(adopted.agent_state_listener);
        tracing::info!("Adopted a pre-rename predecessor; serving its socket as the legacy path");
        Ok(adopted.canonical_listener)
    }

    /// Takes over a validated authority after the predecessor's decision is Retired: installs
    /// the inherited locks, parks the control and agent-state listeners for their serve paths,
    /// and returns the canonical data listener. Never binds and never locks.
    #[cfg(unix)]
    pub(super) fn install_adopted_authority(
        &self,
        authority: crate::daemon::handover_socket::TransferredAuthority,
    ) -> Result<std::os::unix::net::UnixListener, String> {
        let adopted = crate::daemon::handover_socket::adopt_validated_authority(authority)
            .map_err(|error| format!("Failed to adopt the committed authority: {error}"))?;
        self.handover_manager.set_lock_files(adopted.lock_files);
        self.handover_manager
            .stash_inherited_listeners(adopted.control_listener, adopted.agent_state_listener);
        tracing::info!("Adopted the predecessor's listeners and locks without a bind or lock gap");
        Ok(adopted.canonical_listener)
    }

    /// After a committed decision the successor runs the cron jobs. Started before the other
    /// releases, beside which it runs; the commit answer waits for the returned future.
    pub(super) fn hand_over_cron(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        crate::hub_runtime::hand_over_cron(self.exits_after_commit())
    }

    /// Whether this committed daemon exits now: a draining one stays for its last session.
    pub(super) fn exits_after_commit(&self) -> bool {
        use crate::daemon::handover::HandoverStatus;

        self.handover_manager.status() != HandoverStatus::Draining
            || self.terminal_service.list_sessions().is_empty()
    }

    /// After a committed decision the transferred local PTYs belong to the successor: drop this
    /// daemon's registry entries without touching the child (the reader stays parked and is
    /// released, the master fd copy is closed). Only the retained SSH/paired sessions remain, so
    /// Draining counts nothing but this daemon's own sessions.
    ///
    /// The sessions are let go together: this runs before CommitHandoverOk is answered, and the
    /// successor and every GUI wait on that answer, so one slow reader must bound the whole
    /// release once instead of once per session.
    pub(super) async fn release_transferred_locals(&self) {
        let pty = self.terminal_service.pty_manager();
        let releases = self
            .handover_manager
            .transferred_locals()
            .into_iter()
            .filter(|session_id| self.terminal_service.get_session(session_id).is_some())
            .map(|session_id| async move {
                let result = pty.relinquish_transferred_session(&session_id).await;
                (session_id, result)
            });
        for (session_id, result) in futures_util::future::join_all(releases).await {
            if let Err(error) = result {
                tracing::warn!(%session_id, %error, "Could not drop the transferred session entry");
            }
            self.session_service
                .session_metadata
                .write()
                .remove(&session_id);
        }
    }
}
