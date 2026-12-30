use super::*;

/// Spawn pausing is process-wide: every test that admits a spawn runs alone.
static ADMIT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn panes(dir: &tempfile::TempDir) -> RolePanes {
    RolePanes::beside(&dir.path().join("remote-sessions.json"))
}

fn resume(conversation: &str) -> TerminalStartup {
    TerminalStartup::AgentLaunch {
        command: "claude".into(),
        args: vec![
            "--resume".into(),
            conversation.into(),
            "--model".into(),
            "opus".into(),
        ],
        account_id: None,
        profile: None,
    }
}

fn fresh() -> TerminalStartup {
    TerminalStartup::AgentLaunch {
        command: "claude".into(),
        args: Vec::new(),
        account_id: None,
        profile: None,
    }
}

fn record(session_id: &str, conversation: &str, started: Option<u64>) -> RolePaneRecord {
    RolePaneRecord {
        session_id: session_id.into(),
        role: LaunchRole::Supervisor,
        agent: "claude".into(),
        conversation: Some(conversation.into()),
        pid: std::process::id(),
        started,
        ended: None,
        self_exits: 0,
        unknown_resumed: false,
    }
}

fn ended(exit: PaneExit, at_ms: u64) -> Option<PaneEnded> {
    Some(PaneEnded { exit, at_ms })
}

fn own_start() -> Option<u64> {
    let started = ferryx_foundation::util::process_start_time(std::process::id());
    assert!(
        started.is_some(),
        "this test process has a readable start time"
    );
    started
}

fn code(error: &IpcError) -> String {
    match &error.code {
        IpcErrorCode::Custom(code) => code.clone(),
        other => format!("{other:?}"),
    }
}

async fn admit(
    panes: &RolePanes,
    startup: &TerminalStartup,
) -> Result<Option<RoleSpawn>, IpcError> {
    from_this_daemon(panes.admit(Some(startup), Some(LaunchRole::Supervisor))).await
}

#[test]
fn a_launch_with_the_agents_resume_arguments_resumes_that_conversation() {
    assert_eq!(
        resumed_conversation(Some(&resume("c-1"))),
        Some(("claude".to_owned(), "c-1".to_owned()))
    );
    assert_eq!(resumed_conversation(Some(&fresh())), None);
    let flag_only = TerminalStartup::AgentLaunch {
        command: "claude".into(),
        args: vec!["--resume".into()],
        account_id: None,
        profile: None,
    };
    assert_eq!(resumed_conversation(Some(&flag_only)), None);
}

#[tokio::test]
async fn a_crashed_pane_is_held_for_its_resume() {
    let dir = tempfile::tempdir().expect("tempdir");
    let panes = panes(&dir);
    panes
        .write(&record("s-crash", "c-crash", None))
        .expect("write");
    let report = panes.boot(|_| false).await;
    assert_eq!(report.resumable, vec!["s-crash".to_owned()]);
    assert!(report.surviving.is_empty());
    assert!(report.damaged.is_empty());
}

#[tokio::test]
async fn a_pane_the_handover_passed_on_is_not_held() {
    let dir = tempfile::tempdir().expect("tempdir");
    let panes = panes(&dir);
    panes
        .write(&record("s-live", "c-live", None))
        .expect("write");
    let report = panes.boot(|session| session == "s-live").await;
    assert_eq!(report, BootReport::default());
}

#[tokio::test]
async fn a_damaged_record_is_moved_aside_and_not_resumed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let panes = panes(&dir);
    panes.write(&record("s-ok", "c-ok", None)).expect("write");
    let broken = dir.path().join("role-panes").join("broken.json");
    std::fs::write(&broken, b"{not json").expect("write broken");
    let report = panes.boot(|_| false).await;
    assert_eq!(report.resumable, vec!["s-ok".to_owned()]);
    assert_eq!(report.damaged, vec![broken.with_extension("damaged")]);
    assert!(!broken.exists());
    assert!(broken.with_extension("damaged").exists());
}

#[tokio::test]
async fn a_conversation_whose_process_still_runs_is_not_resumed() {
    let _alone = ADMIT.lock().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let panes = panes(&dir);
    panes
        .write(&record("s-old", "c-alive", own_start()))
        .expect("write");
    let report = panes.boot(|_| false).await;
    assert_eq!(report.surviving, vec!["s-old".to_owned()]);
    let refused = admit(&panes, &resume("c-alive"))
        .await
        .err()
        .expect("refused");
    assert_eq!(code(&refused), ROLE_PANE_SURVIVOR);
}

#[tokio::test]
async fn a_conversation_is_resumed_once_at_a_time() {
    let _alone = ADMIT.lock().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let panes = panes(&dir);
    let first = admit(&panes, &resume("c-twice"))
        .await
        .expect("admitted")
        .expect("a role spawn");
    let second = admit(&panes, &resume("c-twice"))
        .await
        .err()
        .expect("refused");
    assert_eq!(code(&second), ROLE_PANE_CLAIMED);
    drop(first);
    assert!(admit(&panes, &resume("c-twice"))
        .await
        .expect("admitted")
        .is_some());
}

#[tokio::test]
async fn only_the_supervisor_resumes_its_pane() {
    let _alone = ADMIT.lock().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let panes = panes(&dir);
    let refused = panes
        .admit(Some(&resume("c-ui")), Some(LaunchRole::Supervisor))
        .await
        .err()
        .expect("refused");
    assert_eq!(code(&refused), ROLE_PANE_HUB_ONLY);
    // A new role pane too: the role a request names is not who sent it (B2-1).
    let fresh_refused = panes
        .admit(Some(&fresh()), Some(LaunchRole::Supervisor))
        .await
        .err()
        .expect("refused");
    assert_eq!(code(&fresh_refused), ROLE_PANE_HUB_ONLY);
    assert!(panes
        .admit(Some(&resume("c-ui")), Some(LaunchRole::Worker))
        .await
        .expect("an ordinary pane")
        .is_none());
}

#[tokio::test]
async fn a_computer_handing_the_supervisor_on_starts_no_role_pane() {
    let _alone = ADMIT.lock().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let panes = panes(&dir);
    let admitted = admit(&panes, &fresh())
        .await
        .expect("admitted")
        .expect("a role spawn");
    pause_role_spawns();
    let refused = admit(&panes, &resume("c-standby")).await.err();
    let late = admitted.check_lease();
    resume_role_spawns();
    assert_eq!(code(&refused.expect("refused")), ROLE_PANE_STANDBY);
    assert_eq!(code(&late.err().expect("refused")), ROLE_PANE_STANDBY);
}

#[tokio::test]
async fn off_the_lease_only_this_daemons_job_pane_starts() {
    let _alone = ADMIT.lock().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let panes = panes(&dir);
    pause_role_spawns();
    // The scheduler inside this daemon opens the pane of a job assigned to this computer.
    let job = from_this_daemon(panes.admit(Some(&fresh()), Some(LaunchRole::Job))).await;
    // Every other role pane is the supervisor's, even when this daemon asks for it.
    let mut others = Vec::new();
    for role in [LaunchRole::Supervisor, LaunchRole::Channel] {
        others.push(
            from_this_daemon(panes.admit(Some(&fresh()), Some(role)))
                .await
                .err(),
        );
    }
    // A request that names the job role from outside this daemon is not the scheduler's.
    let outside = panes
        .admit(Some(&fresh()), Some(LaunchRole::Job))
        .await
        .err();
    let late = job
        .as_ref()
        .ok()
        .and_then(Option::as_ref)
        .map(RoleSpawn::check_lease);
    resume_role_spawns();
    assert!(job.expect("the job pane is admitted").is_some());
    assert!(
        matches!(late, Some(Ok(()))),
        "a job pane does not depend on the lease"
    );
    for refused in others {
        assert_eq!(code(&refused.expect("refused")), ROLE_PANE_STANDBY);
    }
    assert_eq!(code(&outside.expect("refused")), ROLE_PANE_HUB_ONLY);
}

#[test]
fn only_this_daemons_own_process_is_this_daemon() {
    use crate::daemon::supervisor_peer::{PeerOrigin, PeerProcess};
    let own = std::process::id();
    assert!(is_this_daemon(PeerOrigin::Process(PeerProcess {
        pid: own,
        start: 0
    })));
    assert!(!is_this_daemon(PeerOrigin::Process(PeerProcess {
        pid: own.wrapping_add(1),
        start: 0,
    })));
    assert!(!is_this_daemon(PeerOrigin::Unknown));
    assert!(!is_this_daemon(PeerOrigin::TokenAuthenticated));
}

/// The daemon's own connection to its owner socket, as the scheduler's bridge makes it, is told
/// apart by the kernel's peer pid: unix reads the socket's peer credentials.
#[cfg(unix)]
#[tokio::test]
async fn a_connection_from_this_process_is_this_daemon_on_unix() {
    use std::os::unix::io::AsRawFd;
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("daemon.sock");
    let listener = tokio::net::UnixListener::bind(&path).expect("bind");
    let _client = tokio::net::UnixStream::connect(&path)
        .await
        .expect("connect");
    let (accepted, _) = listener.accept().await.expect("accept");
    let pid = crate::daemon::supervisor_peer::peer_pid(accepted.as_raw_fd());
    let origin = tokio::task::spawn_blocking(move || crate::daemon::supervisor_peer::identify(pid))
        .await
        .expect("identify");
    assert!(is_this_daemon(origin), "{origin:?}");
}

/// On Windows the loopback connection's owner comes from the kernel's TCP table; the daemon's own
/// connection is found there under its own pid.
#[cfg(windows)]
#[tokio::test]
async fn a_connection_from_this_process_is_this_daemon_on_windows() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let _client = tokio::net::TcpStream::connect(address)
        .await
        .expect("connect");
    let (accepted, peer) = listener.accept().await.expect("accept");
    let listening = accepted.local_addr().expect("local address");
    let origin = tokio::task::spawn_blocking(move || {
        crate::daemon::supervisor_peer_win::sys::identify(peer, listening)
    })
    .await
    .expect("identify");
    assert!(is_this_daemon(origin), "{origin:?}");
}

/// A lookup that is not sure refuses: two rows that could own the connection name no owner, and
/// a peer known only by the transport token is not this daemon.
#[test]
fn an_unsure_owner_lookup_is_not_this_daemon() {
    use crate::daemon::supervisor_peer::PeerOrigin;
    use crate::daemon::supervisor_peer_win::{owning_pid, TcpRow, TCP_STATE_ESTABLISHED};
    let peer: std::net::SocketAddr = "127.0.0.1:50001".parse().expect("peer");
    let listening: std::net::SocketAddr = "127.0.0.1:40000".parse().expect("listening");
    let row = |pid| TcpRow {
        local: peer,
        remote: listening,
        state: TCP_STATE_ESTABLISHED,
        pid,
    };
    let own = std::process::id();
    assert_eq!(owning_pid(&[row(own)], peer, listening), Some(own));
    assert_eq!(
        owning_pid(&[row(own), row(own.wrapping_add(1))], peer, listening),
        None
    );
    assert!(!is_this_daemon(PeerOrigin::TokenAuthenticated));
    assert!(!is_this_daemon(PeerOrigin::Unknown));
}

#[tokio::test]
async fn a_resume_takes_the_session_of_the_pane_it_replaces() {
    let _alone = ADMIT.lock().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let panes = panes(&dir);
    panes
        .write(&record("s-old", "c-move", None))
        .expect("write");
    assert_eq!(panes.resume_session_id(Some(&resume("c-move"))).await, None);
    assert_eq!(
        from_this_daemon(panes.resume_session_id(Some(&resume("c-move")))).await,
        Some("s-old".to_owned())
    );
    let spawn = admit(&panes, &resume("c-move"))
        .await
        .expect("admitted")
        .expect("a role spawn");
    let holds = ferryx_agent_control::resume_hold::holds();
    holds.hold("s-new");
    let committed = tokio::task::spawn_blocking({
        let panes = panes.clone();
        move || {
            spawn.commit("s-new", Some(std::process::id()))?;
            Ok::<_, IpcError>((panes.read("s-new"), panes.read("s-old")))
        }
    })
    .await
    .expect("join")
    .expect("committed");
    let (new, old) = committed;
    let new = new.expect("read").expect("recorded");
    assert_eq!(new.conversation.as_deref(), Some("c-move"));
    assert_eq!(new.started, own_start());
    assert_eq!(old.expect("read"), None);
    assert!(!holds.is_held("s-new"));
}

#[tokio::test]
async fn a_pane_that_ends_loses_its_record_and_its_reported_conversation_is_kept() {
    let dir = tempfile::tempdir().expect("tempdir");
    let panes = panes(&dir);
    let mut first = record("s-bind", "c-first", None);
    first.conversation = None;
    panes.write(&first).expect("write");
    panes.bind("s-bind", "claude", "c-later").expect("bind");
    assert_eq!(
        panes
            .read("s-bind")
            .expect("read")
            .and_then(|r| r.conversation),
        Some("c-later".to_owned())
    );
    panes.ended("s-bind");
    assert_eq!(panes.read("s-bind").expect("read"), None);
}

#[test]
fn an_unordered_signal_or_an_unread_daemon_end_resumes_at_once() {
    let mut killed = record("s-k", "c-k", None);
    killed.ended = ended(
        PaneExit::Killed {
            reason: "Killed".into(),
        },
        1_000,
    );
    assert_eq!(resume_verdict(&killed, 1_000).expect("resumes"), (0, false));
    let crashed_daemon = record("s-d", "c-d", None);
    assert_eq!(
        resume_verdict(&crashed_daemon, 1_000).expect("resumes"),
        (0, false)
    );
}

#[test]
fn an_exit_by_the_agent_itself_waits_out_a_growing_backoff() {
    let mut exited = record("s-e", "c-e", None);
    exited.self_exits = 1;
    exited.ended = ended(PaneExit::Exited { code: 0 }, 1_000);
    let first = u64::try_from(SELF_EXIT_BACKOFF[0].as_millis()).expect("ms");
    let early = resume_verdict(&exited, 1_000 + first - 1).expect_err("waits");
    assert_eq!(code(&early), ROLE_PANE_BACKOFF);
    assert_eq!(
        resume_verdict(&exited, 1_000 + first).expect("resumes"),
        (1, false)
    );
    exited.self_exits = 2;
    let second = u64::try_from(SELF_EXIT_BACKOFF[1].as_millis()).expect("ms");
    assert!(resume_verdict(&exited, 1_000 + first).is_err());
    assert!(resume_verdict(&exited, 1_000 + second).is_ok());
    exited.self_exits = 99;
    let last = u64::try_from(SELF_EXIT_BACKOFF[3].as_millis()).expect("ms");
    assert!(resume_verdict(&exited, 1_000 + last - 1).is_err());
    assert!(resume_verdict(&exited, 1_000 + last).is_ok());
}

#[test]
fn an_unknown_exit_resumes_once_until_a_turn_completes() {
    let mut unknown = record("s-u", "c-u", None);
    unknown.ended = ended(PaneExit::Unknown, 1_000);
    assert_eq!(resume_verdict(&unknown, 1_000).expect("once"), (0, true));
    unknown.unknown_resumed = true;
    let again = resume_verdict(&unknown, 1_000).expect_err("not twice");
    assert_eq!(code(&again), ROLE_PANE_UNKNOWN_EXIT);
}

#[test]
fn the_reaped_status_names_the_cause() {
    assert_eq!(
        PaneExit::from_status(Some(1), Some("Killed")),
        PaneExit::Killed {
            reason: "Killed".into()
        }
    );
    assert_eq!(PaneExit::from_status(None, None), PaneExit::Unknown);
    assert_eq!(
        PaneExit::from_status(Some(3), None),
        PaneExit::Exited { code: 3 }
    );
    // 0xC000013A: the console of the process was closed (STATUS_CONTROL_C_EXIT).
    let console_closed = PaneExit::from_status(Some(0xC000_013A_u32 as i32), None);
    if cfg!(windows) {
        assert!(matches!(console_closed, PaneExit::Killed { .. }));
    } else {
        assert!(matches!(console_closed, PaneExit::Exited { .. }));
    }
}

#[test]
fn a_reaped_exit_is_kept_and_a_completed_turn_starts_the_count_over() {
    let dir = tempfile::tempdir().expect("tempdir");
    let panes = panes(&dir);
    panes.write(&record("s-x", "c-x", None)).expect("write");
    panes
        .exited("s-x", PaneExit::Exited { code: 2 })
        .expect("exited");
    let kept = panes.read("s-x").expect("read").expect("kept");
    assert_eq!(kept.self_exits, 1);
    assert_eq!(
        kept.ended.map(|ended| ended.exit),
        Some(PaneExit::Exited { code: 2 })
    );
    let mut resumed = panes.read("s-x").expect("read").expect("kept");
    resumed.ended = None;
    resumed.unknown_resumed = true;
    panes.write(&resumed).expect("write");
    panes.turn_completed("s-x").expect("turn");
    let reset = panes.read("s-x").expect("read").expect("kept");
    assert_eq!((reset.self_exits, reset.unknown_resumed), (0, false));
}

#[tokio::test]
async fn a_backoff_refuses_the_resume_and_a_closed_pane_leaves_nothing_to_resume() {
    let _alone = ADMIT.lock().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let panes = panes(&dir);
    let mut exited = record("s-b", "c-b", None);
    exited.self_exits = 1;
    exited.ended = ended(PaneExit::Exited { code: 0 }, now_ms());
    panes.write(&exited).expect("write");
    let refused = admit(&panes, &resume("c-b")).await.err().expect("backoff");
    assert_eq!(code(&refused), ROLE_PANE_BACKOFF);
    assert!(ferryx_foundation::role_pane_codes::resume_later(&code(
        &refused
    )));
    panes.ended("s-b");
    assert!(panes.read("s-b").expect("read").is_none());
}

#[tokio::test]
async fn a_second_unknown_exit_is_refused_and_its_conversation_dropped() {
    let _alone = ADMIT.lock().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let panes = panes(&dir);
    let mut unknown = record("s-u2", "c-u2", None);
    unknown.ended = ended(PaneExit::Unknown, now_ms());
    unknown.unknown_resumed = true;
    panes.write(&unknown).expect("write");
    let refused = admit(&panes, &resume("c-u2")).await.err().expect("refused");
    assert_eq!(code(&refused), ROLE_PANE_UNKNOWN_EXIT);
    assert!(!ferryx_foundation::role_pane_codes::resume_later(&code(
        &refused
    )));
    assert!(panes.read("s-u2").expect("read").is_none());
}
