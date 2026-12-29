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
