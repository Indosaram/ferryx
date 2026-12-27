use super::*;

#[test]
fn watchdog_handle_stop_and_drop_mark_shutdown() {
    let shutdown = Arc::new(WatchdogShutdown::new(Instant::now()));
    let handle = WatchdogHandle {
        shutdown: Arc::clone(&shutdown),
    };
    assert!(!handle.is_stopped());
    drop(handle);
    assert!(shutdown.is_stopped());
}
