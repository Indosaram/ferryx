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
    }
}

fn own_start() -> Option<u64> {
    let started = ferryx_foundation::util::process_start_time(std::process::id());
    assert!(started.is_some(), "this test process has a readable start time");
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
    hub_launch(panes.admit(Some(startup), Some(LaunchRole::Supervisor))).await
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
    panes.write(&record("s-crash", "c-crash", None)).expect("write");
    let report = panes.boot(|_| false).await;
    assert_eq!(report.resumable, vec!["s-crash".to_owned()]);
    assert!(report.surviving.is_empty());
    assert!(report.damaged.is_empty());
}

#[tokio::test]
async fn a_pane_the_handover_passed_on_is_not_held() {
    let dir = tempfile::tempdir().expect("tempdir");
    let panes = panes(&dir);
    panes.write(&record("s-live", "c-live", None)).expect("write");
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
    let refused = admit(&panes, &resume("c-alive")).await.err().expect("refused");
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
    let second = admit(&panes, &resume("c-twice")).await.err().expect("refused");
    assert_eq!(code(&second), ROLE_PANE_CLAIMED);
    drop(first);
    assert!(admit(&panes, &resume("c-twice")).await.expect("admitted").is_some());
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
    assert!(panes
        .admit(Some(&fresh()), Some(LaunchRole::Supervisor))
        .await
        .expect("a new pane")
        .is_some());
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
    let job =
        from_this_daemon(hub_launch(panes.admit(Some(&fresh()), Some(LaunchRole::Job)))).await;
    // Every other role pane is the supervisor's, even when this daemon asks for it.
    let mut others = Vec::new();
    for role in [LaunchRole::Supervisor, LaunchRole::Channel] {
        others.push(
            from_this_daemon(hub_launch(panes.admit(Some(&fresh()), Some(role))))
                .await
                .err(),
        );
    }
    // A request that names the job role from outside this daemon is not the scheduler's.
    let outside = hub_launch(panes.admit(Some(&fresh()), Some(LaunchRole::Job)))
        .await
        .err();
    let late = job
        .as_ref()
        .ok()
        .and_then(Option::as_ref)
        .map(RoleSpawn::check_lease);
    resume_role_spawns();
    assert!(job.expect("the job pane is admitted").is_some());
    assert!(matches!(late, Some(Ok(()))), "a job pane does not depend on the lease");
    for refused in others {
        assert_eq!(code(&refused.expect("refused")), ROLE_PANE_STANDBY);
    }
    assert_eq!(code(&outside.expect("refused")), ROLE_PANE_STANDBY);
}

#[test]
fn only_this_daemons_own_process_is_this_daemon() {
    use crate::daemon::supervisor_peer::{PeerOrigin, PeerProcess};
    let own = std::process::id();
    assert!(is_this_daemon(PeerOrigin::Process(PeerProcess { pid: own, start: 0 })));
    assert!(!is_this_daemon(PeerOrigin::Process(PeerProcess {
        pid: own.wrapping_add(1),
        start: 0,
    })));
    assert!(!is_this_daemon(PeerOrigin::Unknown));
    assert!(!is_this_daemon(PeerOrigin::TokenAuthenticated));
}

#[tokio::test]
async fn a_resume_takes_the_session_of_the_pane_it_replaces() {
    let _alone = ADMIT.lock().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let panes = panes(&dir);
    panes.write(&record("s-old", "c-move", None)).expect("write");
    assert_eq!(panes.resume_session_id(Some(&resume("c-move"))).await, None);
    assert_eq!(
        hub_launch(panes.resume_session_id(Some(&resume("c-move")))).await,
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
        panes.read("s-bind").expect("read").and_then(|r| r.conversation),
        Some("c-later".to_owned())
    );
    panes.ended("s-bind");
    assert_eq!(panes.read("s-bind").expect("read"), None);
}
