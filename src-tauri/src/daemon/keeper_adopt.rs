//! Moves every PTY a keeper still owns into this daemon, then retires the keeper.
//!
//! The keeper only ever served sessions an earlier build spawned on it; this daemon opens every new
//! master itself. So on start, a keeper that answers its socket is drained for good: each session's
//! master crosses the keeper's `ACQUIRE_PTY` SCM_RIGHTS reply, the bytes the keeper already logged
//! are published into this daemon's hub, the master is adopted as a local PTY session with its own
//! reader, and only then does `RELINQUISH_PTY` tell the keeper to forget the session without
//! signalling its child. Once nothing is left, `RETIRE` asks the keeper to exit 0.
//!
//! A session that fails at any step stays with the keeper: a PTY that was acquired is handed back
//! with `RELEASE_PTY`, and a local adoption that already happened is undone without sending the
//! child EOF. The keeper is then never retired, because it still owns a PTY this daemon could not
//! take, and the result names [`KEEPER_ADOPT_PARTIAL`].

use std::path::Path;
use std::time::{Duration, Instant};

use ferryx_ptykeeper::handoff::{DirectPty, HandoffClient};

use crate::daemon::keeper_client::KeeperClient;
use crate::daemon::keeper_session::{KeeperSessionView, OwnershipStore};
use crate::terminal::{PtySessionSnapshot, PtySessionState, TerminalService};

/// Reported when the keeper keeps at least one PTY, or did not accept `RETIRE`, so it stays running.
pub const KEEPER_ADOPT_PARTIAL: &str = "KEEPER_ADOPT_PARTIAL";

/// How long a retired keeper may take to remove its socket before this daemon stops waiting. The
/// keeper removes it right after answering `RETIRE`, so this only bounds a wedged exit.
const RETIRE_SOCKET_WAIT: Duration = Duration::from_secs(5);

/// What one adoption pass did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeeperAdoption {
    /// The keeper's pid, as its handshake reported it.
    pub keeper_pid: Option<u32>,
    /// Sessions this daemon now owns as local PTY sessions, in discovery order.
    pub adopted: Vec<String>,
    /// Sessions the keeper still owns, each with the reason it was not adopted.
    pub kept: Vec<(String, String)>,
    /// Whether the keeper accepted `RETIRE`.
    pub retired: bool,
    /// Why the keeper was not retired, when it was not.
    pub retire_refusal: Option<String>,
}

impl KeeperAdoption {
    /// The [`KEEPER_ADOPT_PARTIAL`] line for a keeper that stays running, or `None` once it retired.
    pub fn partial_report(&self) -> Option<String> {
        if self.retired {
            return None;
        }
        let kept: Vec<String> = self
            .kept
            .iter()
            .map(|(session_id, reason)| format!("{session_id}: {reason}"))
            .collect();
        Some(format!(
            "{KEEPER_ADOPT_PARTIAL}: adopted {} session(s); the keeper (pid {}) still owns {} and \
             stays running{}{}",
            self.adopted.len(),
            self.keeper_pid
                .map_or_else(|| "unknown".to_string(), |pid| pid.to_string()),
            self.kept.len(),
            if kept.is_empty() {
                String::new()
            } else {
                format!(" [{}]", kept.join("; "))
            },
            self.retire_refusal
                .as_deref()
                .map(|why| format!("; RETIRE: {why}"))
                .unwrap_or_default(),
        ))
    }
}

/// Adopts every discovered keeper session into `service` and retires the keeper when none is left.
///
/// Must run on a blocking thread of a Tokio runtime: an adopted PTY's reader is a Tokio task, and
/// undoing a half-finished adoption awaits that reader. `Err` means no keeper connection could be
/// opened, so every session is still the keeper's.
pub fn adopt_and_retire(
    service: &TerminalService,
    runtime_dir: &Path,
    sessions: &[KeeperSessionView],
    store: &OwnershipStore,
) -> Result<KeeperAdoption, String> {
    let socket = KeeperClient::socket_path(runtime_dir);
    let mut handoff = HandoffClient::connect(&socket)
        .map_err(|error| format!("keeper handoff connection failed: {error}"))?;
    let mut adoption = KeeperAdoption {
        keeper_pid: handoff.keeper_pid(),
        ..KeeperAdoption::default()
    };
    if !handoff.supports_handoff() || !handoff.supports_retire() {
        let reason = format!(
            "the keeper does not serve {} and {}, so its PTYs cannot move",
            ferryx_ptykeeper::CAPABILITY_FD_HANDOFF,
            ferryx_ptykeeper::CAPABILITY_RETIRE
        );
        adoption.kept = sessions
            .iter()
            .map(|view| (view.session_id.clone(), reason.clone()))
            .collect();
        adoption.retire_refusal = Some(reason);
        return Ok(adoption);
    }
    let mut fence = KeeperClient::connect(runtime_dir)
        .map_err(|error| format!("keeper connection failed: {error}"))?;
    for view in sessions {
        match adopt_one(
            service,
            &mut fence,
            &mut handoff,
            adoption.keeper_pid,
            view,
            store,
        ) {
            Ok(()) => adoption.adopted.push(view.session_id.clone()),
            Err(reason) => {
                tracing::warn!(
                    session_id = %view.session_id,
                    %reason,
                    "keeper session was not adopted; it stays with the keeper"
                );
                adoption.kept.push((view.session_id.clone(), reason));
            }
        }
    }
    if !adoption.kept.is_empty() {
        adoption.retire_refusal =
            Some("not asked: the keeper still owns a PTY this daemon did not adopt".into());
        return Ok(adoption);
    }
    match handoff.retire() {
        Ok(()) => {
            adoption.retired = true;
            if !wait_until_gone(&socket, RETIRE_SOCKET_WAIT) {
                tracing::warn!(
                    socket = %socket.display(),
                    "the keeper accepted RETIRE but its socket is still present"
                );
            }
        }
        Err(error) => adoption.retire_refusal = Some(error.to_string()),
    }
    Ok(adoption)
}

/// Moves one session's PTY into `service`. On `Err` the keeper still owns the session.
fn adopt_one(
    service: &TerminalService,
    fence: &mut KeeperClient,
    handoff: &mut HandoffClient,
    keeper_pid: Option<u32>,
    view: &KeeperSessionView,
    store: &OwnershipStore,
) -> Result<(), String> {
    let session_id = view.session_id.as_str();
    // A newer epoch fences any reader or writer an earlier daemon generation still holds, so no one
    // else can act on the session while it moves.
    let epoch = view.epoch.saturating_add(1);
    fence
        .attach_recovering(session_id, epoch, view.sequence_offset)
        .map_err(|error| format!("fencing epoch {epoch}: {error}"))?;
    let pty = handoff
        .acquire(session_id, epoch)
        .map_err(|error| format!("ACQUIRE_PTY: {error}"))?;
    let (tail, starts_midstream) =
        match read_tail(&pty, service.output_hub().session_ring_capacity()) {
            Ok(tail) => tail,
            Err(reason) => return Err(give_back(handoff, session_id, reason)),
        };
    let snapshot = PtySessionSnapshot {
        session_id: session_id.to_string(),
        incarnation: Some(format!(
            "keeper:{}:{}:{epoch}",
            keeper_pid.unwrap_or_default(),
            view.pid
        )),
        pid: Some(view.pid),
        // The keeper starts every child with `setsid`, so its process group is its pid.
        pgid: Some(view.pid),
        cols: view.cols,
        rows: view.rows,
        worktree_path: None,
        state: PtySessionState::Running,
        hub_snapshot: None,
        suspension_receipt: None,
        vault_principal: store.vault_principal(session_id),
    };
    let manager = service.pty_manager();
    if let Err(error) = manager.expect_transferred_owner(snapshot.clone()) {
        return Err(give_back(handoff, session_id, error.to_string()));
    }
    let output = match manager.adopt_transferred_session(pty.into_master(), snapshot) {
        Ok(output) => output,
        Err(error) => {
            manager.forget_transferred_owner(session_id);
            return Err(give_back(handoff, session_id, format!("adopt: {error}")));
        }
    };
    // The keeper's reader is parked and this daemon's reader has not been drained yet, so the
    // logged tail is published before any byte read after the acquire.
    let hub = service.output_hub();
    if starts_midstream {
        hub.mark_history_gap(session_id);
    }
    if !tail.is_empty() {
        hub.publish(session_id, tail);
    }
    service.pump_adopted_output(session_id.to_string(), output);
    if let Err(error) = handoff.relinquish(session_id) {
        // The keeper still holds the session, so this daemon gives its copy up without sending the
        // child EOF and hands the PTY back.
        let undone = tokio::runtime::Handle::try_current()
            .map_err(|error| error.to_string())
            .and_then(|runtime| {
                runtime
                    .block_on(manager.relinquish_transferred_session(session_id))
                    .map_err(|error| error.to_string())
            });
        hub.remove_session(session_id);
        let reason = match undone {
            Ok(()) => format!("RELINQUISH_PTY: {error}"),
            Err(undo) => format!("RELINQUISH_PTY: {error}; undoing the local adoption: {undo}"),
        };
        return Err(give_back(handoff, session_id, reason));
    }
    if let Err(error) = store.forget(session_id) {
        tracing::warn!(
            session_id,
            %error,
            "an adopted session's keeper ownership record could not be dropped"
        );
    }
    Ok(())
}

/// Hands an acquired PTY back to the keeper and returns `reason`, extended when the release failed.
fn give_back(handoff: &mut HandoffClient, session_id: &str, reason: String) -> String {
    match handoff.release(session_id) {
        Ok(_) => reason,
        Err(error) => format!("{reason}; RELEASE_PTY: {error}"),
    }
}

/// The newest `limit` bytes the keeper logged for the session, and whether they begin after the
/// session's first byte.
fn read_tail(pty: &DirectPty, limit: usize) -> Result<(Vec<u8>, bool), String> {
    let log = pty.log();
    let head = log.head();
    let from = log.start().max(head.saturating_sub(limit as u64));
    let mut tail = Vec::new();
    let mut after = from;
    while after < head && tail.len() < limit {
        let page = log
            .read(after, limit - tail.len())
            .map_err(|gap| format!("the keeper log no longer reaches offset {after}: {gap:?}"))?;
        if page.data.is_empty() {
            break;
        }
        after = after.saturating_add(page.data.len() as u64);
        tail.extend_from_slice(&page.data);
        if !page.more {
            break;
        }
    }
    Ok((tail, from > 0))
}

/// Waits for a retiring keeper to remove its socket. Returns whether it did within `budget`.
fn wait_until_gone(socket: &Path, budget: Duration) -> bool {
    let deadline = Instant::now() + budget;
    while socket.exists() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use crate::daemon::keeper_session::{OwnershipRecord, SessionOwner};

    /// A real keeper serving a private runtime directory, with its retire hook counted instead of
    /// exiting the test process.
    struct TestKeeper {
        dir: tempfile::TempDir,
        keeper: Arc<ferryx_ptykeeper::server::ServerState>,
        retired: Arc<AtomicUsize>,
    }

    impl TestKeeper {
        fn start() -> Self {
            let dir = tempfile::tempdir().expect("runtime dir");
            let uid = unsafe { libc::getuid() };
            let endpoint =
                ferryx_ptykeeper::endpoint::Endpoint::new(dir.path(), uid).expect("endpoint");
            let listener = endpoint.bind().expect("bind the keeper socket");
            let retired = Arc::new(AtomicUsize::new(0));
            let counted = Arc::clone(&retired);
            let socket = KeeperClient::socket_path(dir.path());
            let keeper = Arc::new(
                ferryx_ptykeeper::server::ServerState::new(
                    Arc::new(ferryx_ptykeeper::keeper::Keeper::with_default_budget(
                        "9.9.9",
                    )),
                    uid,
                )
                .with_retire_hook(move || {
                    let _ = std::fs::remove_file(&socket);
                    counted.fetch_add(1, Ordering::SeqCst);
                }),
            );
            let state = Arc::clone(&keeper);
            std::thread::spawn(move || ferryx_ptykeeper::server::serve(listener, state, endpoint));
            Self {
                dir,
                keeper,
                retired,
            }
        }

        fn store(&self) -> OwnershipStore {
            OwnershipStore::in_runtime_dir(self.dir.path())
        }

        /// Spawns `exec cat` on the keeper at epoch 1, as an earlier build did, and records it.
        fn spawn(&self, session_id: &str) -> KeeperSessionView {
            let mut client = KeeperClient::connect(self.dir.path()).expect("keeper client");
            let reply = client
                .spawn(
                    session_id,
                    &["/bin/sh".into(), "-c".into(), "exec cat".into()],
                    &[],
                    None,
                    80,
                    24,
                    1,
                )
                .expect("the keeper spawns the shell");
            self.store()
                .record(OwnershipRecord {
                    session_id: session_id.to_string(),
                    owner: SessionOwner::Keeper,
                    epoch: reply.epoch,
                    cols: 80,
                    rows: 24,
                    pid: reply.pid,
                    process_start_time: None,
                    generation: Some("9.9.9".into()),
                    created_at: 0,
                    checkpoint_offset: 0,
                    vault_principal: None,
                })
                .expect("record the keeper session");
            client
                .write(session_id, reply.epoch, b"before-adoption\n")
                .expect("write before adoption");
            KeeperSessionView {
                session_id: session_id.to_string(),
                pid: reply.pid,
                epoch: reply.epoch,
                sequence_offset: reply.sequence_offset,
                cols: 80,
                rows: 24,
                owner: "keeper".into(),
                generation: "9.9.9".into(),
            }
        }

        /// Whether the keeper lists the session and no connection holds its PTY.
        fn owns(&self, session_id: &str) -> bool {
            let listed = KeeperClient::connect(self.dir.path())
                .and_then(|mut client| client.ownership())
                .is_ok_and(|entries| entries.iter().any(|entry| entry.session_id == session_id));
            listed && self.keeper.keeper().pty_holder(session_id).is_none()
        }
    }

    fn pid_alive(pid: u32) -> bool {
        unsafe { libc::kill(pid as i32, 0) == 0 }
    }

    /// Waits until the hub's history for `session_id` contains `needle`.
    async fn hub_shows(service: &TerminalService, session_id: &str, needle: &[u8]) {
        let (history, mut rx) = service
            .output_hub()
            .subscribe(session_id)
            .expect("the adopted session has a hub");
        let mut seen = history;
        tokio::time::timeout(Duration::from_secs(30), async {
            while !seen.windows(needle.len()).any(|window| window == needle) {
                match rx.recv().await {
                    Ok(chunk) => seen.extend_from_slice(&chunk.bytes),
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(error) => panic!("{session_id} stopped publishing: {error}"),
                }
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "{session_id} never showed {:?}; saw {:?}",
                String::from_utf8_lossy(needle),
                String::from_utf8_lossy(&seen)
            )
        });
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn three_keeper_sessions_move_into_the_daemon_and_the_keeper_retires() {
        let keeper = TestKeeper::start();
        let views: Vec<_> = ["a", "b", "c"].iter().map(|id| keeper.spawn(id)).collect();
        let service = Arc::new(TerminalService::default());

        let runtime_dir = keeper.dir.path().to_path_buf();
        let (task_service, task_views, store) =
            (Arc::clone(&service), views.clone(), keeper.store());
        let adoption = tokio::task::spawn_blocking(move || {
            adopt_and_retire(&task_service, &runtime_dir, &task_views, &store)
        })
        .await
        .unwrap()
        .expect("the keeper answers");

        assert_eq!(adoption.adopted, vec!["a", "b", "c"]);
        assert!(adoption.kept.is_empty(), "{adoption:?}");
        assert!(adoption.retired, "{adoption:?}");
        assert_eq!(adoption.partial_report(), None);
        assert_eq!(keeper.retired.load(Ordering::SeqCst), 1);
        assert_eq!(keeper.keeper.keeper().session_count(), 0);
        assert!(!KeeperClient::socket_path(keeper.dir.path()).exists());
        for view in &views {
            assert!(pid_alive(view.pid), "{} lost its child", view.session_id);
            hub_shows(&service, &view.session_id, b"before-adoption").await;
            // Input now goes straight to the adopted master, and the child echoes it back.
            service
                .write_input(&view.session_id, b"after-adoption\n")
                .expect("write to the adopted session");
            hub_shows(&service, &view.session_id, b"after-adoption").await;
        }
        assert!(
            keeper.store().load().unwrap().keeper_owned().is_empty(),
            "adopted sessions leave no keeper ownership record"
        );
        for view in &views {
            service.close_session(&view.session_id).await.unwrap();
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_session_that_cannot_be_adopted_keeps_the_keeper_alive() {
        let keeper = TestKeeper::start();
        let views: Vec<_> = ["ok", "taken"].iter().map(|id| keeper.spawn(id)).collect();
        let service = Arc::new(TerminalService::default());
        // A local session already registered under the same id makes this adoption fail after the
        // PTY was acquired, which is the path that must hand it back.
        let mut command = portable_pty::CommandBuilder::new("/bin/sh");
        command.args(["-c", "exec cat"]);
        let local = service
            .pty_manager()
            .spawn_with_id("taken", command, 80, 24)
            .expect("local session");

        let runtime_dir = keeper.dir.path().to_path_buf();
        let (task_service, task_views, store) =
            (Arc::clone(&service), views.clone(), keeper.store());
        let adoption = tokio::task::spawn_blocking(move || {
            adopt_and_retire(&task_service, &runtime_dir, &task_views, &store)
        })
        .await
        .unwrap()
        .expect("the keeper answers");

        assert_eq!(adoption.adopted, vec!["ok"]);
        assert_eq!(adoption.kept.len(), 1, "{adoption:?}");
        assert_eq!(adoption.kept[0].0, "taken");
        assert!(!adoption.retired);
        let report = adoption
            .partial_report()
            .expect("a partial adoption is reported");
        assert!(report.starts_with(KEEPER_ADOPT_PARTIAL), "{report}");
        assert_eq!(
            keeper.retired.load(Ordering::SeqCst),
            0,
            "RETIRE is never sent"
        );
        assert!(KeeperClient::socket_path(keeper.dir.path()).exists());
        assert!(
            keeper.owns("taken"),
            "the keeper still owns the session it was handed back"
        );
        assert!(pid_alive(views[1].pid));
        assert_eq!(
            keeper.store().load().unwrap().keeper_owned().len(),
            1,
            "only the kept session is still recorded as keeper-owned"
        );
        service.close_session("ok").await.unwrap();
        service.close_session("taken").await.unwrap();
        drop(local);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_empty_keeper_is_retired() {
        let keeper = TestKeeper::start();
        let service = Arc::new(TerminalService::default());
        let runtime_dir = keeper.dir.path().to_path_buf();
        let store = keeper.store();
        let adoption = tokio::task::spawn_blocking(move || {
            adopt_and_retire(&service, &runtime_dir, &[], &store)
        })
        .await
        .unwrap()
        .expect("the keeper answers");
        assert!(
            adoption.retired && adoption.adopted.is_empty(),
            "{adoption:?}"
        );
        assert_eq!(keeper.retired.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn no_keeper_socket_is_an_error_not_an_empty_adoption() {
        let dir = tempfile::tempdir().unwrap();
        let service = TerminalService::default();
        let store = OwnershipStore::in_runtime_dir(dir.path());
        let error =
            adopt_and_retire(&service, dir.path(), &[], &store).expect_err("nothing answers");
        assert!(
            error.contains("keeper handoff connection failed"),
            "{error}"
        );
    }
}
