use ferryx_daemon::daemon::launch_profiles::LaunchProfileStore;

use super::*;

#[test]
fn a_vault_off_pane_may_not_drive_another_pane_or_change_what_others_may_do() {
    let root = tempfile::tempdir().expect("tempdir");
    let server = DaemonServer::new_with_paths(
        Some(root.path().join("config")),
        Some(root.path().join("auth")),
    );
    LaunchProfileStore::beside(&server.remote_sessions_path)
        .bar("barred", std::process::id())
        .expect("bar");
    let close = |session: &str| DaemonRequest::Close {
        session_id: session.to_string(),
    };

    assert!(server.open_to_vault_barred(&close("barred")));
    assert!(server.open_to_vault_barred(&DaemonRequest::Ping));
    assert!(!server.open_to_vault_barred(&close("permitted")));
    assert!(!server.open_to_vault_barred(&DaemonRequest::AgentControlEnableOwner));
}

#[test]
fn a_vault_off_pane_reads_only_vault_off_panes_and_never_owner_data() {
    use ferryx_agent_control_proto::AgentControlOp as Op;
    let root = tempfile::tempdir().expect("tempdir");
    let server = DaemonServer::new_with_paths(
        Some(root.path().join("config")),
        Some(root.path().join("auth")),
    );
    LaunchProfileStore::beside(&server.remote_sessions_path)
        .bar("child", std::process::id())
        .expect("bar");
    let control = |request: Op| DaemonRequest::AgentControl {
        request,
        host_id: None,
        supervisor_fence: None,
        supervisor_account: None,
        supervisor_id: None,
    };
    let read = |session: &str| {
        control(Op::Read {
            session_id: session.to_string(),
        })
    };
    assert!(server.open_to_vault_barred(&read("child")));
    assert!(!server.open_to_vault_barred(&read("permitted")));
    assert!(!server.open_to_vault_barred(&control(Op::TurnResult {
        request_id: "r".into()
    })));
    assert!(
        !server.open_to_vault_barred(&DaemonRequest::AgentMemoryBlock {
            cwd: "/".into(),
            session_id: Some("child".into()),
        })
    );
}
