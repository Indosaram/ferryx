//! `ferryx-cli remote ssh-grant` speaks to the daemon only through the owner socket check: a
//! runtime directory that is not this user's private one is refused before a byte is sent, so a
//! socket planted by another user can never be handed the caller's attach key.
#![cfg(unix)]

#[path = "support/hermetic_home.rs"]
mod hermetic_home;
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

use ferryx_lib::daemon::DaemonClient;

#[test]
fn ssh_grant_refuses_a_daemon_socket_this_user_does_not_own() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = dir.path().join("runtime");
    std::fs::create_dir(&runtime).unwrap();
    std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();
    let listener = std::os::unix::net::UnixListener::bind(runtime.join("daemon.sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    // SAFETY: `geteuid` takes no arguments and returns the effective UID.
    if unsafe { libc::geteuid() } == 0 {
        // Root (the Linux gate) can hand the directory to another user: the real foreign-uid case.
        std::os::unix::fs::chown(&runtime, Some(65_534), None).unwrap();
    } else {
        // Without root no foreign owner can be made; a directory other users may enter fails the
        // same owner-private check.
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    // This test binary holds only this test, so the override cannot leak into another test.
    std::env::set_var("FERRYX_RUNTIME_DIR", &runtime);

    let client = DaemonClient::existing_only(Duration::from_secs(2));
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(
            client.remote_issue_ssh_grant("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".into()),
        );

    assert!(
        result.is_err(),
        "an untrusted owner socket must not issue a grant"
    );
    assert_eq!(
        listener.accept().map(|_| ()).unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock,
        "the client must refuse before connecting"
    );
}
