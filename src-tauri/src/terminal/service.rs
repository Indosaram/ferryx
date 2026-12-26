//! Thin `src-tauri` wrapper around [`ferryx_terminal_runtime::service::TerminalService`] that
//! wires the daemon's keeper bridge, legacy predecessor routes, Windows pane adopter, and QA
//! liveness hooks while preserving every existing `crate::terminal::TerminalService` method and
//! signature.

use crate::terminal::{PtyError, PtyManager, SessionAttachment, TerminalOutputHub, TerminalSignal};
use std::ops::Deref;
use std::sync::Arc;

pub use ferryx_terminal_runtime::service::{
    auto_resume_suspension, local_live_info, remote_live_info, LegacyRouteCleaner,
    PasteCancelOutcome, PasteChunkError,
};
#[cfg(unix)]
pub use ferryx_terminal_runtime::service::{
    keeper_start_time_ms, KeeperBridge, KeeperChunk, KeeperLiveStatus,
};
#[cfg(windows)]
pub use ferryx_terminal_runtime::service::PaneAdoptFn;

#[derive(Clone)]
pub struct TerminalService {
    inner: ferryx_terminal_runtime::service::TerminalService,
    #[cfg(unix)]
    keeper: Arc<parking_lot::RwLock<Option<Arc<crate::daemon::keeper_session::KeeperRuntime>>>>,
    legacy_routes: crate::daemon::proxy::LegacyRoutes,
}

impl Deref for TerminalService {
    type Target = ferryx_terminal_runtime::service::TerminalService;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl ferryx_remote_gateway::AsTerminalRuntimeArc for TerminalService {
    fn as_terminal_runtime_arc(
        self: Arc<Self>,
    ) -> Arc<ferryx_terminal_runtime::service::TerminalService> {
        self.inner_arc()
    }
}

impl Default for TerminalService {
    fn default() -> Self {
        Self::new(
            Arc::new(PtyManager::new()),
            Arc::new(TerminalOutputHub::default()),
        )
    }
}

impl TerminalService {
    #[cfg(all(test, unix))]
    pub(crate) fn with_remote_connector_for_test(
        connector: Arc<dyn super::remote::Connector>,
    ) -> Self {
        let inner =
            ferryx_terminal_runtime::service::TerminalService::with_remote_connector_for_test(
                connector,
            );
        let legacy_routes: crate::daemon::proxy::LegacyRoutes = Arc::default();
        inner.set_legacy_route_cleaner(Arc::new(
            super::daemon_bridge::DaemonLegacyRouteCleaner(Arc::clone(&legacy_routes)),
        ));
        Self {
            inner,
            keeper: Arc::new(parking_lot::RwLock::new(None)),
            legacy_routes,
        }
    }

    pub fn new(pty_manager: Arc<PtyManager>, output_hub: Arc<TerminalOutputHub>) -> Self {
        // The PTY core reaches the daemon's pane jobs and QA recorder only through these.
        #[cfg(windows)]
        super::daemon_bridge::install_windows_pane_adopter();
        #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
        super::qa_liveness::install_pty_hooks();
        let inner = ferryx_terminal_runtime::service::TerminalService::new(pty_manager, output_hub);
        let legacy_routes: crate::daemon::proxy::LegacyRoutes = Arc::default();
        inner.set_legacy_route_cleaner(Arc::new(
            super::daemon_bridge::DaemonLegacyRouteCleaner(Arc::clone(&legacy_routes)),
        ));
        let service = Self {
            inner,
            #[cfg(unix)]
            keeper: Arc::new(parking_lot::RwLock::new(None)),
            legacy_routes,
        };
        // The daemon owns the PTYs and their output hub, so the private QA
        // channel is installed here as well; without the runner env this is a
        // no-op and the daemon keeps no QA surface.
        #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
        super::qa_liveness::start(service.clone());
        #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
        super::qa_liveness::ensure_local_owner_control();
        service
    }

    /// Shared handle to the inner headless terminal runtime service.
    pub fn inner_arc(&self) -> Arc<ferryx_terminal_runtime::service::TerminalService> {
        Arc::new(self.inner.clone())
    }

    /// The predecessor routes; every `SessionRouter` built over this service shares this list.
    pub(crate) fn legacy_routes(&self) -> &crate::daemon::proxy::LegacyRoutes {
        &self.legacy_routes
    }

    /// Installs the keeper path, so every session the keeper still holds has its I/O dispatched to
    /// it. New sessions are unaffected: every spawn opens its master in this process.
    #[cfg(unix)]
    pub fn install_keeper(&self, keeper: Arc<crate::daemon::keeper_session::KeeperRuntime>) {
        let bridge: Arc<dyn KeeperBridge> = keeper.clone();
        self.inner.install_keeper_bridge(bridge);
        *self.keeper.write() = Some(keeper);
    }

    pub fn list_sessions(&self) -> Vec<String> {
        self.inner.list_sessions()
    }

    pub fn attach_with_sequence(
        &self,
        session_id: &str,
        after_sequence: Option<u64>,
    ) -> Result<SessionAttachment, PtyError> {
        self.inner.attach_with_sequence(session_id, after_sequence)
    }

    pub fn write_input(&self, session_id: &str, data: &[u8]) -> Result<(), PtyError> {
        self.inner.write_input(session_id, data)
    }

    pub fn resize(&self, session_id: &str, cols: u16, rows: u16) -> Result<(), PtyError> {
        self.inner.resize(session_id, cols, rows)
    }

    pub fn signal(&self, session_id: &str, signal: TerminalSignal) -> Result<(), PtyError> {
        self.inner.signal(session_id, signal)
    }

    #[cfg(unix)]
    pub fn keeper(&self) -> Option<Arc<crate::daemon::keeper_session::KeeperRuntime>> {
        self.keeper.read().clone()
    }

    /// Drains a reattached keeper session's bytes into the hub.
    #[cfg(unix)]
    pub fn pump_keeper_output(
        &self,
        session_id: &str,
        mut rx: tokio::sync::mpsc::Receiver<crate::daemon::keeper_session::KeeperOutput>,
        history_starts_midstream: bool,
    ) {
        let (tx, chunk_rx) = tokio::sync::mpsc::channel(64);
        self.inner
            .pump_keeper_output(session_id, chunk_rx, history_starts_midstream);
        ferryx_foundation::task::spawn(async move {
            while let Some(item) = rx.recv().await {
                if tx
                    .send(super::daemon_bridge::keeper_chunk_from_output(item))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });
    }
}

#[cfg(all(test, unix))]
mod keeper_install_tests {
    use super::*;
    use crate::daemon::keeper_session::{
        CheckpointCadence, KeeperOwnership, KeeperRuntime, KeeperSessionHost, OwnershipStore,
    };

    fn keeper_runtime(dir: &std::path::Path) -> Arc<KeeperRuntime> {
        let ownership = Arc::new(KeeperOwnership::new(
            OwnershipStore::at(dir.join("pty-ownership.json")),
            CheckpointCadence::default(),
        ));
        Arc::new(KeeperRuntime::new(KeeperSessionHost::new(dir), ownership))
    }

    #[test]
    fn a_service_without_an_installed_keeper_owns_every_session_directly() {
        let service = TerminalService::default();
        assert!(service.keeper().is_none());
        assert!(!service.keeper_owns("any-session"));
        assert!(service.list_sessions().is_empty());
        assert!(service.describe_live_sessions().is_empty());
    }

    #[test]
    fn a_live_keeper_session_reports_its_reader_open() {
        // F-R2-missed-1: `describe_live_sessions` built keeper entries with
        // `reader_finished = true`, so every running keeper session reported `reader_open: false`.
        // The defect lived in `describe_live_sessions`, which chose that literal, so this drives
        // the production path instead of calling `local_live_info` with the corrected argument: a
        // regression at that call site must fail here.
        let dir = tempfile::tempdir().expect("isolated runtime directory");
        let service = TerminalService::default();
        let keeper = keeper_runtime(dir.path());
        keeper.install_status_for_test(crate::daemon::keeper_session::KeeperSessionStatus {
            session_id: "k".into(),
            epoch: 9,
            parser_reset_required: false,
            sequence_offset: 512,
            pid: 10,
            process_start_time: Some(1_700_000_000_000_000),
        });
        service.install_keeper(Arc::clone(&keeper));

        let live = service.describe_live_sessions();
        let info = live
            .iter()
            .find(|info| info.backend_id == "k")
            .expect("the keeper status is reported as a live session");
        assert!(info.reader_open, "a live keeper session has an open reader");
        assert!(
            info.connected,
            "a local session is connected exactly while its reader runs"
        );
        assert_eq!(info.local_child_pid, Some(10));
        assert_eq!(
            info.local_child_start_time,
            Some(1_700_000_000_000),
            "the keeper's microsecond start time reaches the wire as milliseconds"
        );
    }

    #[test]
    fn an_installed_keeper_claims_only_the_sessions_it_holds() {
        let dir = tempfile::tempdir().expect("isolated runtime directory");
        let service = TerminalService::default();
        service.install_keeper(keeper_runtime(dir.path()));

        assert!(service.keeper().is_some());
        assert!(!service.keeper_owns("unstarted-session"));
        assert!(!service
            .list_sessions()
            .contains(&"unstarted-session".to_string()));
        assert!(service.describe_live_sessions().is_empty());
    }

    #[test]
    fn a_checkpoint_the_hub_cannot_import_is_a_refusal_not_a_silent_no_op() {
        // F-R2-02: `restore_checkpoint` only logged, so the pump queued the post-checkpoint suffix
        // onto parser state that never saw the checkpoint and then committed that incomplete state
        // over the good one. The error is what refuses the attach.
        let service = TerminalService::default();
        let refused = service
            .restore_checkpoint("never-registered", b"not json at all")
            .expect_err("a checkpoint that does not deserialize must be refused");
        assert!(
            refused.contains("never-registered"),
            "the refusal names the session: {refused}"
        );
        // A second, distinct failure source: bytes that are valid JSON but not a snapshot.
        assert!(
            service
                .restore_checkpoint("never-registered", b"{}")
                .is_err(),
            "a JSON value that is not a snapshot is refused, not applied as an empty state"
        );
    }

    #[tokio::test]
    async fn a_recovered_keeper_pump_answers_program_status_queries() {
        // F-R3-07: a recovered keeper session never opted into program status, so the mirror kept
        // `program_status: None` for the session's whole life and every report the child sent was
        // discarded. The opt-in lives in `pump_keeper_output`, so this drives the pump with real
        // query bytes on its own channel: deleting the `enable_program_status` call there leaves
        // the mirror opted out and the assertion below fails.
        use crate::daemon::keeper_session::KeeperOutput;
        const QUERY: &[u8] = b"\x1b]7501;?\x1b\\";

        let dir = tempfile::tempdir().expect("isolated runtime directory");
        let service = TerminalService::default();
        service.install_keeper(keeper_runtime(dir.path()));
        let hub = service.output_hub();

        let (tx, rx) = tokio::sync::mpsc::channel::<KeeperOutput>(8);
        service.pump_keeper_output("recovered-1", rx, false);
        // Subscribed before any byte is queued: registration is synchronous inside the pump, so
        // this receiver cannot miss the chunk the pump publishes below.
        let (attachment, _ranges) = service
            .attach_with_sequence_ranges("recovered-1", None)
            .expect("the pump registered the hub");

        tx.send(KeeperOutput::Bytes {
            offset: 0,
            data: QUERY.to_vec(),
        })
        .await
        .expect("the pump is still reading");
        let mut receiver = attachment.receiver;
        let chunk = tokio::time::timeout(std::time::Duration::from_secs(10), receiver.recv())
            .await
            .expect("the pump forwards the query within the bound")
            .expect("the pump published a chunk");
        assert_eq!(
            chunk.bytes.as_ref(),
            QUERY,
            "the pump published exactly the bytes the keeper sent"
        );

        // The mirror is opted in, so a query reaching it now produces a reply. This is the state
        // `pump_keeper_output` is responsible for; without its `enable_program_status` call the
        // replies are empty and the child never hears an answer.
        let (_chunk, replies) = hub
            .publish_with_replies("recovered-1", QUERY.to_vec(), None)
            .expect("the session is registered");
        assert!(
            replies
                .iter()
                .any(|reply| reply.starts_with(b"\x1b]7501;?:")),
            "a recovered keeper session answers its program status query: {replies:?}"
        );
    }

    #[tokio::test]
    async fn a_recovered_keeper_pump_registers_its_hub_as_beginning_midstream() {
        // F-R2-03: a recovery whose prefix was skipped or whose keeper dropped bytes must register
        // a hub that reports an incomplete history. The registration and the mark both happen
        // synchronously, before the drain task exists, so a reader attaching immediately is told
        // the history has a hole rather than being served a seamless-looking splice.
        use crate::daemon::keeper_session::KeeperOutput;
        let service = TerminalService::default();
        let (_tx, rx) = tokio::sync::mpsc::channel::<KeeperOutput>(8);
        service.pump_keeper_output("gapped-1", rx, true);
        let (attachment, _ranges) = service
            .attach_with_sequence_ranges("gapped-1", None)
            .expect("the pump registered the hub");
        assert!(
            attachment.snapshot.history_incomplete,
            "a recovery with a skipped prefix or a gap must not report a complete history"
        );
    }

    #[tokio::test]
    async fn a_machine_close_of_a_keeper_session_ends_it_through_the_keeper() {
        // A paired `closeSession` goes through `close_machine_session`, which only asked the direct
        // PTY map. A keeper-routed spawn (the macOS default) has no `PtySession`, so the close found
        // nothing, reported success and left the keeper's child running; the caller then answered
        // OPERATION_OUTCOME_UNKNOWN and every relay run leaked a shell.
        let dir = tempfile::tempdir().expect("isolated runtime directory");
        let uid = unsafe { libc::getuid() };
        let endpoint =
            ferryx_ptykeeper::endpoint::Endpoint::new(dir.path(), uid).expect("endpoint");
        let listener = endpoint.bind().expect("bind the keeper socket");
        let server = Arc::new(ferryx_ptykeeper::keeper::Keeper::with_default_budget(
            "machine-close-test",
        ));
        let state = Arc::new(ferryx_ptykeeper::server::ServerState::new(server, uid));
        std::thread::spawn(move || ferryx_ptykeeper::server::serve(listener, state, endpoint));

        let keeper = keeper_runtime(dir.path());
        let spawner = Arc::clone(&keeper);
        let (_record, _output) = tokio::task::spawn_blocking(move || {
            spawner.spawn(&crate::daemon::keeper_session::KeeperSpawnSpec {
                session_id: "machine-close-1".into(),
                argv: vec!["/bin/sh".into(), "-c".into(), "exec cat".into()],
                env: Vec::new(),
                cwd: None,
                cols: 80,
                rows: 24,
                request_id: "machine-close-1-spawn".into(),
            })
        })
        .await
        .expect("spawn worker")
        .expect("the keeper spawns the session");
        let service = TerminalService::default();
        service.install_keeper(Arc::clone(&keeper));
        assert!(service.keeper_serves("machine-close-1"));
        assert!(
            service.get_session("machine-close-1").is_none(),
            "no direct PtySession backs it"
        );

        let refused = service
            .close_machine_session(
                "machine-close-1",
                Arc::new(|| Err("UNAUTHORIZED".to_string())),
            )
            .await;
        assert!(refused.is_err(), "a revoked caller cannot close it");
        assert!(
            service.keeper_serves("machine-close-1"),
            "a refused close leaves it running"
        );

        service
            .close_machine_session("machine-close-1", Arc::new(|| Ok(())))
            .await
            .expect("the keeper ends the session");
        assert!(
            !service.keeper_serves("machine-close-1"),
            "the keeper only drops its entry once the child is gone"
        );
        assert!(keeper.status("machine-close-1").is_none());
    }

    #[tokio::test]
    async fn a_keeper_close_revoked_while_it_waits_for_a_connection_does_not_kill() {
        // The keeper path authorized once and then waited for a pooled keeper connection, which can
        // take the pool's full 30 s; a revocation inside that wait still let the KILL through. The
        // direct path re-checks right before SIGKILL, and so must the keeper path.
        const ID: &str = "machine-close-revoked";
        let dir = tempfile::tempdir().expect("isolated runtime directory");
        let uid = unsafe { libc::getuid() };
        let endpoint =
            ferryx_ptykeeper::endpoint::Endpoint::new(dir.path(), uid).expect("endpoint");
        let listener = endpoint.bind().expect("bind the keeper socket");
        let server = Arc::new(ferryx_ptykeeper::keeper::Keeper::with_default_budget(
            "machine-close-revoked-test",
        ));
        let state = Arc::new(ferryx_ptykeeper::server::ServerState::new(server, uid));
        std::thread::spawn(move || ferryx_ptykeeper::server::serve(listener, state, endpoint));

        let host = KeeperSessionHost::new(dir.path());
        let pool = Arc::clone(host.pool());
        let keeper = Arc::new(KeeperRuntime::new(
            host,
            Arc::new(KeeperOwnership::new(
                OwnershipStore::at(dir.path().join("pty-ownership.json")),
                CheckpointCadence::default(),
            )),
        ));
        let spawner = Arc::clone(&keeper);
        let (_record, _output) = tokio::task::spawn_blocking(move || {
            spawner.spawn(&crate::daemon::keeper_session::KeeperSpawnSpec {
                session_id: ID.into(),
                argv: vec!["/bin/sh".into(), "-c".into(), "exec cat".into()],
                env: Vec::new(),
                cwd: None,
                cols: 80,
                rows: 24,
                request_id: "machine-close-revoked-spawn".into(),
            })
        })
        .await
        .expect("spawn worker")
        .expect("the keeper spawns the session");
        let service = TerminalService::default();
        service.install_keeper(Arc::clone(&keeper));
        assert!(service.keeper_serves(ID));
        let pid = keeper
            .status(ID)
            .expect("the keeper reports the session")
            .pid;

        // Hold every pooled connection, so the close passes its up-front check and then waits.
        let capacity = pool.capacity();
        let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
        let mut releases = Vec::new();
        let mut holders = Vec::new();
        for _ in 0..capacity {
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            releases.push(release_tx);
            let pool = Arc::clone(&pool);
            let held_tx = held_tx.clone();
            holders.push(std::thread::spawn(move || {
                pool.with_permit(|| {
                    held_tx.send(()).expect("report the held permit");
                    // Ends when the test drops the sender.
                    let _ = release_rx.recv();
                })
                .expect("a pool permit");
            }));
        }
        tokio::task::spawn_blocking(move || {
            for _ in 0..capacity {
                held_rx
                    .recv_timeout(std::time::Duration::from_secs(30))
                    .expect("every pooled connection is held");
            }
        })
        .await
        .expect("permit watcher");

        let revoked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (checked_tx, mut checked_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let authorize: Arc<dyn Fn() -> Result<(), String> + Send + Sync> = {
            let revoked = Arc::clone(&revoked);
            Arc::new(move || {
                if revoked.load(std::sync::atomic::Ordering::SeqCst) {
                    return Err("UNAUTHORIZED".to_string());
                }
                let _ = checked_tx.send(());
                Ok(())
            })
        };
        // Revoke only once the close has passed its up-front check, then free the pool.
        let revoke = async {
            checked_rx
                .recv()
                .await
                .expect("the close passed its up-front check");
            revoked.store(true, std::sync::atomic::Ordering::SeqCst);
            drop(releases);
        };
        let (closed, ()) = tokio::time::timeout(std::time::Duration::from_secs(60), async {
            tokio::join!(service.close_machine_session(ID, authorize), revoke)
        })
        .await
        .expect("the close settles once a connection is free");

        assert!(
            closed.is_err(),
            "a close revoked while it waited must not report success"
        );
        assert!(
            service.keeper_serves(ID),
            "the refused close leaves the session served"
        );
        assert!(keeper.status(ID).is_some());
        assert_eq!(
            unsafe { libc::kill(pid as libc::pid_t, 0) },
            0,
            "the child (pid {pid}) is still alive"
        );
        tokio::task::spawn_blocking(move || {
            for holder in holders {
                holder.join().expect("permit holder");
            }
        })
        .await
        .expect("permit holders joined");

        service
            .close_machine_session(ID, Arc::new(|| Ok(())))
            .await
            .expect("an authorized close still ends it");
        assert!(keeper.status(ID).is_none());
    }

    /// Review of b8af53a1e, finding 1: a pane inherited from a predecessor that has since died
    /// stayed on the dead predecessor's route after it exited here, so its id was still routed to
    /// the dead socket and the listing could never drop the predecessor.
    #[tokio::test]
    async fn an_exited_inherited_pane_leaves_the_dead_predecessors_route() {
        use std::os::unix::fs::PermissionsExt;
        let runtime_dir = tempfile::Builder::new()
            .prefix("fxip")
            .tempdir_in("/tmp")
            .unwrap();
        std::fs::set_permissions(runtime_dir.path(), std::fs::Permissions::from_mode(0o700))
            .unwrap();
        // A predecessor socket named for a pid that has exited, left on disk as a refused endpoint.
        let mut predecessor = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        let pid = predecessor.id();
        predecessor.wait().unwrap();
        let socket = runtime_dir.path().join(format!("legacy-{pid}-1.sock"));
        drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());

        let keeper_dir = tempfile::tempdir().expect("isolated keeper directory");
        let service = Arc::new(TerminalService::default());
        service.install_keeper(keeper_runtime(keeper_dir.path()));
        let router = crate::daemon::proxy::SessionRouter::new(Arc::clone(&service));
        let peer = Arc::new(crate::daemon::proxy::LegacyPeer::new(
            socket,
            vec!["inherited".into()],
        ));
        router.add_legacy_peer(Arc::clone(&peer));

        // The pump already dropped the runtime entries of the exited pane, so the keeper no longer
        // owns it.
        service.settle_ended_keeper_pane("inherited").await;

        assert!(
            !peer.contains_session("inherited"),
            "the exited pane is still on the dead predecessor's route"
        );
        assert!(router.find_legacy_peer_for_session("inherited").is_none());
        router.list_sessions().await;
        assert!(
            router.legacy_peers().is_empty(),
            "a dead predecessor routing nothing is still polled"
        );
    }
}
