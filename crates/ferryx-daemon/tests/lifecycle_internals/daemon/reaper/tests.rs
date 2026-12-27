use super::*;
use std::path::PathBuf;

#[test]
fn policy_exits_immediately_when_no_local_children() {
    let bundle = MacosTccIdentity::Bundle {
        bundle_id: "com.ferryx.app.daemon",
    };
    let path_based = MacosTccIdentity::PathBased {
        executable: PathBuf::from("/tmp/ferryx-cli"),
    };
    assert_eq!(
        ReaperPolicy::decide(&bundle, 0),
        ReaperDecision::ExitImmediately
    );
    assert!(!ReaperPolicy::should_enter_reaper(&bundle, 0));
    assert_eq!(
        ReaperPolicy::decide(&path_based, 0),
        ReaperDecision::ExitImmediately
    );
    assert!(!ReaperPolicy::should_enter_reaper(&path_based, 0));
}

#[test]
fn policy_enters_reaper_for_live_local_children_under_both_tcc_identities() {
    let bundle = MacosTccIdentity::Bundle {
        bundle_id: "com.ferryx.app.daemon",
    };
    let path_based = MacosTccIdentity::PathBased {
        executable: PathBuf::from("/tmp/ferryx-cli"),
    };
    assert_eq!(
        ReaperPolicy::decide(&bundle, 2),
        ReaperDecision::EnterReaper {
            reason: ReaperReason::LocalChildrenBundleIdentity
        }
    );
    assert!(ReaperPolicy::should_enter_reaper(&bundle, 2));
    assert_eq!(
        ReaperPolicy::decide(&path_based, 1),
        ReaperDecision::EnterReaper {
            reason: ReaperReason::LocalChildrenPathBasedIdentity
        }
    );
    assert!(ReaperPolicy::should_enter_reaper(&path_based, 1));
}

#[test]
fn cleanup_removes_sockets_and_locks_but_preserves_legacy_transaction() {
    let dir = tempfile::tempdir().expect("tempdir");
    let sock = dir.path().join("daemon.sock");
    let lock = dir.path().join("daemon.lock");
    let tx = dir.path().join("legacy-12345-abc.transaction");
    std::fs::write(&sock, b"sock").expect("write sock");
    std::fs::write(&lock, b"lock").expect("write lock");
    let tx_contents = r#"{"predecessorPid":12345,"state":"retired"}"#;
    std::fs::write(&tx, tx_contents).expect("write tx");

    // Even if someone erroneously passes the transaction path in lock_paths,
    // cleanup refuses to delete it.
    let cleanup = ReaperCleanup {
        socket_paths: &[&sock],
        lock_paths: &[&lock, &tx],
    };
    cleanup_daemon_paths(&cleanup);

    assert!(!sock.exists(), "socket must be removed");
    assert!(!lock.exists(), "lock must be removed");
    assert!(tx.exists(), "legacy transaction file must remain intact");
    assert_eq!(
        std::fs::read_to_string(&tx).expect("read tx"),
        tx_contents,
        "transaction contents must be unchanged"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn reaper_waits_for_synthetic_sleep_child_and_preserves_transaction() {
    use std::process::Command;

    let dir = tempfile::tempdir().expect("tempdir");
    let tx = dir.path().join("legacy-99999-test.transaction");
    let tx_contents = r#"{"predecessorPid":99999,"state":"retired"}"#;
    std::fs::write(&tx, tx_contents).expect("write tx");
    let sock = dir.path().join("legacy-99999-test.sock");
    let lock = dir.path().join("daemon.lock");
    std::fs::write(&sock, b"").expect("write sock");
    std::fs::write(&lock, b"").expect("write lock");

    let child = Command::new("/bin/sleep")
        .arg("0.2")
        .spawn()
        .expect("spawn sleep child");
    let child_pid = child.id();
    // Drop handle without waiting so the reaper performs the actual waitpid.
    drop(child);

    let cleanup = ReaperCleanup {
        socket_paths: &[&sock],
        lock_paths: &[&lock],
    };
    cleanup_daemon_paths(&cleanup);
    let stop = std::sync::atomic::AtomicBool::new(false);
    let outcome = macos::run_reaper_loop(
        &[0, 1, std::process::id(), child_pid, child_pid],
        Duration::from_millis(10),
        &stop,
    );

    assert_eq!(outcome.exit_code, 0);
    assert!(!outcome.interrupted_by_signal);
    assert_eq!(outcome.reaped, vec![child_pid]);
    assert!(outcome.remaining.is_empty());
    assert!(!sock.exists());
    assert!(!lock.exists());
    assert_eq!(std::fs::read_to_string(&tx).expect("read tx"), tx_contents);
}

#[cfg(target_os = "macos")]
#[test]
fn reaper_exits_zero_when_interrupted_by_stop_flag() {
    use std::process::Command;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    let mut child = Command::new("/bin/sleep")
        .arg("30")
        .spawn()
        .expect("spawn sleep child");
    let child_pid = child.id();

    let stop = Arc::new(AtomicBool::new(false));
    let stop_trigger = Arc::clone(&stop);
    let trigger = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        stop_trigger.store(true, Ordering::Release);
    });

    let outcome = macos::run_reaper_loop(&[child_pid], Duration::from_millis(10), &stop);
    trigger.join().expect("join trigger");

    assert_eq!(outcome.exit_code, 0);
    assert!(outcome.interrupted_by_signal);
    assert_eq!(outcome.remaining, vec![child_pid]);

    // Always clean up synthetic child process.
    let _ = child.kill();
    let _ = child.wait();
}
