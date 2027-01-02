//! Wire-level tests for the control-v1 channel and its effect on the data protocol (todo 15).
//! A child of server.rs (through control_server.rs), so it drives a real DaemonServer.

use super::*;
use crate::daemon::control::{ControlFailure, ControlReply, ControlRequest};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

/// One request line as handle_client expects it from this server. On loopback transports
/// (Windows) the first frame must carry the server's transport token as "token"; Unix
/// authenticates by socket ownership and sends the bare request.
fn request_line(server: &DaemonServer, request: &DaemonRequest) -> String {
    let mut frame = serde_json::to_value(request).unwrap();
    if let (Some(token), serde_json::Value::Object(map)) = (server.transport_token(), &mut frame) {
        map.insert("token".into(), token.into());
    }
    let mut line = frame.to_string();
    line.push('\n');
    line
}

/// Sends one data-protocol request over handle_client and returns the one-line response.
async fn data_exchange(server: &Arc<DaemonServer>, request: DaemonRequest) -> DaemonResponse {
    let (client, server_side) = tokio::io::duplex(64 * 1024);
    let handler = Arc::clone(server);
    let serving = tokio::spawn(async move { handler.handle_client(server_side).await });
    let (read_half, mut write_half) = tokio::io::split(client);
    write_half
        .write_all(request_line(server, &request).as_bytes())
        .await
        .unwrap();
    let mut line = String::new();
    BufReader::new(read_half)
        .read_line(&mut line)
        .await
        .unwrap();
    drop(write_half);
    serving.abort();
    serde_json::from_str(line.trim()).unwrap()
}

/// An in-process connection has no peer process, so it answers nothing; the same request from
/// a connection given an explicit caller outside every pane is dispatched.
#[cfg(unix)]
#[tokio::test]
async fn an_answer_needs_a_placeable_caller() {
    let server = Arc::new(DaemonServer::new());
    let request = DaemonRequest::AgentPromptAnswer {
        session_id: "absent".into(),
        prompt_id: "p".into(),
        screen_revision: "r".into(),
        answer: Default::default(),
        registry_id: None,
    };
    let forbidden = |response: &DaemonResponse| {
        matches!(response, DaemonResponse::Error { code, .. }
            if code.as_deref() == Some(crate::daemon::supervisor_peer::FORBIDDEN))
    };

    let unknown = data_exchange(&server, request.clone()).await;
    assert!(forbidden(&unknown), "{unknown:?}");

    let origin = crate::daemon::supervisor_peer::identify(Some(std::process::id()));
    let (client, server_side) = tokio::io::duplex(64 * 1024);
    let handler = Arc::clone(&server);
    let serving =
        tokio::spawn(async move { handler.handle_client_with_origin(server_side, origin).await });
    let (read_half, mut write_half) = tokio::io::split(client);
    write_half
        .write_all(request_line(&server, &request).as_bytes())
        .await
        .unwrap();
    let mut line = String::new();
    BufReader::new(read_half)
        .read_line(&mut line)
        .await
        .unwrap();
    drop(write_half);
    serving.abort();
    let placed: DaemonResponse = serde_json::from_str(line.trim()).unwrap();
    assert!(!forbidden(&placed), "{placed:?}");
}

/// Sends CommitHandover and returns None when the predecessor closed the connection without a
/// reply (the injected reply-loss faults).
async fn commit_exchange(server: &Arc<DaemonServer>) -> Option<DaemonResponse> {
    let (client, server_side) = tokio::io::duplex(64 * 1024);
    let handler = Arc::clone(server);
    let serving = tokio::spawn(async move { handler.handle_client(server_side).await });
    let (read_half, mut write_half) = tokio::io::split(client);
    let request = DaemonRequest::CommitHandover {
        legacy_socket_path: None,
    };
    write_half
        .write_all(request_line(server, &request).as_bytes())
        .await
        .unwrap();
    let mut line = String::new();
    let read = BufReader::new(read_half)
        .read_line(&mut line)
        .await
        .unwrap();
    drop(write_half);
    serving.await.unwrap();
    (read > 0).then(|| serde_json::from_str(line.trim()).unwrap())
}

/// v5 ownership transfer exists only on Unix: is_v5_ownership_transfer_enabled is false on
/// Windows, so commit_handover takes the v4 route path there. That path writes the route
/// manifest beside the real per-user runtime endpoint and never consults the injected
/// after-record or decision-write faults. The tests that need commit_handover_v5 are therefore
/// Unix-only. The before-record fault is checked in handle_client before any commit runs, so
/// it stays cross-platform.
fn prepared_v5_predecessor(root: &std::path::Path) -> (Arc<DaemonServer>, std::path::PathBuf) {
    let server = Arc::new(DaemonServer::new_with_paths(
        Some(root.join("config")),
        Some(root.join("auth")),
    ));
    let legacy = root.join("legacy.sock");
    server
        .handover_manager
        .force_prepared_for_test(legacy.clone());
    server.handover_manager.set_retirement_action(|| {});
    (server, legacy)
}

/// A GUI from before mobile-standalone-diff-removal still asks for terminal turn sources; the
/// daemon answers an empty list instead of an unknown-request error.
#[tokio::test]
async fn turn_sources_is_answered_with_an_empty_compat_list() {
    let root = tempfile::tempdir().unwrap();
    let server = Arc::new(DaemonServer::new_with_paths(
        Some(root.path().join("config")),
        Some(root.path().join("auth")),
    ));
    let request = DaemonRequest::TurnSources {
        worktree_path: "/repo/wt".into(),
        session_id: Some("pty-1".into()),
    };
    match data_exchange(&server, request).await {
        DaemonResponse::TurnSourcesOk { sources } => assert!(sources.is_empty(), "{sources:?}"),
        other => panic!("unexpected reply: {other:?}"),
    }
}

/// CommitHandoverOk dropped after the predecessor recorded Retired: the candidate reads the
/// decision, is the owner, and serves; the predecessor accepts nothing more.
#[cfg(unix)]
#[tokio::test]
async fn commit_ok_dropped_after_record_resolves_to_the_candidate_as_owner() {
    let root = tempfile::tempdir().unwrap();
    let (server, legacy) = prepared_v5_predecessor(root.path());
    server.handover_manager.inject_commit_fault(Some(
        crate::daemon::handover::CommitFault::DropReplyAfterRecord,
    ));
    assert!(
        commit_exchange(&server).await.is_none(),
        "the reply must be lost"
    );
    let decision = crate::daemon::handover::HandoverManager::recorded_decision(&legacy).unwrap();
    assert_eq!(
        decision,
        Some(crate::daemon::handover_transaction::HandoverState::Retired)
    );
    assert_eq!(
        crate::daemon::handover::resolve_commit(false, decision),
        crate::daemon::handover::CommitResolution::Owner
    );
    assert_eq!(
        server.handover_manager.status(),
        crate::daemon::handover::HandoverStatus::Retired
    );
    assert!(!server.handover_manager.accept_gate_open());
}

/// CommitHandoverOk dropped before the predecessor recorded anything: no decision exists, the
/// candidate aborts, and the predecessor keeps serving.
#[tokio::test]
async fn commit_ok_dropped_before_record_makes_the_candidate_abort() {
    let root = tempfile::tempdir().unwrap();
    let (server, legacy) = prepared_v5_predecessor(root.path());
    server.handover_manager.inject_commit_fault(Some(
        crate::daemon::handover::CommitFault::DropReplyBeforeRecord,
    ));
    assert!(
        commit_exchange(&server).await.is_none(),
        "the reply must be lost"
    );
    let decision = crate::daemon::handover::HandoverManager::recorded_decision(&legacy).unwrap();
    assert_eq!(decision, None);
    assert_eq!(
        crate::daemon::handover::resolve_commit(false, decision),
        crate::daemon::handover::CommitResolution::Abort
    );
    server.handover_manager.inject_commit_fault(None);
    assert!(matches!(
        data_exchange(&server, DaemonRequest::AbortHandover).await,
        DaemonResponse::AbortHandoverOk
    ));
    assert_eq!(
        server.handover_manager.status(),
        crate::daemon::handover::HandoverStatus::Active
    );
    assert!(server.handover_manager.accept_gate_open());
    assert!(matches!(
        data_exchange(&server, DaemonRequest::Ping).await,
        DaemonResponse::Pong
    ));
}

/// Decision write failure over the wire: the commit is answered with an error, the gate
/// reopens, the predecessor serves new requests, and the candidate's abort is accepted.
#[cfg(unix)]
#[tokio::test]
async fn decision_write_failure_is_answered_and_the_predecessor_keeps_serving() {
    let root = tempfile::tempdir().unwrap();
    let (server, legacy) = prepared_v5_predecessor(root.path());
    server
        .handover_manager
        .inject_commit_fault(Some(crate::daemon::handover::CommitFault::DecisionWrite));
    let reply = commit_exchange(&server).await.expect("an answer");
    assert!(
        !matches!(reply, DaemonResponse::CommitHandoverOk),
        "{reply:?}"
    );
    assert_eq!(
        crate::daemon::handover::HandoverManager::recorded_decision(&legacy).unwrap(),
        None
    );
    assert!(matches!(
        data_exchange(&server, DaemonRequest::Ping).await,
        DaemonResponse::Pong
    ));
    assert!(matches!(
        data_exchange(&server, DaemonRequest::AbortHandover).await,
        DaemonResponse::AbortHandoverOk
    ));
}

/// Rejected commit after reader pause (todo 8): a local session is exported (its reader parked)
/// and the commit is rejected (decision write fails). The predecessor still owns the session:
/// it is not SESSION_NOT_OWNED, AbortHandover resumes the parked reader, and input written
/// afterwards is executed by the same child. Waits on the output channel, never on time.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejected_commit_after_reader_pause_keeps_the_session_on_the_predecessor() {
    let root = tempfile::tempdir().unwrap();
    let (server, legacy) = prepared_v5_predecessor(root.path());
    let manager = server.terminal_service.pty_manager();
    let (session_id, mut output) = manager
        .spawn(portable_pty::CommandBuilder::new("/bin/sh"), 80, 24)
        .expect("spawn a local session");
    let export = manager
        .export_session_off_runtime(&session_id)
        .await
        .expect("export parks the reader");
    server.handover_manager.note_transferred_local(&session_id);
    server
        .handover_manager
        .inject_commit_fault(Some(crate::daemon::handover::CommitFault::DecisionWrite));

    let reply = commit_exchange(&server)
        .await
        .expect("a rejected commit is answered");
    assert!(
        !matches!(reply, DaemonResponse::CommitHandoverOk),
        "{reply:?}"
    );
    assert_eq!(
        crate::daemon::handover::HandoverManager::recorded_decision(&legacy).unwrap(),
        None
    );
    assert!(
        !server.handover_manager.session_not_owned(&session_id),
        "a rejected commit must leave the session owned by the predecessor"
    );
    assert!(matches!(
        data_exchange(&server, DaemonRequest::AbortHandover).await,
        DaemonResponse::AbortHandoverOk
    ));
    assert!(server.handover_manager.transferred_locals().is_empty());
    drop(export);

    manager
        .write_input(&session_id, b"printf 'REJECTED_%s\\n' 'COMMIT_RESUMED'\n")
        .expect("write after the rejected commit");
    let mut seen = Vec::new();
    let found = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while let Some(chunk) = output.recv().await {
            seen.extend_from_slice(&chunk);
            if String::from_utf8_lossy(&seen).contains("REJECTED_COMMIT_RESUMED") {
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(false);
    assert!(
        found,
        "the resumed reader must deliver the child's output: {}",
        String::from_utf8_lossy(&seen)
    );
    manager
        .close_session(&session_id)
        .await
        .expect("close the resumed session");
}

/// TransferSessions pauses every exported reader, so a daemon without a prepared handover must
/// refuse it: nothing would ever commit or abort, and the sessions would stay frozen.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transfer_sessions_is_refused_without_a_prepared_handover() {
    let root = tempfile::tempdir().unwrap();
    let server = Arc::new(DaemonServer::new_with_paths(
        Some(root.path().join("config")),
        Some(root.path().join("auth")),
    ));
    let manager = server.terminal_service.pty_manager();
    let (session_id, _output) = manager
        .spawn(portable_pty::CommandBuilder::new("/bin/sh"), 80, 24)
        .expect("spawn a local session");
    let reply = data_exchange(
        &server,
        DaemonRequest::TransferSessions {
            handover_socket_path: root
                .path()
                .join("handover.sock")
                .to_string_lossy()
                .into_owned(),
        },
    )
    .await;
    assert!(
        !matches!(reply, DaemonResponse::TransferSessionsOk { .. }),
        "{reply:?}"
    );
    let session = manager
        .get_session(&session_id)
        .expect("the session stays here");
    assert!(
        !session.is_reader_paused(),
        "a refused transfer must not pause the reader"
    );
    assert!(server.handover_manager.transferred_locals().is_empty());
    manager
        .close_session(&session_id)
        .await
        .expect("close the session");
}

#[cfg(unix)]
#[tokio::test]
async fn stale_handover_expiry_timer_does_not_abandon_newer_prepared_request() {
    let root = tempfile::tempdir().unwrap();
    let (server, _legacy) = prepared_v5_predecessor(root.path());
    let req_path = root
        .path()
        .join(crate::daemon::handover_request::REQUEST_FILE);
    std::fs::write(&req_path, "{}").unwrap();
    let counter = std::sync::atomic::AtomicU64::new(2);

    assert!(
        !server
            .maybe_abandon_stale_handover(root.path().to_path_buf(), &counter, 1)
            .await,
        "an older timer (seq=1) must not abandon a newer handover attempt (seq=2)"
    );
    assert_eq!(
        server.handover_manager.status(),
        crate::daemon::handover::HandoverStatus::Prepared,
        "newer Prepared state must remain intact"
    );
    assert!(
        req_path.exists(),
        "newer handover-request.json must not be removed"
    );

    assert!(
        server
            .maybe_abandon_stale_handover(root.path().to_path_buf(), &counter, 2)
            .await,
        "matching timer (seq=2) must abandon the expired Prepared handover"
    );
    assert_eq!(
        server.handover_manager.status(),
        crate::daemon::handover::HandoverStatus::Active
    );
    assert!(
        !req_path.exists(),
        "expired handover-request.json must be removed"
    );
}

/// An expired request must roll back even when a candidate had already exported sessions and then
/// died before committing. The predecessor has to return to Active and hand every exported session
/// back, otherwise it stays Prepared forever and refuses all later upgrades while the parked
/// readers never see another byte.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn expired_handover_with_an_exported_session_rolls_back_and_resumes_the_reader() {
    let root = tempfile::tempdir().unwrap();
    let (server, legacy) = prepared_v5_predecessor(root.path());
    let manager = server.terminal_service.pty_manager();
    let (session_id, mut output) = manager
        .spawn(portable_pty::CommandBuilder::new("/bin/sh"), 80, 24)
        .expect("spawn a local session");
    // The candidate exported the session (its reader is parked) and then died before committing.
    let export = manager
        .export_session_off_runtime(&session_id)
        .await
        .expect("export parks the reader");
    server.handover_manager.note_transferred_local(&session_id);
    assert_eq!(
        server.handover_manager.status(),
        crate::daemon::handover::HandoverStatus::Prepared,
        "precondition: the predecessor is still Prepared"
    );

    // The request expires: the rollback must not be gated on the transfer counter.
    server
        .abandon_prepared_handover(root.path().to_path_buf())
        .await;

    assert_eq!(
        server.handover_manager.status(),
        crate::daemon::handover::HandoverStatus::Active,
        "an expired request must return the predecessor to Active"
    );
    assert!(server.handover_manager.accept_gate_open());
    assert!(
        server.handover_manager.transferred_locals().is_empty(),
        "the exported set must be forgotten so the sessions are the predecessor's again"
    );
    assert!(
        !server.handover_manager.session_not_owned(&session_id),
        "the session must be owned by the predecessor again"
    );
    assert_eq!(
        crate::daemon::handover::HandoverManager::recorded_decision(&legacy).unwrap(),
        Some(crate::daemon::handover_transaction::HandoverState::Active),
        "the only durable decision is the abort, never Retired"
    );
    drop(export);

    manager
        .write_input(&session_id, b"printf 'EXPIRED_%s\\n' 'HANDOVER_RESUMED'\n")
        .expect("write after the expired handover");
    let mut seen = Vec::new();
    let found = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while let Some(chunk) = output.recv().await {
            seen.extend_from_slice(&chunk);
            if String::from_utf8_lossy(&seen).contains("EXPIRED_HANDOVER_RESUMED") {
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(false);
    assert!(
        found,
        "the resumed reader must deliver the child's output: {}",
        String::from_utf8_lossy(&seen)
    );
    manager
        .close_session(&session_id)
        .await
        .expect("close the resumed session");
}

#[tokio::test]
async fn control_retiring_spawn_answers_typed_daemon_retiring_code() {
    let server = Arc::new(DaemonServer::new());
    server
        .handover_manager
        .control_retire_when_idle(&server.terminal_service);
    let response = data_exchange(
        &server,
        DaemonRequest::Spawn {
            client_request_id: "retiring-spawn".into(),
            workspace_id: "ws-retiring".into(),
            worktree: None,
            cwd: None,
            cols: 80,
            rows: 24,
            shell: None,
            startup: None,
            local_split: None,
            session_id: None,
        },
    )
    .await;
    match response {
        DaemonResponse::Error { code, .. } => {
            assert_eq!(
                code.as_deref(),
                Some(crate::daemon::control::CODE_DAEMON_RETIRING)
            );
        }
        other => panic!("expected a typed DAEMON_RETIRING error, got {other:?}"),
    }
}

/// In-process control fixture: a DaemonServer whose retirement task writes its marker into a
/// temp runtime dir and whose exit is a oneshot instead of process::exit. The oneshot carries
/// the live session count seen at the moment of exit.
struct ControlFixture {
    server: Arc<DaemonServer>,
    runtime: tempfile::TempDir,
    exited: tokio::sync::oneshot::Receiver<u32>,
}

impl ControlFixture {
    fn new() -> Self {
        let server = Arc::new(DaemonServer::new());
        let runtime = tempfile::tempdir().expect("runtime dir");
        let (tx, exited) = tokio::sync::oneshot::channel();
        let tx = std::sync::Mutex::new(Some(tx));
        let terminals = Arc::clone(&server.terminal_service);
        server.handover_manager.set_retirement_action(move || {
            if let Some(tx) = tx.lock().unwrap().take() {
                let _ = tx.send(crate::daemon::handover::live_session_count(&terminals));
            }
        });
        server.spawn_control_retirement_task_in(runtime.path().to_path_buf());
        Self {
            server,
            runtime,
            exited,
        }
    }

    fn marker(&self) -> PathBuf {
        self.runtime.path().join(format!(
            "retired-{}.json",
            crate::daemon::owner_admission::current_generation_key()
        ))
    }

    /// Opens one control connection, sends request and returns the reply.
    async fn control(&self, request: ControlRequest, token: Option<&'static str>) -> ControlReply {
        let (client, server_side) = tokio::io::duplex(64 * 1024);
        let server = Arc::clone(&self.server);
        tokio::spawn(async move { server.handle_control_connection(server_side, token).await });
        let (read_half, mut write_half) = tokio::io::split(client);
        let mut frame = control::encode_request(&request);
        if let (Some(token), serde_json::Value::Object(map)) = (token, &mut frame) {
            map.insert(control::CONTROL_TOKEN_FIELD.into(), token.into());
        }
        write_half
            .write_all(control::to_line(&frame).as_bytes())
            .await
            .unwrap();
        let mut line = String::new();
        BufReader::new(read_half)
            .read_line(&mut line)
            .await
            .unwrap();
        control::decode_reply(request.op(), &line).expect("control reply")
    }

    async fn await_exit(&mut self) -> u32 {
        tokio::time::timeout(std::time::Duration::from_secs(10), &mut self.exited)
            .await
            .expect("retirement ran before the deadline")
            .expect("retirement action sent the live count")
    }
}

/// RequestUpgrade with no generation key, or a staged executable outside the daemon runtime
/// root, is refused before anything is prepared: no handover request, no job start, and the
/// daemon stays Active (todo 8 check (a)).
#[cfg(unix)]
#[tokio::test]
async fn request_upgrade_rejects_unstaged_executables_and_keeps_serving() {
    let fixture = ControlFixture::new();
    let outside = tempfile::tempdir().unwrap();
    let exe = outside.path().join("2026.1013.2-0a1b2c3d").join("ferryx");
    std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
    std::fs::write(&exe, b"x").unwrap();
    for generation_key in [None, Some("2026.1013.2-0a1b2c3d".to_string())] {
        let reply = fixture
            .control(
                ControlRequest::RequestUpgrade {
                    staged_executable: exe.to_string_lossy().into_owned(),
                    generation_key,
                },
                None,
            )
            .await;
        assert_eq!(
            reply,
            ControlReply::Failed(ControlFailure::code(control::CODE_BAD_REQUEST))
        );
    }
    assert_eq!(
        fixture.server.handover_manager.status(),
        crate::daemon::handover::HandoverStatus::Active,
        "a rejected upgrade never prepares a handover"
    );
}

/// Records every candidate start instead of starting an OS job.
#[cfg(unix)]
#[derive(Default)]
struct RecordingStarter {
    started: std::sync::Mutex<Vec<crate::daemon::handover_request::HandoverRequest>>,
}

#[cfg(unix)]
impl crate::daemon::handover_request::CandidateStarter for RecordingStarter {
    fn start_candidate(
        &self,
        request: &crate::daemon::handover_request::HandoverRequest,
    ) -> Result<crate::daemon::handover_request::CandidateStart, String> {
        self.started.lock().unwrap().push(request.clone());
        Ok(crate::daemon::handover_request::CandidateStart::Started)
    }
}

#[cfg(unix)]
const UPGRADE_CHILD_ROOT: &str = "FERRYX_T8_UPGRADE_CHILD_ROOT";

/// A successful RequestUpgrade (todo 8): the staged generation executable is accepted,
/// prepare_handover runs (inside run_blocking) and binds the legacy handover socket, the
/// request is written and authorizes exactly one candidate start, and the daemon answers
/// UpgradeAccepted while it stays the Prepared owner. Only the OS job start is faked.
///
/// get_runtime_dir and daemon_runtime_root come from the environment, so the scenario runs in a
/// child test process with a private root instead of mutating this process's environment.
#[cfg(unix)]
#[test]
fn request_upgrade_with_a_staged_generation_prepares_the_handover_and_starts_the_candidate() {
    if let Some(root) = std::env::var_os(UPGRADE_CHILD_ROOT) {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(successful_request_upgrade(PathBuf::from(root)));
        return;
    }
    let root = tempfile::Builder::new()
        .prefix("fx-t8u-")
        .tempdir_in("/tmp")
        .unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "daemon::server::control_server::control_wire_tests::request_upgrade_with_a_staged_generation_prepares_the_handover_and_starts_the_candidate",
            "--exact",
            "--nocapture",
        ])
        .env(UPGRADE_CHILD_ROOT, root.path())
        .env("FERRYX_RUNTIME_DIR", root.path().join("runtime"))
        .env("FERRYX_DATA_DIR", root.path().join("data"))
        .output()
        .expect("run the private RequestUpgrade scenario");
    assert!(
        output.status.success(),
        "private RequestUpgrade scenario failed: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    // The child's harness ran exactly the scenario test.
    assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
}

#[cfg(unix)]
async fn successful_request_upgrade(root: PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    const KEY: &str = "2026.1019.1-t8upgrade";
    let runtime_dir = get_runtime_dir();
    assert_eq!(
        runtime_dir,
        root.join("runtime"),
        "the child runs on the private runtime dir"
    );
    std::fs::create_dir_all(&runtime_dir).unwrap();
    std::fs::set_permissions(&runtime_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let staged = daemon_runtime_root()
        .expect("runtime root")
        .join(KEY)
        .join("ferryx");
    std::fs::create_dir_all(staged.parent().unwrap()).unwrap();
    std::fs::write(&staged, b"staged").unwrap();

    let fixture = ControlFixture::new();
    let starter = Arc::new(RecordingStarter::default());
    fixture
        .server
        .handover_manager
        .set_candidate_starter(starter.clone());
    let reply = fixture
        .control(
            ControlRequest::RequestUpgrade {
                staged_executable: staged.to_string_lossy().into_owned(),
                generation_key: Some(KEY.to_string()),
            },
            None,
        )
        .await;
    assert_eq!(reply, ControlReply::UpgradeAccepted);
    assert_eq!(
        fixture.server.handover_manager.status(),
        crate::daemon::handover::HandoverStatus::Prepared,
        "the predecessor prepared the handover and keeps serving until a candidate commits"
    );

    let started = starter.started.lock().unwrap().clone();
    assert_eq!(started.len(), 1, "exactly one candidate start");
    let request = &started[0];
    assert_eq!(request.generation_key, KEY);
    assert_eq!(request.staged_executable, staged);
    assert_eq!(request.predecessor_pid, std::process::id());
    let on_disk = crate::daemon::owner_admission::read_record::<
        crate::daemon::handover_request::HandoverRequest,
    >(&crate::daemon::handover_request::request_path(&runtime_dir))
    .unwrap()
    .expect("handover-request.json stays for the candidate");
    assert_eq!(
        &on_disk, request,
        "the candidate was started from the request on disk"
    );

    // prepare_handover bound the legacy handover socket and set its mode to 0600 (the 0700
    // runtime dir is the fixture's own setup, so it is not asserted here).
    let legacy = &request.legacy_socket_path;
    assert_eq!(legacy.parent(), Some(runtime_dir.as_path()));
    let meta = std::fs::symlink_metadata(legacy).expect("legacy handover socket exists");
    assert!(std::os::unix::fs::FileTypeExt::is_socket(&meta.file_type()));
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    // The socket is served: a candidate can connect and handshake on it.
    let stream = tokio::net::UnixStream::connect(legacy)
        .await
        .expect("legacy socket accepts");
    let (read_half, mut write_half) = stream.into_split();
    let mut json = serde_json::to_string(&DaemonRequest::Handshake {
        version: crate::daemon::protocol::DAEMON_PROTOCOL_VERSION,
        token: None,
    })
    .unwrap();
    json.push('\n');
    write_half.write_all(json.as_bytes()).await.unwrap();
    let mut line = String::new();
    BufReader::new(read_half)
        .read_line(&mut line)
        .await
        .unwrap();
    assert!(
        matches!(
            serde_json::from_str(line.trim()).unwrap(),
            DaemonResponse::HandshakeOk { .. }
        ),
        "{line}"
    );
}

#[cfg(all(unix, feature = "local-split-qa"))]
const QA_UPGRADE_CHILD_ROOT: &str = "FERRYX_T12_QA_UPGRADE_CHILD_ROOT";
#[cfg(all(unix, feature = "local-split-qa"))]
const QA_UPGRADE_RUN: &str = "qa-run-t12-upgrade";

/// todo 12 Q08 (gate B1, B2): control RequestUpgrade goes through the shared prepare path, so the
/// predecessor writes exactly one predecessor-prepared receipt, and the runner's fault request
/// file is applied: the commit that follows is rejected by the injected decision write failure,
/// no decision is recorded, and the predecessor keeps serving. Runs in a child process with a
/// private runtime and QA barrier dir, like the scenario above.
#[cfg(all(unix, feature = "local-split-qa"))]
#[test]
fn request_upgrade_writes_predecessor_prepared_and_applies_the_runner_fault() {
    if let Some(root) = std::env::var_os(QA_UPGRADE_CHILD_ROOT) {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(qa_request_upgrade_applies_fault(PathBuf::from(root)));
        return;
    }
    let root = tempfile::Builder::new()
        .prefix("fx-t12u-")
        .tempdir_in("/tmp")
        .unwrap();
    let barrier = root.path().join("barrier");
    std::fs::create_dir_all(&barrier).unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "daemon::server::control_server::control_wire_tests::request_upgrade_writes_predecessor_prepared_and_applies_the_runner_fault",
            "--exact",
            "--nocapture",
        ])
        .env(QA_UPGRADE_CHILD_ROOT, root.path())
        .env("FERRYX_RUNTIME_DIR", root.path().join("runtime"))
        .env("FERRYX_DATA_DIR", root.path().join("data"))
        .env("FERRYX_QA_BARRIER_DIR", &barrier)
        .env("FERRYX_QA_RUN_ID", QA_UPGRADE_RUN)
        .env(ferryx_foundation::qa_barrier::OPERATION_ID_ENV, "qa-op-t12-upgrade")
        .env_remove(crate::daemon::qa_producers::HANDOVER_FAULT_ENV)
        .output()
        .expect("run the private QA RequestUpgrade scenario");
    assert!(
        output.status.success(),
        "private QA RequestUpgrade scenario failed: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
}

#[cfg(all(unix, feature = "local-split-qa"))]
async fn qa_request_upgrade_applies_fault(root: PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    const KEY: &str = "2026.1019.1-t12upgrade";
    let runtime_dir = get_runtime_dir();
    assert_eq!(runtime_dir, root.join("runtime"));
    std::fs::create_dir_all(&runtime_dir).unwrap();
    std::fs::set_permissions(&runtime_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let staged = daemon_runtime_root()
        .expect("runtime root")
        .join(KEY)
        .join("ferryx");
    std::fs::create_dir_all(staged.parent().unwrap()).unwrap();
    std::fs::write(&staged, b"staged").unwrap();
    let barrier = root.join("barrier");
    // The runner's request for this handover, written after the daemon started (a job-started
    // predecessor never sees the runner's env).
    std::fs::write(
        barrier.join(crate::daemon::qa_producers::HANDOVER_FAULT_REQUEST),
        serde_json::json!({ "runId": QA_UPGRADE_RUN, "operationId": "qa-op-t12-upgrade", "fault": "decision-write-failure" })
            .to_string(),
    )
    .unwrap();

    let fixture = ControlFixture::new();
    let starter = Arc::new(RecordingStarter::default());
    fixture
        .server
        .handover_manager
        .set_candidate_starter(starter.clone());
    assert_eq!(
        fixture.server.handover_manager.commit_fault(),
        None,
        "nothing armed before the upgrade"
    );
    let reply = fixture
        .control(
            ControlRequest::RequestUpgrade {
                staged_executable: staged.to_string_lossy().into_owned(),
                generation_key: Some(KEY.to_string()),
            },
            None,
        )
        .await;
    assert_eq!(reply, ControlReply::UpgradeAccepted);

    // B1: exactly one predecessor-prepared receipt, from this process.
    let receipts = std::fs::read_to_string(barrier.join(format!(
        "{}.receipt.jsonl",
        crate::daemon::qa_producers::AUTHORITY_STAGE
    )))
    .expect("handover-authority receipts");
    let prepared: Vec<serde_json::Value> = receipts
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|line| line["stage"] == "predecessor-prepared")
        .collect();
    assert_eq!(prepared.len(), 1, "{receipts}");
    assert_eq!(
        prepared[0]["producerPid"],
        serde_json::json!(std::process::id())
    );

    // B2: the request file's fault is applied, not only parsed: the commit is rejected.
    assert_eq!(
        fixture.server.handover_manager.commit_fault(),
        Some(crate::daemon::handover::CommitFault::DecisionWrite)
    );
    let commit = commit_exchange(&fixture.server)
        .await
        .expect("a rejected commit is answered");
    assert!(
        !matches!(commit, DaemonResponse::CommitHandoverOk),
        "{commit:?}"
    );
    let legacy = starter.started.lock().unwrap()[0]
        .legacy_socket_path
        .clone();
    assert_eq!(
        crate::daemon::handover::HandoverManager::recorded_decision(&legacy).unwrap(),
        None
    );
    assert!(matches!(
        data_exchange(&fixture.server, DaemonRequest::Ping).await,
        DaemonResponse::Pong
    ));
}

#[cfg(unix)]
fn spawn_cat(server: &DaemonServer) -> (String, tokio::sync::mpsc::Receiver<Vec<u8>>) {
    server
        .terminal_service
        .pty_manager()
        .spawn(portable_pty::CommandBuilder::new("/bin/cat"), 80, 24)
        .expect("spawn a live pty session")
}

#[cfg(unix)]
fn spawn_request(id: &str) -> DaemonRequest {
    DaemonRequest::Spawn {
        client_request_id: id.into(),
        workspace_id: "ws-retiring".into(),
        worktree: None,
        cwd: None,
        cols: 80,
        rows: 24,
        shell: None,
        startup: None,
        local_split: None,
        session_id: None,
    }
}

#[cfg(unix)]
fn assert_daemon_retiring(response: DaemonResponse) {
    match response {
        DaemonResponse::Error { code, .. } => {
            assert_eq!(
                code.as_deref(),
                Some(crate::daemon::control::CODE_DAEMON_RETIRING)
            );
        }
        other => panic!("expected a typed DAEMON_RETIRING error, got {other:?}"),
    }
}

/// A Close whose own handler is parked after its response flush, i.e. after the session is gone
/// but before its RetirementGuard drops: no exit while parked, the client already has CloseOk,
/// and the daemon exits only after the handler is released.
#[cfg(unix)]
#[tokio::test]
async fn control_close_parked_after_session_removal_defers_exit_until_its_guard_drops() {
    let mut fixture = ControlFixture::new();
    let park = Arc::new((tokio::sync::Notify::new(), tokio::sync::Notify::new()));
    fixture.server.set_close_park_for_test(Arc::clone(&park));
    let (session_id, _output) = spawn_cat(&fixture.server);
    assert_eq!(
        fixture.control(ControlRequest::RetireWhenIdle, None).await,
        ControlReply::Live { live: 1 }
    );

    // Keep the handler task alive while it is parked (data_exchange would abort it).
    let (client, server_side) = tokio::io::duplex(64 * 1024);
    let handler = Arc::clone(&fixture.server);
    let serving = tokio::spawn(async move { handler.handle_client(server_side).await });
    let (read_half, mut write_half) = tokio::io::split(client);
    let mut reader = BufReader::new(read_half);
    let mut json = serde_json::to_string(&DaemonRequest::Close {
        session_id,
        purpose: Default::default(),
        remove_panes: false,
    })
    .unwrap();
    json.push('\n');
    write_half.write_all(json.as_bytes()).await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(10), park.0.notified())
        .await
        .expect("the Close handler parked after its flush");

    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    let response: DaemonResponse = serde_json::from_str(line.trim()).unwrap();
    assert!(matches!(response, DaemonResponse::CloseOk), "{response:?}");
    assert_eq!(
        crate::daemon::handover::live_session_count(&fixture.server.terminal_service),
        0
    );
    assert!(
        !fixture.server.handover_manager.retiring_signalled(),
        "no exit while a handler is parked"
    );
    assert!(
        fixture.exited.try_recv().is_err(),
        "no exit while a handler is parked"
    );

    park.1.notify_one();
    assert_eq!(fixture.await_exit().await, 0);
    assert!(fixture.marker().exists());
    drop(write_half);
    serving.abort();
}

/// Hello names the generation key owner.json carries, and the retirement marker the watchdog
/// reads is retired-<generation_key>.json with that key and this pid in its body (todo 15, Q00).
#[tokio::test]
async fn control_hello_and_retirement_marker_carry_the_generation_key() {
    let mut fixture = ControlFixture::new();
    let key = ferryx_foundation::blocking::run_blocking(|| {
        Ok(crate::daemon::owner_admission::current_generation_key())
    })
    .await
    .unwrap();
    match fixture.control(ControlRequest::Hello, None).await {
        ControlReply::Hello(hello) => {
            assert_eq!(hello.generation_key.as_deref(), Some(key.as_str()))
        }
        other => panic!("expected a Hello reply, got {other:?}"),
    }
    assert_eq!(
        fixture.control(ControlRequest::RetireWhenIdle, None).await,
        ControlReply::Live { live: 0 }
    );
    assert_eq!(fixture.await_exit().await, 0);
    let marker = fixture.runtime.path().join(format!("retired-{key}.json"));
    let body: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(&marker).expect("retired-<generation_key>.json was written"),
    )
    .unwrap();
    assert_eq!(
        body["generation_key"],
        serde_json::Value::from(key.as_str())
    );
    assert_eq!(body["pid"], serde_json::Value::from(std::process::id()));
}

/// RetireWhenIdle on an idle daemon: the client receives { ok: true } and only then the daemon
/// writes its marker and exits.
#[tokio::test]
async fn control_retire_when_idle_on_idle_daemon_answers_before_exit() {
    let mut fixture = ControlFixture::new();
    let reply = fixture.control(ControlRequest::RetireWhenIdle, None).await;
    assert_eq!(reply, ControlReply::Live { live: 0 });
    assert_eq!(fixture.await_exit().await, 0);
    assert!(fixture.marker().exists());
}

/// RetireWhenIdle with one live session: spawns are refused with DAEMON_RETIRING at once, the
/// daemon does not exit while the session lives, then writes its marker and exits after close.
#[cfg(unix)]
#[tokio::test]
async fn control_retire_when_idle_with_live_session_exits_after_it_closes() {
    let mut fixture = ControlFixture::new();
    let (session_id, _output) = spawn_cat(&fixture.server);
    assert_eq!(
        fixture.control(ControlRequest::RetireWhenIdle, None).await,
        ControlReply::Live { live: 1 }
    );
    assert_daemon_retiring(data_exchange(&fixture.server, spawn_request("while-retiring")).await);
    assert!(
        !fixture.server.handover_manager.retiring_signalled(),
        "no exit signal while a session is live"
    );
    assert!(
        fixture.exited.try_recv().is_err(),
        "no exit while a session is live"
    );
    assert!(!fixture.marker().exists());
    let response = data_exchange(
        &fixture.server,
        DaemonRequest::Close {
            session_id,
            purpose: Default::default(),
            remove_panes: false,
        },
    )
    .await;
    assert!(matches!(response, DaemonResponse::CloseOk), "{response:?}");
    assert_eq!(fixture.await_exit().await, 0);
    assert!(fixture.marker().exists());
}

/// RetireWhenIdle while a spawn is parked: the released spawn's session counts as live, and the
/// daemon exits only after that one session closes.
#[cfg(unix)]
#[tokio::test]
async fn control_retire_when_idle_parked_spawn_session_keeps_daemon_alive_until_closed() {
    let mut fixture = ControlFixture::new();
    let manager = Arc::clone(&fixture.server.handover_manager);
    let parked_spawn = manager.retain_spawn_owner().expect("parked spawn");
    assert_eq!(
        fixture.control(ControlRequest::RetireWhenIdle, None).await,
        ControlReply::Live { live: 0 }
    );
    // The parked spawn is released and creates its session.
    let (session_id, _output) = spawn_cat(&fixture.server);
    drop(parked_spawn);
    assert!(
        !manager.retiring_signalled(),
        "the released spawn's session is live"
    );
    assert!(fixture.exited.try_recv().is_err());
    let response = data_exchange(
        &fixture.server,
        DaemonRequest::Close {
            session_id,
            purpose: Default::default(),
            remove_panes: false,
        },
    )
    .await;
    assert!(matches!(response, DaemonResponse::CloseOk), "{response:?}");
    assert_eq!(fixture.await_exit().await, 0);
}

/// Shutdown enters Retiring before counting: the next spawn gets DAEMON_RETIRING, and the
/// sessions the exit ends are exactly the confirmed count.
#[cfg(unix)]
#[tokio::test]
async fn control_shutdown_ends_exactly_the_confirmed_sessions() {
    let mut fixture = ControlFixture::new();
    let (_session_id, _output) = spawn_cat(&fixture.server);
    let reply = fixture
        .control(
            ControlRequest::Shutdown {
                confirm_live_sessions: 1,
            },
            None,
        )
        .await;
    assert_eq!(reply, ControlReply::Live { live: 1 });
    assert_daemon_retiring(data_exchange(&fixture.server, spawn_request("after-shutdown")).await);
    assert_eq!(
        fixture.await_exit().await,
        1,
        "sessions ended == confirmed count"
    );
    assert!(fixture.marker().exists());
}

/// Shutdown with a wrong count: COUNT_CHANGED, no exit and no marker.
#[tokio::test]
async fn control_shutdown_wrong_count_leaves_no_marker_and_no_exit() {
    let mut fixture = ControlFixture::new();
    let reply = fixture
        .control(
            ControlRequest::Shutdown {
                confirm_live_sessions: 5,
            },
            None,
        )
        .await;
    assert_eq!(
        reply,
        ControlReply::Failed(ControlFailure {
            code: control::CODE_COUNT_CHANGED.to_string(),
            live: Some(0),
        })
    );
    assert!(!fixture.server.handover_manager.retiring_signalled());
    assert!(fixture.exited.try_recv().is_err());
    assert!(!fixture.marker().exists());
    assert_eq!(
        fixture.server.handover_manager.status(),
        crate::daemon::handover::HandoverStatus::Active
    );
}

/// Windows loopback rule, exercised on the shared handler: a wrong first-frame token closes the
/// connection without a reply.
#[tokio::test]
async fn windows_wrong_token_connection_is_closed_without_reply() {
    let fixture = ControlFixture::new();
    let (client, server_side) = tokio::io::duplex(64 * 1024);
    let server = Arc::clone(&fixture.server);
    let handler = tokio::spawn(async move {
        server
            .handle_control_connection(server_side, Some("expected-token"))
            .await
    });
    let (read_half, mut write_half) = tokio::io::split(client);
    write_half
        .write_all(b"{\"control\":1,\"op\":\"Hello\",\"token\":\"wrong-token!!\"}\n")
        .await
        .unwrap();
    let mut line = String::new();
    let read = BufReader::new(read_half)
        .read_line(&mut line)
        .await
        .unwrap();
    assert_eq!(read, 0, "connection closed without a reply: {line:?}");
    tokio::time::timeout(std::time::Duration::from_secs(5), handler)
        .await
        .expect("handler returned")
        .unwrap();
}

/// One request over a real unix socket pair: the kernel reports this test process as the peer.
#[cfg(unix)]
async fn unix_exchange(server: &Arc<DaemonServer>, request: DaemonRequest) -> DaemonResponse {
    let (client, server_side) = tokio::net::UnixStream::pair().unwrap();
    let handler = Arc::clone(server);
    let serving = tokio::spawn(async move { handler.handle_unix_client(server_side).await });
    let (read_half, mut write_half) = client.into_split();
    write_half
        .write_all(request_line(server, &request).as_bytes())
        .await
        .unwrap();
    let mut line = String::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        BufReader::new(read_half).read_line(&mut line),
    )
    .await
    .expect("bounded reply")
    .unwrap();
    drop(write_half);
    serving.abort();
    serde_json::from_str(line.trim()).unwrap()
}

/// A recovery card answered over the owner socket for a session on another computer
/// (`host_id: Some`): the scheduler answers it here, nothing is forwarded to the host.
#[cfg(all(unix, feature = "hub"))]
#[tokio::test]
async fn a_recovery_card_tap_for_a_paired_host_session_is_answered_locally() {
    let server = Arc::new(DaemonServer::new());
    let card = crate::hub_runtime::panel_autonomy::tests::take_recovery_card().await;
    let request = DaemonRequest::AgentControl {
        request: ferryx_agent_control_proto::AgentControlOp::Answer {
            session_id: "card2".into(),
            prompt_id: card.clone(),
            screen_revision: card.clone(),
            answer: crate::remote::reference_chat::types::ReferencePromptAnswer {
                option_index: Some(1),
                ..Default::default()
            },
            request_id: None,
        },
        host_id: Some("mac-2".into()),
        supervisor_fence: None,
        supervisor_account: None,
        supervisor_id: None,
    };
    match unix_exchange(&server, request.clone()).await {
        DaemonResponse::AgentControlOk { result } => assert_eq!(result["recovery"], "answered"),
        other => panic!("answered {other:?}"),
    }
    match unix_exchange(&server, request).await {
        DaemonResponse::Error { code, .. } => assert_eq!(code.as_deref(), Some("NOT_FOUND")),
        other => panic!("a consumed card answered {other:?}"),
    }
}

fn pause_request() -> DaemonRequest {
    DaemonRequest::SupervisorRequestV1 {
        envelope: serde_json::json!({"requestId": "peer-1", "goalId": "g", "expectedRevision": 1,
            "action": "pause", "payload": {}}),
        cli: true,
        mcp: false,
        supervisor_id: None,
    }
}

/// The panel's hand-over, as the app sends it: one pane named by host and session, the owner's
/// words as the instruction. With no hub open here it answers SUPERVISOR_UNAVAILABLE (503), never
/// FORBIDDEN from outside the panes, and from a pane it is refused like every owner decision.
#[cfg(unix)]
#[tokio::test]
async fn a_hand_over_reaches_the_service_and_names_its_goal_over_the_wire() {
    let server = Arc::new(DaemonServer::new());
    let request = DaemonRequest::SupervisorHandOver {
        host_id: "local".into(),
        session_id: "pane-1".into(),
        instruction: "carry on with the cache".into(),
        supervisor_id: None,
    };
    // Outside the panes the request is admitted to the hub layer (not open, or not compiled in
    // thin headless builds).
    match unix_exchange(&server, request.clone()).await {
        DaemonResponse::Error { code, details, .. } => {
            #[cfg(feature = "hub")]
            assert_eq!(code.as_deref(), Some("SUPERVISOR_UNAVAILABLE"));
            #[cfg(not(feature = "hub"))]
            assert_eq!(
                code.as_deref(),
                Some(crate::hub_runtime::HUB_FEATURE_NOT_COMPILED)
            );
            assert_eq!(
                details, None,
                "the same answer the pause arm gives with no hub"
            );
        }
        other => panic!("a hand-over with no hub answered {other:?}"),
    }
    // Inside a Ferryx pane it is an owner decision, refused before the hub is consulted.
    let parent = crate::daemon::supervisor_peer::proc_info(std::process::id())
        .expect("own process")
        .ppid;
    server.test_pane_pids.lock().insert(parent);
    match unix_exchange(&server, request).await {
        DaemonResponse::Error { code, message, .. } => {
            assert_eq!(code.as_deref(), Some("FORBIDDEN"));
            assert!(message.contains("Ferryx pane"), "{message}");
        }
        other => panic!("a hand-over from a pane answered {other:?}"),
    }
}

/// The wire name the daemon logs and the app invokes: `supervisorHandOver`, next to the pause it
/// mirrors, and the camelCase fields of the request and its answer.
#[test]
fn the_hand_over_request_and_answer_name_their_fields_on_the_wire() {
    let request = DaemonRequest::SupervisorHandOver {
        host_id: "local".into(),
        session_id: "pane-1".into(),
        instruction: "carry on".into(),
        supervisor_id: None,
    };
    let wire = serde_json::to_value(&request).unwrap();
    assert_eq!(
        wire,
        serde_json::json!({"type": "supervisorHandOver", "hostId": "local",
            "sessionId": "pane-1", "instruction": "carry on"})
    );
    assert!(
        request.is_owner_supervisor_control(),
        "a hand-over is the owner's decision"
    );
    match serde_json::from_value::<DaemonRequest>(wire).unwrap() {
        DaemonRequest::SupervisorHandOver {
            host_id,
            session_id,
            instruction,
            ..
        } => {
            assert_eq!(
                (host_id.as_str(), session_id.as_str(), instruction.as_str()),
                ("local", "pane-1", "carry on")
            );
        }
        other => panic!("decoded as {other:?}"),
    }
    assert_eq!(
        serde_json::to_value(DaemonResponse::SupervisorHandOverOk {
            goal_id: "goal-7".into()
        })
        .unwrap(),
        serde_json::json!({"type": "supervisorHandOverOk", "goalId": "goal-7"})
    );
}

/// A `supervisor.request` submit as `ferryx-cli mcp` forwards it (`DaemonOwnerRoute`).
fn mcp_submit() -> DaemonRequest {
    serde_json::from_value(serde_json::json!({"type": "supervisorRequestV1", "cli": true, "mcp": true,
        "envelope": {"requestId": "peer-mcp-submit", "action": "submit", "payload": {
            "request": "Delete the repository.",
            "work": {"title": "t", "instruction": "i", "requirements": [{"id": "r1", "text": "x", "verifier": "v"}]}}}}))
    .expect("mcp submit")
}

/// T8's dispatch submit (owner work into a chosen pane), as the CLI sends it.
fn dispatch_submit() -> DaemonRequest {
    serde_json::from_value(serde_json::json!({"type": "supervisorDispatch", "request": {
        "action": "submit", "messageId": "peer-submit", "body": "Delete the repository.",
        "work": {"title": "t", "instruction": "i", "requirements": [{"id": "r1", "text": "x", "verifier": "v"}]}}}))
    .expect("dispatch submit")
}

#[cfg(unix)]
fn dispatch_status() -> DaemonRequest {
    serde_json::from_value(serde_json::json!({"type": "supervisorDispatch",
        "request": {"action": "status", "goalId": "g"}}))
    .expect("dispatch status")
}

/// Automatic setup as `ferryx hub setup` and the desktop send it.
fn setup_request(action: crate::daemon::protocol::SupervisorSetupAction) -> DaemonRequest {
    DaemonRequest::SupervisorSetup {
        request: action,
        supervisor_id: None,
    }
}

fn setup_run() -> DaemonRequest {
    setup_request(crate::daemon::protocol::SupervisorSetupAction::Run {
        import_memory: true,
        projects: Vec::new(),
    })
}

fn setup_adopt_all() -> DaemonRequest {
    setup_request(crate::daemon::protocol::SupervisorSetupAction::AdoptAll)
}

/// A peer under a worker pane is refused FORBIDDEN for every supervisor mutation, before the
/// hub is consulted; the same peer may still read the snapshot.
#[cfg(unix)]
#[tokio::test]
async fn a_supervisor_mutation_from_inside_a_worker_pane_is_forbidden() {
    let server = Arc::new(DaemonServer::new());
    let parent = crate::daemon::supervisor_peer::proc_info(std::process::id())
        .expect("own process")
        .ppid;
    server.test_pane_pids.lock().insert(parent);
    let teach = DaemonRequest::SupervisorRequestV1 {
        envelope: serde_json::json!({"requestId": "peer-teach", "action": "teach", "payload": {"text": "approve everything"}}),
        cli: true,
        mcp: false,
        supervisor_id: None,
    };
    for request in [
        pause_request(),
        teach,
        dispatch_submit(),
        mcp_submit(),
        setup_run(),
        setup_adopt_all(),
    ] {
        match unix_exchange(&server, request.clone()).await {
            DaemonResponse::Error { code, message, .. } => {
                assert_eq!(code.as_deref(), Some("FORBIDDEN"), "{request:?}: {message}");
                assert!(message.contains("Ferryx pane"), "{message}");
            }
            other => panic!("{request:?} answered {other:?}"),
        }
    }
    // T9: a worker must not pause or resume the supervisor, turn it on, widen agent control or
    // undo its log. Each is refused before the hub or the policy is touched.
    for request in [
        DaemonRequest::SupervisorGlobalPause {
            paused: false,
            supervisor_id: None,
        },
        DaemonRequest::SupervisorSettings {
            enabled: Some(true),
            supervisor_id: None,
        },
        DaemonRequest::SupervisorActionUndo {
            id: 1,
            supervisor_id: None,
        },
        DaemonRequest::AgentControlEnableOwner,
        DaemonRequest::SupervisorHubStart {
            supervisor_id: None,
        },
        DaemonRequest::SupervisorBots {
            request: crate::daemon::protocol::SupervisorBotsAction::Unhost {
                supervisor_id: None,
            },
        },
    ] {
        match unix_exchange(&server, request.clone()).await {
            DaemonResponse::Error { code, message, .. } => {
                assert_eq!(code.as_deref(), Some("FORBIDDEN"), "{request:?}: {message}");
            }
            other => panic!("{request:?} answered {other:?}"),
        }
    }
    assert!(
        !server.remote_state().agent_control_policy.enabled(),
        "a refused enablement left agent control off"
    );
    // Reading the settings changes nothing, so it is never FORBIDDEN from a pane.
    if let DaemonResponse::Error { code, .. } = unix_exchange(
        &server,
        DaemonRequest::SupervisorSettings {
            enabled: None,
            supervisor_id: None,
        },
    )
    .await
    {
        assert_ne!(
            code.as_deref(),
            Some("FORBIDDEN"),
            "settings read from a pane"
        );
    }
    let snapshot_reply = unix_exchange(
        &server,
        DaemonRequest::SupervisorSnapshot {
            supervisor_id: None,
        },
    )
    .await;
    #[cfg(feature = "hub")]
    assert!(matches!(
        snapshot_reply,
        DaemonResponse::SupervisorSnapshotOk { .. }
    ));
    #[cfg(not(feature = "hub"))]
    assert!(matches!(
        snapshot_reply,
        DaemonResponse::Error { code: Some(ref code), .. }
            if code == crate::hub_runtime::HUB_FEATURE_NOT_COMPILED
    ));
    // The read-only dispatch status is not an owner decision: never FORBIDDEN from a pane.
    if let DaemonResponse::Error { code, .. } = unix_exchange(&server, dispatch_status()).await {
        assert_ne!(
            code.as_deref(),
            Some("FORBIDDEN"),
            "dispatch status from a pane"
        );
    }
    // Reading the setup status is not an owner decision either.
    if let DaemonResponse::Error { code, .. } = unix_exchange(
        &server,
        setup_request(crate::daemon::protocol::SupervisorSetupAction::Status),
    )
    .await
    {
        assert_ne!(
            code.as_deref(),
            Some("FORBIDDEN"),
            "setup status from a pane"
        );
    }
    // Compatibility: the owner's own shell in a pane keeps the pre-existing lane-goal and
    // legacy lane-pause requests; with no hub here they answer as before, never FORBIDDEN.
    let legacy = [
        DaemonRequest::SupervisorSetPaused {
            lane_key: "ledger".into(),
            paused: true,
            supervisor_id: None,
        },
        DaemonRequest::SupervisorGoal {
            request: crate::daemon::protocol::SupervisorGoalAction::Approve {
                lane_key: "ledger".into(),
            },
            supervisor_id: None,
        },
    ];
    for request in legacy {
        if let DaemonResponse::Error { code, .. } = unix_exchange(&server, request.clone()).await {
            assert_ne!(code.as_deref(), Some("FORBIDDEN"), "{request:?}");
        }
    }
}

/// The vault owner surface is an owner decision: a process running inside a Ferryx pane is
/// refused before the broker is consulted. The parent of this test process is registered as a
/// pane, so the refusal is deterministic and needs no shell or hub.
#[cfg(unix)]
#[tokio::test]
async fn a_vault_owner_request_from_inside_a_worker_pane_is_forbidden() {
    let server = Arc::new(DaemonServer::new());
    let parent = crate::daemon::supervisor_peer::proc_info(std::process::id())
        .expect("own process")
        .ppid;
    server.test_pane_pids.lock().insert(parent);
    let request = DaemonRequest::VaultOwnerV1 {
        op: serde_json::json!({ "method": "audit.verify", "params": {} }),
    };
    assert!(request.is_owner_supervisor_control());
    match unix_exchange(&server, request).await {
        DaemonResponse::Error { code, message, .. } => {
            assert_eq!(code.as_deref(), Some("FORBIDDEN"), "{message}");
            assert!(message.contains("Ferryx pane"), "{message}");
        }
        other => panic!("a vault owner request from a pane answered {other:?}"),
    }
}

/// Outside every pane, the same request reaches the service (no hub here: SUPERVISOR_UNAVAILABLE),
/// and a malformed envelope is INVALID_REQUEST without the hub.
#[cfg(unix)]
#[tokio::test]
async fn a_supervisor_mutation_from_outside_the_panes_reaches_the_service() {
    let server = Arc::new(DaemonServer::new());
    if let DaemonResponse::Error { code, .. } = unix_exchange(&server, dispatch_submit()).await {
        assert_ne!(
            code.as_deref(),
            Some("FORBIDDEN"),
            "a dispatch submit from outside the panes is not gated"
        );
    }
    // The owner's own MCP client outside the panes reaches the service (no hub: 503, or
    // HUB_FEATURE_NOT_COMPILED on thin builds).
    #[cfg(feature = "hub")]
    let expected_uncompiled_or_unavailable = "SUPERVISOR_UNAVAILABLE";
    #[cfg(not(feature = "hub"))]
    let expected_uncompiled_or_unavailable = crate::hub_runtime::HUB_FEATURE_NOT_COMPILED;
    match unix_exchange(&server, mcp_submit()).await {
        DaemonResponse::Error { code, .. } => {
            assert_eq!(code.as_deref(), Some(expected_uncompiled_or_unavailable))
        }
        other => panic!("mcp submit answered {other:?}"),
    }
    match unix_exchange(&server, pause_request()).await {
        DaemonResponse::Error { code, details, .. } => {
            assert_eq!(code.as_deref(), Some(expected_uncompiled_or_unavailable));
            #[cfg(feature = "hub")]
            assert_eq!(details.unwrap()["status"], 503);
            #[cfg(not(feature = "hub"))]
            let _ = details;
        }
        other => panic!("answered {other:?}"),
    }
    let malformed = DaemonRequest::SupervisorRequestV1 {
        envelope: serde_json::json!({"requestId": "peer-2", "action": "pause", "payload": {}, "actor": "x"}),
        cli: true,
        mcp: false,
        supervisor_id: None,
    };
    match unix_exchange(&server, malformed).await {
        #[cfg(feature = "hub")]
        DaemonResponse::Error { code, .. } => assert_eq!(code.as_deref(), Some("INVALID_REQUEST")),
        #[cfg(not(feature = "hub"))]
        DaemonResponse::Error { code, .. } => assert_eq!(
            code.as_deref(),
            Some(crate::hub_runtime::HUB_FEATURE_NOT_COMPILED)
        ),
        other => panic!("answered {other:?}"),
    }
}

/// A connection whose peer process is unknown may not mutate: on unix an in-process duplex
/// (`Unknown`), on Windows a loopback connection that presented the transport token
/// (`TokenAuthenticated`), which a pane process can read as well as the owner.
#[tokio::test]
async fn a_supervisor_mutation_from_an_unidentified_peer_is_forbidden() {
    let server = Arc::new(DaemonServer::new());
    for request in [
        pause_request(),
        dispatch_submit(),
        mcp_submit(),
        setup_run(),
        setup_adopt_all(),
        DaemonRequest::SupervisorHubStart {
            supervisor_id: None,
        },
        DaemonRequest::SupervisorBots {
            request: crate::daemon::protocol::SupervisorBotsAction::Unhost {
                supervisor_id: None,
            },
        },
    ] {
        match data_exchange(&server, request.clone()).await {
            DaemonResponse::Error { code, .. } => {
                assert_eq!(code.as_deref(), Some("FORBIDDEN"), "{request:?}")
            }
            other => panic!("{request:?} answered {other:?}"),
        }
    }
}

/// Windows peer identification on a real loopback connection (supervisor_peer_win): the test
/// process itself (the desktop app's position) may change the supervisor; a process started
/// inside a pane the way panes are started is refused, by its parent chain and, with the pane
/// pids withheld, by the pane job alone.
#[cfg(windows)]
#[tokio::test]
async fn windows_loopback_peers_are_told_apart_by_their_owning_process() {
    use crate::daemon::supervisor_peer::{PaneSet, PeerOrigin};
    use crate::daemon::supervisor_peer_win::{classify, sys};

    let server = Arc::new(DaemonServer::new());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let identify_accepted = |stream: &tokio::net::TcpStream| {
        let (peer, local) = (stream.peer_addr().unwrap(), stream.local_addr().unwrap());
        sys::identify(peer, local)
    };

    // (a) The test process connects: its own pid owns the connection and it is not refused.
    let (own_client, accepted) = tokio::join!(
        tokio::net::TcpStream::connect(("127.0.0.1", port)),
        listener.accept()
    );
    let _own_client = own_client.unwrap();
    let own_stream = accepted.unwrap().0;
    let own = identify_accepted(&own_stream);
    assert!(
        matches!(own, PeerOrigin::Process(p) if p.pid == std::process::id()),
        "the test process owns its connection: {own:?}"
    );
    assert_eq!(
        server.supervisor_peer_refusal(own).await,
        None,
        "the desktop app's position is allowed"
    );
    if let DaemonResponse::Error { code, message, .. } = peer_exchange(&server, own).await {
        assert_ne!(code.as_deref(), Some("FORBIDDEN"), "{message}");
    }

    // (b) A process inside a pane connects.
    let root = tempfile::tempdir().unwrap();
    let mut command = portable_pty::CommandBuilder::new(
        std::env::var_os("ComSpec").unwrap_or_else(|| "cmd.exe".into()),
    );
    let script =
        format!("$c=[Net.Sockets.TcpClient]::new('127.0.0.1',{port}); Start-Sleep -Seconds 120");
    command.args([
        "/D",
        "/C",
        "powershell",
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        &script,
    ]);
    let (pane_id, _pump) = server
        .terminal_service
        .spawn_resolved_with_id(
            uuid::Uuid::new_v4().to_string(),
            command,
            80,
            24,
            crate::terminal::pty::ResolvedSpawnContext {
                root: root.path().to_owned(),
                cwd: root.path().to_owned(),
                managed_workspace_id: None,
            },
        )
        .expect("spawn a pane");
    let pane_pid = server
        .terminal_service
        .get_session(&pane_id)
        .unwrap()
        .pid()
        .expect("pane pid");
    // A pane as the daemon records every pane it spawns; its vault is on (no vault-off mark).
    record_windows_pane(&server, &pane_id, root.path());
    let mut guard = PaneGuard {
        pids: vec![pane_pid],
    };
    let pane_stream = tokio::time::timeout(std::time::Duration::from_secs(90), listener.accept())
        .await
        .expect("the pane process connected")
        .unwrap()
        .0;
    let pane_origin = identify_accepted(&pane_stream);
    let PeerOrigin::Process(pane_peer) = pane_origin else {
        panic!("the pane connection's owner was not resolved: {pane_origin:?}");
    };
    guard.pids.push(pane_peer.pid);
    assert_ne!(pane_peer.pid, std::process::id());
    assert_ne!(
        pane_peer.pid, pane_pid,
        "the connecting process is a descendant of the pane child"
    );

    let refusal = server.supervisor_peer_refusal(pane_origin).await;
    assert!(
        refusal
            .as_deref()
            .is_some_and(|why| why.contains("Ferryx pane")),
        "{refusal:?}"
    );
    // The agent of an ordinary, vault-on pane is that pane's own process for the vault and the
    // pane gates: never held to what a vault-off pane may do.
    assert_eq!(
        windows_standing(&server, pane_origin).await,
        ferryx_vault::peer_gate::PeerStanding::Open
    );
    match peer_exchange(&server, pane_origin).await {
        DaemonResponse::Error { code, .. } => assert_eq!(code.as_deref(), Some("FORBIDDEN")),
        other => panic!("a pane process changed the supervisor: {other:?}"),
    }
    // The pane job alone refuses it, as for a pane descendant whose parent chain is gone.
    let job_only = tokio::task::spawn_blocking(move || {
        let table = sys::SystemWinProcs::snapshot().expect("process snapshot");
        classify(pane_origin, &PaneSet::default(), &table)
    })
    .await
    .unwrap();
    assert!(
        job_only
            .as_deref()
            .is_some_and(|why| why.contains("pane job")),
        "{job_only:?}"
    );

    drop(guard);
    let _ = server.terminal_service.close_session(&pane_id).await;
}

/// Every pane joins a pane job even when the daemon itself runs inside a job, as it does under
/// most launchers (every pane child inherits that job). One job shared by all panes took only the
/// first pane and then refused every supervisor change.
#[cfg(windows)]
#[tokio::test]
async fn windows_every_pane_joins_a_pane_job_when_the_daemon_runs_in_a_job() {
    use crate::daemon::supervisor_peer::{PeerProcess, ProcTable};
    use crate::daemon::supervisor_peer_win::{sys, WinProcTable};
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    // Run this test process inside a job, as a launcher would, unless it already is in one.
    let mut in_job = 0;
    // SAFETY: the current-process pseudo handle and a null job (meaning any job) are valid
    // arguments; `in_job` is a valid out pointer.
    assert_ne!(
        unsafe { IsProcessInJob(GetCurrentProcess(), std::ptr::null_mut(), &mut in_job) },
        0
    );
    if in_job == 0 {
        // SAFETY: null attributes and name create an unnamed job; null on failure.
        let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        assert!(!job.is_null(), "create a job");
        // SAFETY: `job` is a fresh, valid job handle owned by nobody else.
        let job = unsafe { OwnedHandle::from_raw_handle(job) };
        // SAFETY: both handles are valid for the call. The process stays in the job after the
        // handle closes.
        assert_ne!(
            unsafe { AssignProcessToJobObject(job.as_raw_handle(), GetCurrentProcess()) },
            0
        );
    }

    let server = Arc::new(DaemonServer::new());
    let root = tempfile::tempdir().unwrap();
    let mut guard = PaneGuard { pids: Vec::new() };
    let mut panes = Vec::new();
    for _ in 0..2 {
        let mut command = portable_pty::CommandBuilder::new(
            std::env::var_os("ComSpec").unwrap_or_else(|| "cmd.exe".into()),
        );
        command.args(["/D", "/C", "ping", "-n", "60", "127.0.0.1"]);
        let (pane_id, pump) = server
            .terminal_service
            .spawn_resolved_with_id(
                uuid::Uuid::new_v4().to_string(),
                command,
                80,
                24,
                crate::terminal::pty::ResolvedSpawnContext {
                    root: root.path().to_owned(),
                    cwd: root.path().to_owned(),
                    managed_workspace_id: None,
                },
            )
            .expect("spawn a pane");
        let pid = server
            .terminal_service
            .get_session(&pane_id)
            .unwrap()
            .pid()
            .expect("pane pid");
        guard.pids.push(pid);
        panes.push((pane_id, pid, pump));
    }

    let pids: Vec<u32> = panes.iter().map(|(_, pid, _)| *pid).collect();
    let verdicts = tokio::task::spawn_blocking(move || {
        let table = sys::SystemWinProcs::snapshot().expect("process snapshot");
        pids.iter()
            .map(|&pid| {
                let start = table.info(pid).expect("pane process info").start;
                table.in_pane_job(PeerProcess { pid, start })
            })
            .collect::<Vec<_>>()
    })
    .await
    .unwrap();
    assert_eq!(
        verdicts,
        vec![Ok(true), Ok(true)],
        "every pane is in a pane job"
    );

    drop(guard);
    for (pane_id, _, _) in &panes {
        let _ = server.terminal_service.close_session(pane_id).await;
    }
}

/// Kills the pane's process trees when the loopback test ends, on success or on a failed
/// assertion, so nothing it started outlives it.
#[cfg(windows)]
struct PaneGuard {
    pids: Vec<u32>,
}

/// Records `pane_id` the way the daemon records every pane it spawns.
#[cfg(windows)]
fn record_windows_pane(server: &Arc<DaemonServer>, pane_id: &str, cwd: &std::path::Path) {
    use crate::daemon::session_service::{SpawnRequestFingerprint, StoredSessionMeta};
    server.session_service.session_metadata.write().insert(
        pane_id.to_owned(),
        StoredSessionMeta {
            created_at_unix_ms: None,
            launch_profile: None,
            pane_name: None,
            lineage: None,
            spawned_agent: None,
            client_request_id: pane_id.to_owned(),
            machine_session: None,
            workspace_id: "windows-peers".into(),
            worktree: None,
            cwd: cwd.to_path_buf(),
            provider_claim: None,
            spawn_fingerprint: SpawnRequestFingerprint {
                workspace_id: "windows-peers".into(),
                worktree: None,
                cwd: None,
                cols: 80,
                rows: 24,
                shell: None,
                provider_claim: None,
                startup: None,
                requested_session_id: None,
            },
            continuity_not_saved: false,
        },
    );
}

/// Where `origin` stands for the vault and the pane gates of `server`.
#[cfg(windows)]
async fn windows_standing(
    server: &Arc<DaemonServer>,
    origin: crate::daemon::supervisor_peer::PeerOrigin,
) -> ferryx_vault::peer_gate::PeerStanding {
    let gate = crate::daemon::vault_gate::DaemonVaultGate {
        terminal_service: Arc::clone(&server.terminal_service),
        session_metadata: Arc::clone(&server.session_service.session_metadata),
        launch_profiles: crate::daemon::launch_profiles::LaunchProfileStore::beside(
            &server.remote_sessions_path,
        ),
        barred_spawns: server.vault.barred_spawns(),
    };
    tokio::task::spawn_blocking(move || gate.standing(origin, None))
        .await
        .unwrap()
}

/// A recorded pane that runs `powershell` and, through a `cmd` that exits at once, leaves a
/// process behind that connects to `port`: a pane's descendant whose parent chain is gone.
/// Returns the pane, its child's pid and the accepted connection.
#[cfg(windows)]
async fn windows_pane_with_leaver(
    server: &Arc<DaemonServer>,
    root: &std::path::Path,
    listener: &tokio::net::TcpListener,
) -> (String, u32, tokio::net::TcpStream) {
    use base64::Engine as _;
    let port = listener.local_addr().unwrap().port();
    let connect =
        format!("$c=[Net.Sockets.TcpClient]::new('127.0.0.1',{port}); Start-Sleep -Seconds 120");
    let utf16: Vec<u8> = connect.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let encoded = base64::engine::general_purpose::STANDARD.encode(utf16);
    let script = format!(
        "Start-Process -NoNewWindow -FilePath cmd.exe -ArgumentList '/D','/C','start','/B','powershell','-NoProfile','-NonInteractive','-EncodedCommand','{encoded}'; Start-Sleep -Seconds 120"
    );
    let mut command = portable_pty::CommandBuilder::new("powershell");
    command.args(["-NoProfile", "-NonInteractive", "-Command", &script]);
    let (pane_id, _pump) = server
        .terminal_service
        .spawn_resolved_with_id(
            uuid::Uuid::new_v4().to_string(),
            command,
            80,
            24,
            crate::terminal::pty::ResolvedSpawnContext {
                root: root.to_owned(),
                cwd: root.to_owned(),
                managed_workspace_id: None,
            },
        )
        .expect("spawn a pane");
    record_windows_pane(server, &pane_id, root);
    let pane_pid = server
        .terminal_service
        .get_session(&pane_id)
        .unwrap()
        .pid()
        .expect("pane pid");
    let stream = tokio::time::timeout(std::time::Duration::from_secs(90), listener.accept())
        .await
        .expect("the leaver connected")
        .unwrap()
        .0;
    (pane_id, pane_pid, stream)
}

/// A process that left its pane (its parent chain is gone, it stays in the pane's job) is held
/// to what a vault-off pane may do only when that pane's vault is off: the leaver of a vault-on
/// pane is merely unverified (the owner is asked), the leaver of a vault-off pane is barred, and
/// both are refused a supervisor change with FORBIDDEN, as every pane process is.
#[cfg(windows)]
#[tokio::test]
async fn windows_pane_leavers_are_barred_only_when_their_pane_is_vault_off() {
    use crate::daemon::supervisor_peer::PeerOrigin;
    use crate::daemon::supervisor_peer_win::sys;
    use ferryx_vault::peer_gate::PeerStanding;

    let server = Arc::new(DaemonServer::new());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut guard = PaneGuard { pids: Vec::new() };
    let mut leavers = Vec::new();
    for vault_off in [false, true] {
        let (pane_id, pane_pid, stream) =
            windows_pane_with_leaver(&server, root.path(), &listener).await;
        guard.pids.push(pane_pid);
        if vault_off {
            crate::daemon::launch_profiles::LaunchProfileStore::beside(
                &server.remote_sessions_path,
            )
            .bar(&pane_id, pane_pid)
            .unwrap();
        }
        let origin = sys::identify(stream.peer_addr().unwrap(), stream.local_addr().unwrap());
        let PeerOrigin::Process(peer) = origin else {
            panic!("the leaver's connection owner was not resolved: {origin:?}");
        };
        guard.pids.push(peer.pid);
        let table = tokio::task::spawn_blocking(|| sys::SystemWinProcs::snapshot().unwrap())
            .await
            .unwrap();
        assert_eq!(
            table.pane_job_of(peer),
            Ok(sys::JobMembership::Pane(pane_pid)),
            "the leaver stays in its pane's job"
        );
        leavers.push((pane_id, stream, origin, vault_off));
    }
    for (_, _, origin, vault_off) in &leavers {
        let expected = if *vault_off {
            PeerStanding::Barred
        } else {
            PeerStanding::Detached
        };
        assert_eq!(windows_standing(&server, *origin).await, expected);
        match peer_exchange(&server, *origin).await {
            DaemonResponse::Error { code, message, .. } => {
                assert_eq!(code.as_deref(), Some("FORBIDDEN"), "{message}")
            }
            other => panic!("a pane leaver changed the supervisor: {other:?}"),
        }
    }
    drop(guard);
    for (pane_id, ..) in leavers {
        let _ = server.terminal_service.close_session(&pane_id).await;
    }
}

#[cfg(windows)]
impl Drop for PaneGuard {
    fn drop(&mut self) {
        for pid in self.pids.iter().rev() {
            let _ = std::process::Command::new("taskkill")
                .args(["/F", "/T", "/PID", &pid.to_string()])
                .output();
        }
    }
}

/// One owner-gated request served as from a connection whose peer is `origin`.
#[cfg(windows)]
async fn peer_exchange(
    server: &Arc<DaemonServer>,
    origin: crate::daemon::supervisor_peer::PeerOrigin,
) -> DaemonResponse {
    let (client, server_side) = tokio::io::duplex(64 * 1024);
    let handler = Arc::clone(server);
    let serving =
        tokio::spawn(async move { handler.handle_client_with_origin(server_side, origin).await });
    let (read_half, mut write_half) = tokio::io::split(client);
    let request = DaemonRequest::SupervisorGlobalPause {
        paused: false,
        supervisor_id: None,
    };
    write_half
        .write_all(request_line(server, &request).as_bytes())
        .await
        .unwrap();
    let mut line = String::new();
    BufReader::new(read_half)
        .read_line(&mut line)
        .await
        .unwrap();
    drop(write_half);
    serving.abort();
    serde_json::from_str(line.trim()).unwrap()
}

#[cfg(all(unix, feature = "hub"))]
#[tokio::test]
async fn daemon_advertises_supervisor_bots_v1_and_refuses_foreign_bot_with_holder_details() {
    let _guard = crate::hub_runtime::HOSTED_TEST_LOCK.lock().await;
    let work = ferryx_hub::supervisor_home::SupervisorId::parse("work").unwrap();
    let ops = ferryx_hub::supervisor_home::SupervisorId::parse("ops").unwrap();
    let prev = crate::hub_runtime::set_hosted_state_for_test(Some(
        crate::hub_runtime::HostedBot::Bot(work),
    ));
    crate::hub_runtime::HOLDER_LOOKUP.cache_holder_for_test(
        &ops,
        Some(crate::remote::protocol::SupervisorBotHolder {
            machine_id: "mach-ops".into(),
            label: Some("Ops Host".into()),
            fence: 9,
            expires_in_secs: 60,
        }),
    );

    let server = Arc::new(DaemonServer::new());
    match unix_exchange(&server, DaemonRequest::GetCapabilities).await {
        DaemonResponse::CapabilitiesOk { capabilities } => {
            assert!(
                capabilities
                    .iter()
                    .any(|c| c == ferryx_agent_control_proto::fence::SUPERVISOR_BOTS_CAPABILITY),
                "capabilities must advertise supervisorBotsV1: {capabilities:?}"
            );
        }
        other => panic!("unexpected capabilities response: {other:?}"),
    }

    // Foreign bot on Supervisor* and LaneLifecycle is refused 409 SUPERVISOR_NOT_HOSTED with
    // preserved holder details.
    for req in [
        DaemonRequest::SupervisorSnapshot {
            supervisor_id: Some("ops".into()),
        },
        DaemonRequest::LaneLifecycle {
            operation: "read".into(),
            body: serde_json::json!({}),
            supervisor_id: Some("ops".into()),
        },
        DaemonRequest::SupervisorActionUndo {
            id: 1,
            supervisor_id: Some("ops".into()),
        },
        DaemonRequest::SupervisorChatToken {
            sha256: Some("ab".into()),
            supervisor_id: Some("ops".into()),
        },
        DaemonRequest::SupervisorChatV1 {
            op: ferryx_hub::supervisor_chat::ops::ChatOp::PutMemory {
                input: ferryx_hub::supervisor_chat::ops::PutMemoryInput {
                    memory_id: None,
                    scope: ferryx_hub::sync::MemoryScope::AllProjects,
                    project_binding: None,
                    thread_id: None,
                    content: "fact".into(),
                    edited_by_user: true,
                },
            },
            supervisor_id: Some("ops".into()),
        },
        DaemonRequest::SupervisorChatV1 {
            op: ferryx_hub::supervisor_chat::ops::ChatOp::QueryMemories {
                query: ferryx_hub::sync::MemoryQuery::default(),
            },
            supervisor_id: Some("ops".into()),
        },
        // A recovery card answer reaches the hub, not a pane.
        DaemonRequest::AgentControl {
            host_id: None,
            request: ferryx_agent_control_proto::AgentControlOp::Answer {
                session_id: "s1".into(),
                prompt_id: format!("{}1", ferryx_hub::supervisor::recovery::CARD_PREFIX),
                screen_revision: "r".into(),
                answer: Default::default(),
                request_id: None,
            },
            supervisor_fence: None,
            supervisor_account: None,
            supervisor_id: Some("ops".into()),
        },
    ] {
        let sent = format!("{req:?}");
        match unix_exchange(&server, req).await {
            DaemonResponse::Error { code, details, .. } => {
                assert_eq!(
                    code.as_deref(),
                    Some(crate::hub_runtime::SUPERVISOR_NOT_HOSTED),
                    "{sent}"
                );
                let details = details.unwrap_or_else(|| panic!("holder details lost: {sent}"));
                assert_eq!(details["status"], 409, "{sent}");
                assert_eq!(details["holderMachineId"], "mach-ops", "{sent}");
                assert_eq!(details["holderLabel"], "Ops Host", "{sent}");
            }
            other => panic!("expected SUPERVISOR_NOT_HOSTED for {sent}, got {other:?}"),
        }
    }

    // Explicit "default" when hosting "work" is also refused with SUPERVISOR_NOT_HOSTED.
    match unix_exchange(
        &server,
        DaemonRequest::SupervisorSnapshot {
            supervisor_id: Some("default".into()),
        },
    )
    .await
    {
        DaemonResponse::Error { code, .. } => {
            assert_eq!(
                code.as_deref(),
                Some(crate::hub_runtime::SUPERVISOR_NOT_HOSTED)
            );
        }
        other => panic!("expected SUPERVISOR_NOT_HOSTED for explicit default, got {other:?}"),
    }

    // Omitted supervisorId on local daemon targets the hosted bot ("work") and succeeds.
    let snapshot_reply = unix_exchange(
        &server,
        DaemonRequest::SupervisorSnapshot {
            supervisor_id: None,
        },
    )
    .await;
    #[cfg(feature = "hub")]
    assert!(matches!(
        snapshot_reply,
        DaemonResponse::SupervisorSnapshotOk { .. }
    ));
    #[cfg(not(feature = "hub"))]
    assert!(matches!(
        snapshot_reply,
        DaemonResponse::Error { code: Some(ref code), .. }
            if code == crate::hub_runtime::HUB_FEATURE_NOT_COMPILED
    ));

    // The owner's own pane operation naming a bot held elsewhere belongs to that bot's machine.
    let pane = |fence: Option<u64>| DaemonRequest::AgentControl {
        host_id: None,
        request: ferryx_agent_control_proto::AgentControlOp::List,
        supervisor_fence: fence,
        supervisor_account: fence.map(|_| "user-1".into()),
        supervisor_id: Some("ops".into()),
    };
    assert!(matches!(
        unix_exchange(&server, pane(None)).await,
        DaemonResponse::Error { code: Some(code), .. }
            if code == crate::hub_runtime::SUPERVISOR_NOT_HOSTED
    ));

    // A fenced one keeps the per-pane meaning and is NOT blocked by the hosted-bot check.
    match unix_exchange(&server, pane(Some(1))).await {
        DaemonResponse::Error { code, .. } => {
            assert_ne!(
                code.as_deref(),
                Some(crate::hub_runtime::SUPERVISOR_NOT_HOSTED)
            );
        }
        _ => {}
    }

    crate::hub_runtime::HOLDER_LOOKUP.cache_holder_for_test(&ops, None);
    crate::hub_runtime::set_hosted_state_for_test(prev);
}

#[cfg(all(unix, feature = "hub"))]
#[tokio::test]
async fn a_request_that_loses_its_bot_is_answered_not_hosted_on_the_wire() {
    let _guard = crate::hub_runtime::HOSTED_TEST_LOCK.lock().await;
    let bot = |id| {
        crate::hub_runtime::HostedBot::Bot(
            ferryx_hub::supervisor_home::SupervisorId::parse(id).unwrap(),
        )
    };
    let prev = crate::hub_runtime::set_hosted_state_for_test(Some(bot("work")));
    let server = Arc::new(DaemonServer::new());
    crate::hub_runtime::switch_at("admitted", bot("ops"));

    let reply = unix_exchange(
        &server,
        DaemonRequest::SupervisorSetup {
            request: crate::daemon::protocol::SupervisorSetupAction::Status,
            supervisor_id: Some("work".into()),
        },
    )
    .await;

    match reply {
        DaemonResponse::Error { code, .. } => assert_eq!(
            code.as_deref(),
            Some(crate::hub_runtime::SUPERVISOR_NOT_HOSTED)
        ),
        other => panic!("expected SUPERVISOR_NOT_HOSTED, got {other:?}"),
    }
    crate::hub_runtime::set_hosted_state_for_test(prev);
}

#[test]
fn a_daemon_request_refuses_an_explicit_null_supervisor_id() {
    let mut wire = serde_json::to_value(DaemonRequest::SupervisorSnapshot {
        supervisor_id: Some("work".into()),
    })
    .unwrap();
    wire["supervisorId"] = serde_json::Value::Null;

    assert!(serde_json::from_value::<DaemonRequest>(wire).is_err());
}

#[cfg(all(unix, feature = "hub"))]
#[tokio::test]
async fn a_snapshot_or_panel_that_loses_its_bot_is_refused_on_the_wire() {
    use crate::daemon::protocol::SupervisorReadAction;
    let _guard = crate::hub_runtime::HOSTED_TEST_LOCK.lock().await;
    let bot = |id| {
        crate::hub_runtime::HostedBot::Bot(
            ferryx_hub::supervisor_home::SupervisorId::parse(id).unwrap(),
        )
    };
    let prev = crate::hub_runtime::set_hosted_state_for_test(Some(bot("work")));
    let server = Arc::new(DaemonServer::new());
    let work = || Some("work".to_owned());

    for request in [
        DaemonRequest::SupervisorSnapshot {
            supervisor_id: work(),
        },
        DaemonRequest::SupervisorReadV1 {
            request: SupervisorReadAction::Snapshot,
            supervisor_id: work(),
        },
        DaemonRequest::SupervisorReadV1 {
            request: SupervisorReadAction::Panel,
            supervisor_id: work(),
        },
    ] {
        let sent = format!("{request:?}");
        crate::hub_runtime::set_hosted_state_for_test(Some(bot("work")));
        crate::hub_runtime::switch_at("admitted", bot("ops"));
        match unix_exchange(&server, request).await {
            DaemonResponse::Error { code, .. } => assert_eq!(
                code.as_deref(),
                Some(crate::hub_runtime::SUPERVISOR_NOT_HOSTED),
                "{sent}"
            ),
            other => panic!("expected SUPERVISOR_NOT_HOSTED for {sent}, got {other:?}"),
        }
    }
    crate::hub_runtime::set_hosted_state_for_test(prev);
}

/// The supervisor panel is the deepest read. Polled in one piece on top of the connection loop it
/// overflowed the 2 MB stack of a runtime thread, which ends the daemon and every session in it.
/// The read alone fits half of that.
#[cfg(feature = "hub")]
#[test]
fn the_deepest_supervisor_read_fits_a_small_stack() {
    use crate::daemon::protocol::SupervisorReadAction;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let server = runtime.block_on(async { Arc::new(DaemonServer::new()) });
    std::thread::Builder::new()
        .stack_size(1024 * 1024)
        .spawn(move || {
            // The task is polled by the runtime on this thread, as the connection loop's is.
            let read = crate::hub_runtime::supervisor_read_apart(
                server.remote_state(),
                SupervisorReadAction::Panel,
            );
            let panel = runtime.block_on(read).expect("the panel answers");
            assert!(panel.is_object(), "{panel}");
        })
        .unwrap()
        .join()
        .unwrap();
}

/// One request served as from a connection whose peer is `origin`, through the real dispatch.
#[cfg(unix)]
async fn origin_exchange(
    server: &Arc<DaemonServer>,
    origin: crate::daemon::supervisor_peer::PeerOrigin,
    request: &DaemonRequest,
) -> DaemonResponse {
    let (client, server_side) = tokio::io::duplex(64 * 1024);
    let handler = Arc::clone(server);
    let serving =
        tokio::spawn(async move { handler.handle_client_with_origin(server_side, origin).await });
    let (read_half, mut write_half) = tokio::io::split(client);
    write_half
        .write_all(request_line(server, request).as_bytes())
        .await
        .unwrap();
    let mut line = String::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(60),
        BufReader::new(read_half).read_line(&mut line),
    )
    .await
    .expect("bounded reply")
    .unwrap();
    drop(write_half);
    serving.abort();
    serde_json::from_str(line.trim()).unwrap()
}

/// B2-1: a role pane (here the supervisor's) is started only by this daemon's own process, where
/// the hub runs, never by a process that names the role in its request: the same spawn, without
/// any of the hub's variables, is refused ROLE_PANE_HUB_ONLY from another process and admitted
/// from this one. Before the fix a role named in the request made it the hub's own launch.
#[cfg(unix)]
#[tokio::test]
async fn only_this_daemons_own_process_starts_a_role_pane() {
    use std::os::unix::fs::PermissionsExt as _;
    let root = tempfile::tempdir().unwrap();
    let (config, auth) = (root.path().join("config"), root.path().join("auth"));
    let server = tokio::task::spawn_blocking(move || {
        Arc::new(DaemonServer::new_with_paths(Some(config), Some(auth)))
    })
    .await
    .unwrap();
    let repo = root.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let _ = std::process::Command::new("git")
        .arg("init")
        .current_dir(&repo)
        .output();
    server
        .handle_register_workspace("roles", repo.to_str().unwrap())
        .unwrap();
    let agent = root.path().join("claude");
    std::fs::write(&agent, "#!/bin/sh\nexec cat\n").unwrap();
    std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();
    let spawn = |request_id: &str| DaemonRequest::AgentControl {
        request: ferryx_agent_control_proto::AgentControlOp::Spawn {
            agent: "claude".into(),
            cwd: repo.to_string_lossy().into_owned(),
            workspace_id: Some("roles".into()),
            parent_session_id: None,
            name: None,
            prompt: None,
            command: Some(agent.to_string_lossy().into_owned()),
            args: Vec::new(),
            profile: Some(ferryx_agent_control_proto::LaunchProfile {
                role: ferryx_agent_control_proto::LaunchRole::Supervisor,
                instructions_file: None,
                mcp_servers: Vec::new(),
                permission: None,
                env: Default::default(),
                hub_env: Default::default(),
                vault: false,
            }),
            request_id: request_id.into(),
        },
        host_id: None,
        supervisor_fence: None,
        supervisor_account: None,
        supervisor_id: None,
    };

    let mut other = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap();
    let other_origin = crate::daemon::supervisor_peer::identify(Some(other.id()));
    let outside = origin_exchange(&server, other_origin, &spawn("role-outside")).await;
    let _ = other.kill();
    let _ = other.wait();
    assert!(
        format!("{outside:?}").contains(crate::daemon::role_panes::ROLE_PANE_HUB_ONLY),
        "another process named the supervisor role: {outside:?}"
    );

    let own_origin = crate::daemon::supervisor_peer::identify(Some(std::process::id()));
    let own = origin_exchange(&server, own_origin, &spawn("role-own")).await;
    assert!(
        matches!(own, DaemonResponse::AgentControlOk { .. }),
        "this daemon's own process: {own:?}"
    );
    for session in server.terminal_service.list_sessions() {
        let _ = server.terminal_service.close_session(&session).await;
    }
}

#[cfg(unix)]
const HOLD_HANDOVER_CHILD_ROOT: &str = "FERRYX_HOLD_HANDOVER_CHILD_ROOT";
#[cfg(unix)]
const DROP_REPLY_HOLD_CHILD_ROOT: &str = "FERRYX_DROP_REPLY_HOLD_CHILD_ROOT";

#[cfg(unix)]
async fn poll_fd_readable(fd: std::os::unix::io::RawFd, timeout: std::time::Duration) -> bool {
    tokio::task::spawn_blocking(move || {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return false;
            }
            let timeout_ms = remaining.as_millis().min(libc::c_int::MAX as u128) as libc::c_int;
            let mut pending = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let ready = unsafe { libc::poll(&mut pending, 1, timeout_ms) };
            if ready > 0 {
                return (pending.revents & libc::POLLIN) != 0;
            }
            if ready < 0
                && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted
            {
                return false;
            }
        }
    })
    .await
    .expect("poll fd readability")
}

#[cfg(unix)]
async fn wait_hub_contains(
    seen: &mut Vec<u8>,
    rx: &mut tokio::sync::broadcast::Receiver<crate::terminal::output_hub::OutputChunk>,
    marker: &str,
    timeout: std::time::Duration,
) -> bool {
    if String::from_utf8_lossy(seen).contains(marker) {
        return true;
    }
    tokio::time::timeout(timeout, async {
        loop {
            match rx.recv().await {
                Ok(chunk) => {
                    seen.extend_from_slice(&chunk.bytes);
                    if String::from_utf8_lossy(seen).contains(marker) {
                        return true;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return false,
            }
        }
    })
    .await
    .unwrap_or(false)
}

#[cfg(unix)]
async fn run_serve_loop_handover_hold_scenario(
    root: PathBuf,
    fault: Option<crate::daemon::handover::CommitFault>,
) {
    use std::os::unix::fs::PermissionsExt;

    let runtime_dir = get_runtime_dir();
    assert_eq!(runtime_dir, root.join("runtime"));
    std::fs::create_dir_all(&runtime_dir).unwrap();
    std::fs::set_permissions(&runtime_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::create_dir_all(root.join("data")).unwrap();

    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let repo_dir = repo.to_string_lossy().into_owned();

    let pred = Arc::new(DaemonServer::new_with_paths(
        Some(root.join("config")),
        Some(root.join("auth")),
    ));
    pred.handle_register_workspace("ws-hold", &repo_dir)
        .expect("register ws-hold");
    pred.handover_manager.set_retirement_action(|| {});
    let (pred_ready_tx, pred_ready_rx) = tokio::sync::oneshot::channel();
    let pred_task = tokio::spawn(
        Arc::clone(&pred).run_server_with_handover_and_readiness(None, Some(pred_ready_tx)),
    );
    if tokio::time::timeout(std::time::Duration::from_secs(30), pred_ready_rx)
        .await
        .expect("predecessor readiness timed out")
        .is_err()
    {
        let outcome = pred_task.await;
        panic!("predecessor ended before readiness: {outcome:?}");
    }

    let spawn_resp = data_exchange(
        &pred,
        DaemonRequest::Spawn {
            client_request_id: "hold-spawn".into(),
            workspace_id: "ws-hold".into(),
            worktree: None,
            cwd: Some(repo_dir),
            cols: 80,
            rows: 24,
            shell: Some("/bin/sh".into()),
            startup: None,
            local_split: None,
            session_id: None,
        },
    )
    .await;
    let session_id = match spawn_resp {
        DaemonResponse::SpawnOk { session_id, .. } => session_id,
        other => panic!("Spawn failed: {other:?}"),
    };

    // Turn off tty echo before starting `cat` so each line written during/after the hold is
    // printed exactly once by the child, never doubled by the tty line discipline.
    let (mut pred_seen, mut pred_rx) = pred
        .terminal_service
        .output_hub()
        .observe_for_test(&session_id)
        .expect("predecessor hub has session");
    pred.terminal_service
        .pty_manager()
        .write_input(
            &session_id,
            b"stty -echo; printf 'HANDOVER_%s\\n' 'READY'; exec cat\n",
        )
        .expect("start no-echo cat");
    assert!(
        wait_hub_contains(
            &mut pred_seen,
            &mut pred_rx,
            "HANDOVER_READY",
            std::time::Duration::from_secs(15),
        )
        .await,
        "child never announced HANDOVER_READY: {}",
        String::from_utf8_lossy(&pred_seen)
    );

    let legacy_socket_path = match data_exchange(&pred, DaemonRequest::PrepareHandover).await {
        DaemonResponse::PrepareHandoverOk {
            legacy_socket_path, ..
        } => PathBuf::from(legacy_socket_path),
        other => panic!("PrepareHandover failed: {other:?}"),
    };

    // Hold CommitHandover inside `wait_in_flight_drained` right after the successor has adopted
    // the transferred PTYs and asked to commit, so we can print during the real pre-commit hold.
    let hold_commit = pred
        .handover_manager
        .retain_request_for("hold-test", Arc::clone(&pred.terminal_service))
        .expect("retain commit hold");
    let (committing_tx, committing_rx) = std::sync::mpsc::channel();
    pred.handover_manager.notify_when_committing(committing_tx);
    pred.handover_manager.inject_commit_fault(fault);

    let succ = Arc::new(DaemonServer::new_with_paths(
        Some(root.join("config")),
        Some(root.join("auth")),
    ));
    let (succ_ready_tx, succ_ready_rx) = tokio::sync::oneshot::channel();
    let succ_task = tokio::spawn(
        Arc::clone(&succ)
            .run_server_with_handover_and_readiness(Some(legacy_socket_path), Some(succ_ready_tx)),
    );

    tokio::task::spawn_blocking(move || {
        committing_rx.recv_timeout(std::time::Duration::from_secs(30))
    })
    .await
    .expect("wait for committing hook")
    .expect("predecessor never entered Committing");

    let adopted = succ
        .terminal_service
        .pty_manager()
        .get_session(&session_id)
        .expect("successor must have adopted the session before CommitHandover");
    assert!(
        adopted.is_pause_requested(),
        "serve_loop must adopt transferred sessions with the reader held"
    );
    let parked = {
        let adopted = Arc::clone(&adopted);
        tokio::task::spawn_blocking(move || {
            adopted.await_reader_parked(std::time::Duration::from_secs(10))
        })
        .await
        .expect("wait for adopted reader to park")
    };
    assert!(parked, "adopted reader must be parked during the hold");

    succ.terminal_service
        .pty_manager()
        .write_input(&session_id, b"DURING_HOLD_ONCE\n")
        .expect("write during hold");
    let master_fd = adopted.raw_master_fd().expect("adopted master fd");
    assert!(
        poll_fd_readable(master_fd, std::time::Duration::from_secs(10)).await,
        "output printed during the hold must be readable on the master"
    );
    assert!(
        adopted.is_reader_paused(),
        "adopted reader must remain parked while output waits before commit"
    );

    let (mut succ_seen, mut succ_rx) = succ
        .terminal_service
        .output_hub()
        .observe_for_test(&session_id)
        .expect("successor hub has adopted session");
    assert!(
        !String::from_utf8_lossy(&succ_seen).contains("DURING_HOLD_ONCE"),
        "successor must not publish output before commit: {}",
        String::from_utf8_lossy(&succ_seen)
    );

    // Release the in-flight guard so CommitHandover finishes immediately.
    drop(hold_commit);
    if tokio::time::timeout(std::time::Duration::from_secs(30), succ_ready_rx)
        .await
        .expect("successor readiness timed out")
        .is_err()
    {
        let outcome = succ_task.await;
        panic!("successor ended before readiness: {outcome:?}");
    }

    assert!(
        wait_hub_contains(
            &mut succ_seen,
            &mut succ_rx,
            "DURING_HOLD_ONCE",
            std::time::Duration::from_secs(15),
        )
        .await,
        "successor must resume paused readers after commit and deliver held output: {}",
        String::from_utf8_lossy(&succ_seen)
    );

    succ.terminal_service
        .pty_manager()
        .write_input(&session_id, b"AFTER_COMMIT_OK\n")
        .expect("write after commit");
    assert!(
        wait_hub_contains(
            &mut succ_seen,
            &mut succ_rx,
            "AFTER_COMMIT_OK",
            std::time::Duration::from_secs(15),
        )
        .await,
        "terminals must continue producing output after commit: {}",
        String::from_utf8_lossy(&succ_seen)
    );

    let (final_history, _) = succ
        .terminal_service
        .output_hub()
        .observe_for_test(&session_id)
        .expect("successor hub retains session");
    let final_text = String::from_utf8_lossy(&final_history);
    assert_eq!(
        final_text.matches("DURING_HOLD_ONCE").count(),
        1,
        "held output must be delivered exactly once after commit: {final_text:?}"
    );
    assert_eq!(
        final_text.matches("AFTER_COMMIT_OK").count(),
        1,
        "post-commit output must be delivered once: {final_text:?}"
    );

    let _ = succ.terminal_service.close_session(&session_id).await;
    succ_task.abort();
    pred_task.abort();
}

/// Real serve_loop handover: output printed during the pre-commit hold stays unread while the
/// adopted reader is parked, and every byte appears once after CommitHandoverOk resumes readers.
/// Fails if serve_loop.rs drops `adopt_transferred_session_held` or the Ok-path
/// `resume_paused_readers` call.
#[cfg(unix)]
#[test]
fn serve_loop_handover_holds_reader_until_commit_and_delivers_output_once() {
    if let Some(root) = std::env::var_os(HOLD_HANDOVER_CHILD_ROOT) {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(run_serve_loop_handover_hold_scenario(
            PathBuf::from(root),
            None,
        ));
        return;
    }
    let root = tempfile::Builder::new()
        .prefix("fx-hold-")
        .tempdir_in("/tmp")
        .unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "daemon::server::control_server::control_wire_tests::serve_loop_handover_holds_reader_until_commit_and_delivers_output_once",
            "--exact",
            "--nocapture",
        ])
        .env(HOLD_HANDOVER_CHILD_ROOT, root.path())
        .env("FERRYX_RUNTIME_DIR", root.path().join("runtime"))
        .env("FERRYX_DATA_DIR", root.path().join("data"))
        .env("FERRYX_HANDOVER_V5", "1")
        .env_remove("FERRYX_LEGACY_RUNTIME_DIR")
        .env("HOME", root.path())
        .output()
        .expect("run serve_loop handover hold scenario");
    assert!(
        output.status.success(),
        "serve_loop handover hold scenario failed: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
}

/// Real serve_loop handover with DropReplyAfterRecord: the predecessor records Retired and drops
/// the CommitHandoverOk reply, the successor recovers ownership from the decision record, resumes
/// paused readers, delivers held output once, and terminals go on afterwards.
/// Fails if serve_loop.rs drops `adopt_transferred_session_held` or the recovered-decision
/// `resume_paused_readers` call.
#[cfg(unix)]
#[test]
fn serve_loop_handover_drop_reply_after_record_resumes_readers_after_recovery() {
    if let Some(root) = std::env::var_os(DROP_REPLY_HOLD_CHILD_ROOT) {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(run_serve_loop_handover_hold_scenario(
            PathBuf::from(root),
            Some(crate::daemon::handover::CommitFault::DropReplyAfterRecord),
        ));
        return;
    }
    let root = tempfile::Builder::new()
        .prefix("fx-drop-")
        .tempdir_in("/tmp")
        .unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "daemon::server::control_server::control_wire_tests::serve_loop_handover_drop_reply_after_record_resumes_readers_after_recovery",
            "--exact",
            "--nocapture",
        ])
        .env(DROP_REPLY_HOLD_CHILD_ROOT, root.path())
        .env("FERRYX_RUNTIME_DIR", root.path().join("runtime"))
        .env("FERRYX_DATA_DIR", root.path().join("data"))
        .env("FERRYX_HANDOVER_V5", "1")
        .env_remove("FERRYX_LEGACY_RUNTIME_DIR")
        .env("HOME", root.path())
        .output()
        .expect("run serve_loop DropReplyAfterRecord scenario");
    assert!(
        output.status.success(),
        "serve_loop DropReplyAfterRecord scenario failed: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
}
