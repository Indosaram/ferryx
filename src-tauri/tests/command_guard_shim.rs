//! A real command shim, run by the real `ferryx-cli`, in front of a fake `git`.
#![cfg(all(unix, feature = "hub"))]

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use ferryx_hub::supervisor::command_guard::{install_guards, GUARD_RUN_ENV};

/// The shim passes the command on, or refuses it, as the hub at `socket` says.
fn git(shim: &Path, path: &std::ffi::OsStr, args: &[&str]) -> Output {
    let mut child = Command::new(shim)
        .args(args)
        .env("PATH", path)
        .env(GUARD_RUN_ENV, "run-token")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // A refused command never reads its input, so the pipe may already be closed.
    if let Err(error) = child.stdin.take().unwrap().write_all(b"from stdin") {
        assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
    }
    child.wait_with_output().unwrap()
}

#[test]
fn a_shim_runs_the_real_program_only_when_allowed() {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let fake = bin.join("git");
    std::fs::write(&fake, "#!/bin/sh\nprintf '%s|' \"$@\"\n/bin/cat\nexit 42\n").unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let socket = dir.path().join("hub.sock");
    let guards = install_guards(
        &dir.path().join("state"),
        Path::new(env!("CARGO_BIN_EXE_ferryx-cli")),
        &socket,
        &bin.clone().into_os_string(),
    )
    .unwrap();
    assert!(
        !guards.join("gh").exists(),
        "no shim for a program not there"
    );
    let shim = guards.join("git");
    let path = std::env::join_paths([&guards, &bin]).unwrap();

    // No hub listens: what no rule governs runs, and a governed command does not.
    let read = git(&shim, &path, &["status", "two  words"]);
    assert_eq!(read.status.code(), Some(42));
    assert_eq!(read.stdout, b"status|two  words|from stdin");
    let refused = git(&shim, &path, &["push", "origin", "x"]);
    assert_eq!(refused.status.code(), Some(126));
    assert!(refused.stdout.is_empty());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("cannot be reached"));

    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let hub = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        reader
            .get_mut()
            .write_all(b"{\"verdict\":\"allow\"}\n")
            .unwrap();
        line
    });
    let allowed = git(&shim, &path, &["push", "origin", "x"]);
    assert_eq!(allowed.status.code(), Some(42));
    assert_eq!(allowed.stdout, b"push|origin|x|from stdin");
    let asked: serde_json::Value = serde_json::from_str(&hub.join().unwrap()).unwrap();
    assert_eq!(asked["token"], "run-token");
    assert_eq!(asked["argv"], serde_json::json!(["push", "origin", "x"]));
}
