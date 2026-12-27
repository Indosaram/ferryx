use super::*;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::mpsc;
use std::time::Duration;

#[tokio::test]
async fn cancelled_gateway_retains_close_operation_until_it_drains() {
    // Given: the connection and its independently owned close task each retain retirement.
    let root = tempfile::tempdir().expect("private fixture");
    let manager = Arc::new(HandoverManager::new(root.path().join("daemon.sock")));
    let terminals = Arc::new(TerminalService::default());
    let connection = manager
        .retain_request(terminals.clone())
        .expect("connection guard");
    let operation = manager
        .retain_request(terminals.clone())
        .expect("operation guard");
    let (finish, finished) = tokio::sync::oneshot::channel();
    let operation_task = tokio::spawn(async move {
        finished.await.expect("release operation");
        drop(operation);
    });
    // When: the HTTP connection is cancelled while durable close work is still live.
    drop(connection);
    manager.check_retirement_if_empty(&terminals);
    // Then: cancellation leaves the independently owned operation retained.
    assert_eq!(*manager.in_flight.lock(), 1);
    finish.send(()).expect("finish operation");
    operation_task.await.expect("operation joined");
    assert_eq!(*manager.in_flight.lock(), 0);
}

#[test]
fn handover_commit_does_not_unlink_the_replacement_listener() {
    // Given: the blocking pool cannot run deferred socket cleanup yet.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .expect("isolated runtime");
    let dir = tempfile::tempdir().expect("isolated runtime directory");
    let path = dir.path().join("daemon.sock");
    let old_listener = UnixListener::bind(&path).expect("old canonical listener");
    let manager = HandoverManager::new(path.clone());
    let service = Arc::new(TerminalService::default());
    let (occupied_tx, occupied_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let worker = runtime.spawn_blocking(move || {
        occupied_tx.send(()).expect("notify occupied worker");
        release_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("release occupied worker");
    });
    occupied_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("worker occupied");

    // When: handover commits and the new owner replaces the canonical socket.
    let _runtime_guard = runtime.enter();
    manager
        .commit_handover_v4(&service)
        .expect("commit handover");
    drop(old_listener);
    if path.exists() {
        fs::remove_file(&path).expect("new owner's stale socket cleanup");
    }
    let replacement = UnixListener::bind(&path).expect("replacement listener");
    release_tx.send(()).expect("release worker");
    runtime.block_on(async {
        worker.await.expect("occupied worker exited");
        tokio::task::spawn_blocking(|| {})
            .await
            .expect("all queued cleanup completed");
    });

    // Then: delayed old-owner work cannot remove the new listener's address.
    assert!(
        UnixStream::connect(&path).is_ok(),
        "old handover cleanup unlinked the replacement canonical listener"
    );
    drop(replacement);
}

#[test]
fn handover_commit_persists_legacy_route_before_releasing_ownership() {
    let dir = tempfile::tempdir().expect("isolated runtime directory");
    let canonical = dir.path().join("daemon.sock");
    let legacy = dir.path().join("legacy.sock");
    let _canonical_listener = UnixListener::bind(&canonical).expect("canonical listener");
    let _legacy_listener = UnixListener::bind(&legacy).expect("legacy listener");
    let manager = HandoverManager::new(canonical.clone());
    *manager.status.write() = HandoverStatus::Prepared;
    *manager.legacy_socket_path.write() = Some(legacy.clone());
    let manifest_path = dir.path().join("handover_routes.json");
    let mut committed = manager.subscribe_client_abort();

    manager
        .commit_handover_v4(&Arc::new(TerminalService::default()))
        .expect("commit with persisted route");

    committed.try_recv().expect("clients may reconnect");
    assert!(!canonical.exists());
    assert_eq!(
        HandoverManifest::load_from_path(&manifest_path).routes,
        vec![HandoverRoute {
            legacy_socket_path: legacy,
            sessions: Vec::new(),
        }]
    );
}

#[tokio::test]
async fn handover_v5_commit_retires_immediately_without_routes_or_socket_unlink() {
    let dir = tempfile::tempdir().expect("isolated runtime directory");
    let canonical = dir.path().join("daemon.sock");
    let legacy = dir.path().join("legacy.sock");
    let _canonical_listener = UnixListener::bind(&canonical).expect("canonical listener");
    let _legacy_listener = UnixListener::bind(&legacy).expect("legacy listener");
    let manager = HandoverManager::new(canonical.clone());
    *manager.status.write() = HandoverStatus::Prepared;
    *manager.legacy_socket_path.write() = Some(legacy.clone());
    let manifest_path = dir.path().join("handover_routes.json");

    let (retired_tx, retired_rx) = tokio::sync::oneshot::channel();
    let retired_tx = std::sync::Arc::new(std::sync::Mutex::new(Some(retired_tx)));
    manager.set_retirement_action(move || {
        if let Some(tx) = retired_tx.lock().unwrap().take() {
            let _ = tx.send(());
        }
    });

    manager
        .commit_handover_v5(&Arc::new(TerminalService::default()))
        .expect("commit v5");

    assert_eq!(manager.status(), HandoverStatus::Retired);
    assert!(!manager.is_draining());
    assert!(canonical.exists());
    assert!(!manifest_path.exists());

    let result = tokio::time::timeout(std::time::Duration::from_secs(2), retired_rx)
        .await
        .expect("timeout waiting for immediate retirement action");
    assert!(result.is_ok());
}

#[test]
fn handover_commit_preserves_ownership_when_route_persistence_fails() {
    let dir = tempfile::tempdir().expect("isolated runtime directory");
    let canonical = dir.path().join("daemon.sock");
    let _listener = UnixListener::bind(&canonical).expect("canonical listener");
    let manager = HandoverManager::new(canonical.clone());
    *manager.status.write() = HandoverStatus::Prepared;
    *manager.legacy_socket_path.write() = Some(dir.path().join("legacy.sock"));
    let lock_path = dir.path().join("daemon.lock");
    manager.set_lock_files(
        crate::daemon::server::acquire_daemon_locks(None, &lock_path).expect("canonical ownership"),
    );
    fs::write(dir.path().join("handover_routes.json"), b"{broken").expect("corrupt route fixture");
    let mut disconnected = manager.subscribe_client_abort();

    assert!(manager
        .commit_handover_v4(&Arc::new(TerminalService::default()))
        .is_err());

    assert_eq!(manager.status(), HandoverStatus::Prepared);
    assert!(!manager.is_draining());
    assert!(UnixStream::connect(&canonical).is_ok());
    assert!(crate::daemon::server::acquire_daemon_locks(None, &lock_path).is_err());
    assert!(matches!(
        disconnected.try_recv(),
        Err(broadcast::error::TryRecvError::Empty)
    ));
}
