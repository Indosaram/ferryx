//! Production keeper startup: adopt every PTY a running keeper still owns, then retire it.
//!
//! The keeper only ever served sessions an earlier build spawned on it; this daemon opens every new
//! master itself. On every start this pass discovers what a keeper still holds and moves every one of
//! those PTYs into this daemon ([`super::keeper_adopt`]). Once all of them moved, the keeper's
//! LaunchAgent plist is deleted, its job is booted out, and after its pid has exited its
//! `~/.ferryx/keeper` generations are deleted. If any session cannot move, none does: every session
//! stays with the keeper and is attached through the keeper runtime as before, so it keeps working,
//! and the keeper is left running with its files in place.

use std::path::Path;

use super::keeper_client::KeeperClientError;
use super::keeper_session::{
    KeeperSessionError, KeeperSessionHost, KeeperSessionView, OwnershipStore, StartupDiscovery,
};

/// Why the startup pass could not discover or route the keeper's sessions.
#[derive(Debug)]
pub enum KeeperStartupError {
    /// The keeper answered but its sessions could not be reconciled into the durable table.
    Discovery { detail: String },
    /// The durable table could not be written while this pass was pinning the ownership flag.
    OwnershipWriteRefused { detail: String },
}

impl std::fmt::Display for KeeperStartupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Discovery { detail } => write!(
                f,
                "KEEPER_DISCOVERY_FAILED: {detail}; the durable table was left exactly as it was"
            ),
            Self::OwnershipWriteRefused { detail } => write!(
                f,
                "KEEPER_OWNERSHIP_WRITE_REFUSED: {detail}; the persisted ownership flag was left \
                 exactly as it was, so no session was moved between owners"
            ),
        }
    }
}

impl std::error::Error for KeeperStartupError {}

/// What one startup pass did, for the daemon log and for the readiness report.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeeperStartupReport {
    /// Whether a keeper answered on this runtime's socket.
    pub keeper_live: bool,
    /// The keeper's pid, as its handshake reported it.
    pub keeper_pid: Option<u32>,
    /// Sessions whose PTY now belongs to this daemon.
    pub adopted: Vec<String>,
    /// Sessions the keeper still owns, so it stays running.
    pub kept: Vec<String>,
    /// Whether the keeper job was stopped and its process is gone.
    pub retired: bool,
    /// Every session moved and the job was booted out, but the keeper pid had not exited yet; a
    /// watcher finishes the retirement when it does.
    pub exit_pending: bool,
    /// The [`super::keeper_adopt::KEEPER_ADOPT_PARTIAL`] line when the keeper stays running.
    pub partial: Option<String>,
    /// Keeper generations deleted once the keeper exited.
    pub removed_generations: Vec<String>,
    /// `None` when the routing flag could not be written. `Some(outcome)` is always
    /// `Suppressed`: new sessions are owned by the daemon, and the outcome names how many
    /// keeper-held sessions this pass still serves through the keeper.
    pub ownership: Option<crate::daemon::keeper_session::ActivationOutcome>,
    /// Keeper-held sessions discovered from the keeper itself, reconciled into the durable table.
    pub sessions: Vec<String>,
    /// Sessions this daemon serves after the pass, adopted or attached, in discovery order.
    ///
    /// Separate from `sessions` because a session can be discovered and then fail both to move and
    /// to attach. Reporting only `sessions` would claim continuity for a session with no output pump
    /// here.
    pub attached: Vec<String>,
    /// Sessions the durable table expected but the keeper no longer holds.
    pub vanished: Vec<String>,
    /// Broker principals of those vanished sessions, so their capabilities can be revoked before
    /// the reconcile that forgot their records drops the last durable reference to them.
    pub vanished_principals: Vec<String>,
}

/// What discovery found behind a keeper socket that exists.
#[derive(Debug)]
pub enum KeeperDiscovery {
    /// A keeper answered; its sessions are reconciled into the durable table.
    Live(StartupDiscovery),
    /// Nothing listens on the socket and the keeper's job runs no process, so the socket was left
    /// by a keeper that is gone. Every durable keeper record was written off as vanished (their
    /// principals queued for revocation) and the stale socket was removed.
    Gone(StartupDiscovery),
}

/// What the keeper's launchd job reports: `None` with no job to ask, `Some(Err)` when it cannot
/// say, `Some(Ok(None))` when the job runs no process.
pub type JobPidAnswer = Option<Result<Option<u32>, String>>;

/// Discovers the keeper's sessions through `views` and reconciles them into the durable table.
///
/// A discovery failure is returned rather than flattened into an empty answer: "no sessions" and
/// "the keeper never told us" lead to opposite decisions, and a caller handed an empty
/// [`StartupDiscovery`] would write off every session the durable table still expects. The one
/// exception is proof that the keeper is gone: the connect found no listener (ECONNREFUSED or
/// ENOENT) and `job_pid` reports the keeper's job running no process. Without a job to ask
/// (`None`), or when it cannot say, the failure is returned as before.
pub fn discover(
    store: &OwnershipStore,
    socket: &Path,
    views: impl FnOnce() -> Result<Vec<KeeperSessionView>, KeeperSessionError>,
    job_pid: impl FnOnce() -> JobPidAnswer,
) -> Result<KeeperDiscovery, KeeperStartupError> {
    let failed = |detail: String| {
        tracing::warn!(
            %detail,
            "keeper discovery failed; no keeper session was adopted or written off"
        );
        KeeperStartupError::Discovery { detail }
    };
    let result = views();
    let keeper_gone = match &result {
        Err(error) => no_listener(error) && job_pid() == Some(Ok(None)),
        Ok(_) => false,
    };
    let views = match result {
        Ok(views) => views,
        Err(error) if keeper_gone => {
            tracing::warn!(
                socket = %socket.display(),
                %error,
                "no keeper listens on its socket and its job runs no process; writing off the \
                 sessions it held"
            );
            let gone = super::keeper_session::reconcile_startup(store, Vec::new())
                .map_err(|error| failed(error.to_string()))?;
            super::keeper_adopt::remove_stale_socket(socket);
            return Ok(KeeperDiscovery::Gone(gone));
        }
        Err(error) => return Err(failed(error.to_string())),
    };
    super::keeper_session::reconcile_startup(store, views)
        .map(KeeperDiscovery::Live)
        .map_err(|error| failed(error.to_string()))
}

/// Whether discovery failed because nothing listens on the keeper socket.
fn no_listener(error: &KeeperSessionError) -> bool {
    matches!(
        error,
        KeeperSessionError::Keeper(KeeperClientError::Io(io))
            if matches!(
                io.kind(),
                std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
            )
    )
}

/// Clears the routing flag so new sessions are owned by the daemon.
fn clear_keeper_routing(
    store: &OwnershipStore,
) -> Result<crate::daemon::keeper_session::ActivationOutcome, KeeperStartupError> {
    store
        .set_keeper_enabled(false)
        .map(
            |_| crate::daemon::keeper_session::ActivationOutcome::Suppressed { keeper_sessions: 0 },
        )
        .map_err(|error| KeeperStartupError::OwnershipWriteRefused {
            detail: error.to_string(),
        })
}

/// The whole production startup pass: reconcile what a live keeper holds, move every PTY it owns
/// into this daemon, stop the keeper once it owns nothing, and pin new sessions to the daemon.
///
/// A keeper whose socket is absent is not proof that its sessions are gone (launchd may still be
/// starting it), so the durable table is left as it is and only the routing flag is written. A
/// socket nothing listens on, with a keeper job that runs no process, is: see [`discover`].
pub fn start_production(
    terminal_service: std::sync::Arc<crate::terminal::TerminalService>,
    vault: std::sync::Arc<crate::vault::VaultBrokerSlot>,
) -> Result<KeeperStartupReport, KeeperStartupError> {
    let store = crate::daemon::keeper_session::OwnershipStore::for_runtime().map_err(|error| {
        KeeperStartupError::Discovery {
            detail: error.to_string(),
        }
    })?;
    let host = KeeperSessionHost::for_runtime();
    let runtime_dir = host.runtime_dir().to_path_buf();
    let socket = crate::daemon::keeper_client::KeeperClient::socket_path(&runtime_dir);
    let mut report = KeeperStartupReport::default();
    if !socket.exists() {
        report.ownership = Some(clear_keeper_routing(&store)?);
        return Ok(report);
    }
    let job = super::keeper_launchd::LaunchdKeeperJob::for_runtime(
        crate::daemon::server::is_dev_runtime(),
        runtime_is_isolated(),
        &|key| std::env::var_os(key),
    );
    let discovered = discover(
        &store,
        &socket,
        || host.discover(),
        || {
            use super::keeper_adopt::KeeperRetirement as _;
            job.as_ref().map(|job| job.job_pid())
        },
    )?;
    let discovery = match discovered {
        KeeperDiscovery::Live(discovery) => discovery,
        KeeperDiscovery::Gone(gone) => {
            report.vanished = gone.vanished;
            report.vanished_principals = gone.vanished_principals;
            report.ownership = Some(clear_keeper_routing(&store)?);
            return Ok(report);
        }
    };
    report.keeper_live = true;
    report.sessions = discovery
        .sessions
        .iter()
        .map(|view| view.session_id.clone())
        .collect();
    report.vanished = discovery.vanished;
    report.vanished_principals = discovery.vanished_principals;

    let ownership = std::sync::Arc::new(crate::daemon::keeper_session::KeeperOwnership::new(
        store,
        crate::daemon::keeper_session::CheckpointCadence::default(),
    ));
    let mut runtime = crate::daemon::keeper_session::KeeperRuntime::new(host, ownership);
    let service_for_checkpoints = std::sync::Arc::clone(&terminal_service);
    runtime.set_checkpoint_source(std::sync::Arc::new(move |session_id: &str| {
        paired_checkpoint_snapshot(&service_for_checkpoints, session_id)
    }));
    runtime.set_ring_capacity_bytes(terminal_service.output_hub().session_ring_capacity());
    let service_for_bytes = std::sync::Arc::clone(&terminal_service);
    runtime.set_hub_published(std::sync::Arc::new(move |session_id: &str| {
        service_for_bytes
            .output_hub()
            .session_published_bytes(session_id)
    }));
    // A keeper pane outlives the daemon generation that spawned it, so its capability is revoked
    // through the durable principal record when the pane finally ends.
    //
    // `true` must mean "this revocation is recorded somewhere that survives a crash", because the
    // caller drops its durable principal on a `true`. So the broker's pending record is written
    // here, synchronously, before the round trip is handed to a reactor. Merely spawning the work
    // and returning `true` was the defect: a crash between the spawn and the broker applying it
    // lost the last reference to a live capability.
    let vault_for_revocations = std::sync::Arc::clone(&vault);
    let revoke_handle = tokio::runtime::Handle::try_current().ok();
    runtime.set_vault_revoker(std::sync::Arc::new(move |principal: &str| {
        let Some(handle) = revoke_handle.clone() else {
            // No reactor to spawn on: report "not delivered" so the caller keeps its record instead
            // of dropping the only reference to a live capability.
            return false;
        };
        let slot = std::sync::Arc::clone(&vault_for_revocations);
        if !slot.enqueue_pending_revocation(principal) {
            return false;
        }
        let principal = principal.to_owned();
        handle.spawn(ferryx_foundation::task::boxed(async move {
            slot.spawn_tracked_revocation(principal, String::new(), String::new());
        }));
        true
    }));
    let service_for_restore = std::sync::Arc::clone(&terminal_service);
    runtime.set_restore(std::sync::Arc::new(
        move |session_id: &str, bytes: &[u8]| {
            service_for_restore.restore_checkpoint(session_id, bytes)
        },
    ));
    let runtime = std::sync::Arc::new(runtime);
    terminal_service.install_keeper(std::sync::Arc::clone(&runtime));

    let adoption = super::keeper_adopt::adopt_and_retire(
        &terminal_service,
        &runtime_dir,
        &discovery.sessions,
        runtime.ownership().store(),
        job.map(|job| {
            std::sync::Arc::new(job)
                as std::sync::Arc<dyn super::keeper_adopt::KeeperRetirement + Send + Sync>
        }),
    )
    .unwrap_or_else(|error| super::keeper_adopt::KeeperAdoption {
        kept: discovery
            .sessions
            .iter()
            .map(|view| (view.session_id.clone(), error.clone()))
            .collect(),
        retire_refusal: Some(error),
        ..Default::default()
    });
    report.keeper_pid = adoption.keeper_pid;
    report.adopted = adoption.adopted.clone();
    report.kept = adoption.kept.iter().map(|(id, _)| id.clone()).collect();
    report.retired = adoption.retired;
    report.exit_pending = adoption.exit_pending;
    report.removed_generations = adoption.removed_generations.clone();
    report.partial = adoption.partial_report();
    if let Some(partial) = &report.partial {
        tracing::warn!(target: "keeper", "{partial}");
    }
    let kept: Vec<KeeperSessionView> = discovery
        .sessions
        .iter()
        .filter(|view| report.kept.contains(&view.session_id))
        .cloned()
        .collect();

    let (attachment, outcome) =
        reconcile_and_route_new_sessions_to_daemon(&runtime, &terminal_service, &kept);
    // Every principal whose revocation this table still owes is retried here, now that the broker
    // is published: the queue is the only surviving record of a capability whose pane and
    // ownership record are both gone. A revoker that cannot take the entry leaves it queued.
    let replayed = runtime.replay_pending_vault_revocations();
    if !replayed.is_empty() {
        tracing::info!(
            handed_off = replayed.len(),
            "replayed queued keeper vault revocations"
        );
    }
    let KeeperAttachment { attached, unserved } = attachment;
    report.attached = discovery
        .sessions
        .iter()
        .map(|view| &view.session_id)
        .filter(|id| report.adopted.contains(id) || attached.contains(id))
        .cloned()
        .collect();
    if !unserved.is_empty() {
        tracing::warn!(
            sessions = ?unserved,
            "keeper-held sessions could neither move nor attach; they stay keeper-owned and are \
             retried on the next startup pass"
        );
    }
    // The flag is written last, after the recovered sessions have a pump here. The outcome is
    // reported, never assumed.
    match outcome {
        Ok(outcome) => {
            tracing::info!(
                adopted = report.adopted.len(),
                attached = report.attached.len(),
                retired = report.retired,
                ?outcome,
                "new sessions are owned by the daemon"
            );
            report.ownership = Some(outcome);
        }
        // A flag this pass could not clear still reads as keeper-owned to the crash supervisor,
        // which would then restart a daemon whose sessions die with it. Reported, never swallowed.
        Err(error) => {
            tracing::warn!(%error, "keeper ownership flag was not cleared")
        }
    }
    Ok(report)
}

fn runtime_is_isolated() -> bool {
    crate::daemon::supervisor::ISOLATED_RUNTIME_ENV
        .iter()
        .any(|key| std::env::var_os(key).is_some_and(|value| !value.is_empty()))
}

/// What one reconcile-and-route step attached.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeeperAttachment {
    /// Sessions that now have an output pump on this runtime, in discovery order.
    pub attached: Vec<String>,
    /// Sessions the keeper holds that this pass could not attach, with the typed refusal.
    pub unserved: Vec<(String, String)>,
}

/// Attaches every keeper-held session, then clears the durable flag so new sessions stay owned by
/// the daemon.
///
/// Attachment happens **first and unconditionally**, before the flag is touched: the flag is a rule
/// for new sessions only, so neither its value nor a failed write may decide whether a session the
/// keeper already holds gets a pump.
///
/// A failed attach never removes the session's durable record and never closes its keeper-side PTY:
/// the keeper is still serving it, so that record is the only thing that lets the next pass retry.
pub fn reconcile_and_route_new_sessions_to_daemon(
    runtime: &crate::daemon::keeper_session::KeeperRuntime,
    terminal_service: &crate::terminal::TerminalService,
    discovered: &[KeeperSessionView],
) -> (
    KeeperAttachment,
    Result<crate::daemon::keeper_session::ActivationOutcome, KeeperStartupError>,
) {
    // Both seams are closures so the *contract* below is testable without a keeper socket: attaching
    // needs a live keeper, and the ordering it must obey is exactly what a test has to observe.
    let store = runtime.ownership().store();
    attach_then_route_new_sessions_to_daemon(
        discovered,
        &|session_id: &str| {
            let (recovered, rx) = runtime.attach(session_id)?;
            // Either condition means this hub cannot serve the session's true first byte: the
            // prefix was beyond what one recovery reads, or the keeper dropped bytes at a seam.
            // Reporting only `prefix_skipped` left a gapped recovery registered as a complete
            // history, so a reader was never told its first byte was not the session's first.
            terminal_service.pump_keeper_output(
                session_id,
                rx,
                recovered.prefix_skipped || recovered.replay_gap.is_some(),
            );
            Ok(())
        },
        &|| {
            store
                .set_keeper_enabled(false)
                .map(|_| ())
                .map_err(|error| error.to_string())
        },
    )
}

/// The ordered composition one startup pass performs: attach every keeper-held session, then clear
/// the new-session routing flag.
///
/// Taking both halves as closures is what makes the *order* testable without a keeper socket.
pub fn attach_then_route_new_sessions_to_daemon(
    discovered: &[KeeperSessionView],
    attach: &dyn Fn(&str) -> Result<(), crate::daemon::keeper_session::KeeperSessionError>,
    route_new_sessions_to_daemon: &dyn Fn() -> Result<(), String>,
) -> (
    KeeperAttachment,
    Result<crate::daemon::keeper_session::ActivationOutcome, KeeperStartupError>,
) {
    let attachment = attach_all(discovered, attach);
    // The outcome names how many keeper-held sessions are still served now that no new session
    // goes to the keeper.
    let outcome = route_new_sessions_to_daemon()
        .map(
            |()| crate::daemon::keeper_session::ActivationOutcome::Suppressed {
                keeper_sessions: attachment.attached.len(),
            },
        )
        .map_err(|error| KeeperStartupError::OwnershipWriteRefused { detail: error });
    (attachment, outcome)
}

/// Attaches every discovered session, collecting the ones that could not be attached.
///
/// `attach` returns once a pump exists for the session; its typed `Err` text is carried into
/// [`KeeperAttachment::unserved`] so the report names *why* a session has no pump instead of only
/// that it has none.
fn attach_all(
    discovered: &[KeeperSessionView],
    attach: &dyn Fn(&str) -> Result<(), crate::daemon::keeper_session::KeeperSessionError>,
) -> KeeperAttachment {
    let mut attachment = KeeperAttachment::default();
    for view in discovered {
        match attach(&view.session_id) {
            Ok(()) => attachment.attached.push(view.session_id.clone()),
            Err(error) => {
                tracing::warn!(
                    session_id = %view.session_id,
                    %error,
                    "keeper session could not be reattached; it stays keeper-owned and is retried \
                     next start"
                );
                attachment
                    .unserved
                    .push((view.session_id.clone(), error.to_string()));
            }
        }
    }
    attachment
}

/// Serialized terminal state paired with the keeper log offset that state covers.
///
/// The pair must be one observation, and it now is one: `TerminalService::checkpoint_snapshot`
/// serializes and reads the hub's recorded log offset inside a single `SessionHub` read lock. The
/// previous implementation read the counter on both sides of a serialization and retried up to four
/// times, which is correct but can *never* succeed for a session that publishes continuously -- and
/// a session producing output is precisely the one whose checkpoint matters. Missing the pair meant
/// committing nothing at all, so the whole session would recover from the replay log alone.
#[cfg(unix)]
fn paired_checkpoint_snapshot(
    service: &crate::terminal::TerminalService,
    session_id: &str,
) -> Option<crate::daemon::keeper_session::CheckpointSnapshot> {
    service
        .checkpoint_snapshot(session_id)
        .map(
            |(bytes, log_offset)| crate::daemon::keeper_session::CheckpointSnapshot {
                bytes,
                log_offset,
            },
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::keeper_session::{OwnershipRecord, SessionOwner};
    use std::cell::RefCell;

    fn view(session_id: &str, generation: &str) -> KeeperSessionView {
        KeeperSessionView {
            session_id: session_id.to_string(),
            pid: 1,
            epoch: 1,
            sequence_offset: 0,
            cols: 80,
            rows: 24,
            owner: "keeper".to_string(),
            generation: generation.to_string(),
        }
    }

    fn keeper_record(session_id: &str, principal: &str) -> OwnershipRecord {
        OwnershipRecord {
            session_id: session_id.to_string(),
            owner: SessionOwner::Keeper,
            epoch: 3,
            cols: 80,
            rows: 24,
            pid: 4242,
            process_start_time: None,
            generation: Some("9.9.9".into()),
            created_at: 1,
            checkpoint_offset: 0,
            vault_principal: Some(principal.to_string()),
        }
    }

    fn refused() -> Result<Vec<KeeperSessionView>, KeeperSessionError> {
        Err(KeeperSessionError::Keeper(KeeperClientError::Io(
            std::io::ErrorKind::ConnectionRefused.into(),
        )))
    }

    /// A socket nothing listens on, with a keeper job that runs no process: the keeper is gone, so
    /// its records are written off (principals queued) and the stale socket is removed.
    #[test]
    fn a_stale_socket_with_no_keeper_process_writes_off_the_keeper_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let store = OwnershipStore::in_runtime_dir(dir.path());
        store.record(keeper_record("a", "ferryx::a")).unwrap();
        store.set_keeper_enabled(true).unwrap();
        let socket = dir.path().join("keeper.sock");
        drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());

        let gone = match discover(&store, &socket, refused, || Some(Ok(None))).unwrap() {
            KeeperDiscovery::Gone(gone) => gone,
            KeeperDiscovery::Live(live) => panic!("a live keeper was reported: {live:?}"),
        };
        assert_eq!(gone.vanished, vec!["a".to_string()]);
        assert_eq!(gone.vanished_principals, vec!["ferryx::a".to_string()]);
        let table = store.load().unwrap();
        assert!(table.keeper_owned().is_empty());
        assert!(table.pending_vault_revocations.contains("ferryx::a"));
        assert!(!socket.exists(), "the stale socket is removed");
        let flag = clear_keeper_routing(&store).unwrap();
        assert!(!flag.is_active());
        assert!(!store.load().unwrap().keeper_ownership_enabled);
    }

    /// Without proof the keeper is gone (its job still runs a pid, cannot be asked, or there is no
    /// job), a refused connect stays a discovery failure and the table is left as it was.
    #[test]
    fn a_refused_connect_without_proof_of_a_gone_keeper_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let store = OwnershipStore::in_runtime_dir(dir.path());
        store.record(keeper_record("a", "ferryx::a")).unwrap();
        let socket = dir.path().join("keeper.sock");
        drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
        let job_answers: [fn() -> JobPidAnswer; 3] = [
            || Some(Ok(Some(77))),
            || Some(Err("launchctl print failed".into())),
            || None,
        ];
        for job_pid in job_answers {
            assert!(matches!(
                discover(&store, &socket, refused, job_pid),
                Err(KeeperStartupError::Discovery { .. })
            ));
            assert_eq!(store.load().unwrap().keeper_owned().len(), 1);
            assert!(socket.exists());
        }
        let protocol = || -> Result<Vec<KeeperSessionView>, KeeperSessionError> {
            Err(KeeperSessionError::Keeper(KeeperClientError::Protocol(
                "bad".into(),
            )))
        };
        assert!(discover(&store, &socket, protocol, || Some(Ok(None))).is_err());
        assert_eq!(store.load().unwrap().keeper_owned().len(), 1);
    }

    #[test]
    fn every_keeper_session_is_attached_before_new_sessions_are_routed_to_the_daemon() {
        let discovered = vec![view("a", "9.9.9"), view("b", "9.9.9"), view("c", "9.9.8")];
        let order = RefCell::new(Vec::new());
        let (attachment, outcome) = attach_then_route_new_sessions_to_daemon(
            &discovered,
            &|session_id| {
                order.borrow_mut().push(format!("attach:{session_id}"));
                Ok(())
            },
            &|| {
                order.borrow_mut().push("route-to-daemon".to_string());
                Ok(())
            },
        );

        // The whole contract is here: every attach precedes the flag write.
        assert_eq!(
            order.borrow().to_vec(),
            vec![
                "attach:a".to_string(),
                "attach:b".to_string(),
                "attach:c".to_string(),
                "route-to-daemon".to_string(),
            ]
        );
        assert_eq!(
            attachment.attached,
            vec!["a".to_string(), "b".to_string(), "c".to_string()]
        );
        assert!(attachment.unserved.is_empty());
        assert_eq!(
            outcome.expect("clearing the flag is a success"),
            crate::daemon::keeper_session::ActivationOutcome::Suppressed { keeper_sessions: 3 }
        );
    }

    #[test]
    fn a_session_that_cannot_attach_is_reported_and_never_counted_as_served() {
        let discovered = vec![view("live", "9.9.9"), view("gone", "9.9.9")];
        let (attachment, outcome) = attach_then_route_new_sessions_to_daemon(
            &discovered,
            &|session_id| {
                if session_id == "gone" {
                    return Err(KeeperSessionError::NotKeeperOwned {
                        session_id: session_id.to_string(),
                    });
                }
                Ok(())
            },
            &|| Ok(()),
        );
        assert_eq!(attachment.attached, vec!["live".to_string()]);
        assert_eq!(attachment.unserved.len(), 1);
        assert_eq!(attachment.unserved[0].0, "gone");
        // The count is what is actually served, not what was discovered.
        assert_eq!(
            outcome.expect("still a success"),
            crate::daemon::keeper_session::ActivationOutcome::Suppressed { keeper_sessions: 1 }
        );
    }

    #[test]
    fn a_refused_flag_write_is_typed_and_leaves_the_attached_sessions_in_place() {
        let discovered = vec![view("a", "9.9.9")];
        let (attachment, outcome) = attach_then_route_new_sessions_to_daemon(
            &discovered,
            &|_session_id: &str| Ok(()),
            &|| Err("permission denied".to_string()),
        );
        assert_eq!(attachment.attached, vec!["a".to_string()]);
        let refusal = outcome.expect_err("the write failed");
        assert!(matches!(
            refusal,
            KeeperStartupError::OwnershipWriteRefused { .. }
        ));
        let text = refusal.to_string();
        assert!(text.contains("KEEPER_OWNERSHIP_WRITE_REFUSED"), "{text}");
        assert!(text.contains("permission denied"), "{text}");
    }
}
