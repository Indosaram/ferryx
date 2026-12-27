use super::*;
use std::os::unix::fs::PermissionsExt;

/// A predecessor socket named for a pid that has exited, left on disk as a refused endpoint.
fn dead_predecessor_socket(dir: &Path) -> PathBuf {
    let mut process = std::process::Command::new("/usr/bin/true").spawn().unwrap();
    let pid = process.id();
    process.wait().unwrap();
    let path = dir.join(format!("legacy-{pid}-1.sock"));
    drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
    path
}

fn fixture() -> (tempfile::TempDir, crate::daemon::server::DaemonServer) {
    let dir = tempfile::Builder::new()
        .prefix("fxdp")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let daemon = crate::daemon::server::DaemonServer::new_with_paths(
        Some(dir.path().join("config")),
        Some(dir.path().join("auth")),
    );
    (dir, daemon)
}

#[tokio::test]
async fn a_dead_predecessor_that_routes_nothing_is_dropped_by_the_first_listing() {
    let (dir, daemon) = fixture();
    let peer = Arc::new(LegacyPeer::new(
        dead_predecessor_socket(dir.path()),
        Vec::new(),
    ));
    daemon.session_router.add_legacy_peer(Arc::clone(&peer));

    daemon.session_router.list_sessions().await;

    assert!(
        daemon.session_router.legacy_peers().is_empty(),
        "a predecessor confirmed gone with nothing left to route is still polled"
    );
}

#[tokio::test]
async fn a_dead_predecessor_still_routing_a_session_stays_and_is_reported_once() {
    let (dir, daemon) = fixture();
    let peer = Arc::new(LegacyPeer::new(
        dead_predecessor_socket(dir.path()),
        vec!["not-restored".into()],
    ));
    daemon.session_router.add_legacy_peer(Arc::clone(&peer));

    daemon.session_router.list_sessions().await;
    daemon.session_router.list_sessions().await;

    // Its session can still be recovered from the route, so the route stays.
    assert!(daemon
        .session_router
        .find_legacy_peer_for_session("not-restored")
        .is_some());
    // It is known dead after the first listing, so the second one never dials it again and
    // the outage is reported once.
    assert!(
        peer.is_dead(),
        "the failed listings were not recorded as one reported outage"
    );
}
