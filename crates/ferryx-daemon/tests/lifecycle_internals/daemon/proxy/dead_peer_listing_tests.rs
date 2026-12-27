use super::*;
use std::os::unix::fs::PermissionsExt;

/// Above every platform's pid limit, so `kill(pid, 0)` answers ESRCH: a predecessor proven gone.
const EXITED_PID: u32 = 99_999_999;

fn socket_dir() -> tempfile::TempDir {
    let dir = tempfile::Builder::new()
        .prefix("fx")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn router() -> SessionRouter {
    SessionRouter::new(Arc::new(TerminalService::default()))
}

#[tokio::test]
async fn an_exited_predecessor_whose_socket_is_gone_is_dropped_on_the_first_listing() {
    let dir = socket_dir();
    let router = router();
    let peer = Arc::new(LegacyPeer::new(
        dir.path().join(format!("legacy-{EXITED_PID}-1.sock")),
        Vec::new(),
    ));
    router.add_legacy_peer(Arc::clone(&peer));

    assert!(router.list_sessions().await.is_empty());
    assert!(peer.is_dead());
    assert!(
        router.legacy_peers().is_empty(),
        "an exited predecessor routing nothing stays routed"
    );
}

#[tokio::test]
async fn an_exited_predecessors_remaining_routes_are_listed_without_dialling_it() {
    let dir = socket_dir();
    let router = router();
    let path = dir.path().join(format!("legacy-{EXITED_PID}-2.sock"));
    let peer = Arc::new(LegacyPeer::new(path.clone(), vec!["orphan".into()]));
    router.add_legacy_peer(Arc::clone(&peer));

    assert_eq!(router.list_sessions().await, vec!["orphan".to_string()]);
    assert!(peer.is_dead());
    // Anything listening at the path now would see a dial; a dead predecessor gets none.
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    assert_eq!(router.list_sessions().await, vec!["orphan".to_string()]);
    assert!(
        tokio::time::timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err(),
        "a dead predecessor was dialled again"
    );
    // Retained recovery restores or drops the id; until then the route stays.
    assert_eq!(router.legacy_peers().len(), 1);
}

#[tokio::test]
async fn an_unreachable_live_predecessor_keeps_its_routes_listed_and_is_not_dialled_until_its_backoff_passes(
) {
    let dir = socket_dir();
    let router = router();
    // This test process is alive, so its missing socket does not prove the predecessor gone.
    let path = dir
        .path()
        .join(format!("legacy-{}-3.sock", std::process::id()));
    let peer = Arc::new(LegacyPeer::new(path.clone(), vec!["kept".into()]));
    router.add_legacy_peer(Arc::clone(&peer));

    assert_eq!(
        router.list_sessions().await,
        vec!["kept".to_string()],
        "a failed listing hid a live predecessor's session"
    );
    assert!(!peer.is_dead());
    assert!(
        !peer.listing_due(std::time::Instant::now()),
        "the next listing would dial it again at once"
    );

    // During the backoff the route answers, and nothing dials the predecessor.
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    assert_eq!(
        router.list_sessions().await,
        vec!["kept".to_string()],
        "a backoff listing hid a live predecessor's session"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err(),
        "a predecessor in backoff was dialled"
    );
    assert_eq!(router.legacy_peers().len(), 1);
    assert!(peer.contains_session("kept"));
}
