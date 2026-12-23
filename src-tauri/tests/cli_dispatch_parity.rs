//! `ferryx` and `ferryx-cli` answer the commands they share identically, and each keeps the
//! commands that are its own. Every row pins what the command must print, so the two cannot agree
//! on a wrong answer.
#![cfg(feature = "desktop")]

use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::Duration;

const APP: &str = env!("CARGO_BIN_EXE_ferryx");
const CLI: &str = env!("CARGO_BIN_EXE_ferryx-cli");
const LIMIT: Duration = Duration::from_secs(60);

fn run(exe: &str, home: &Path, args: &[&str]) -> Output {
    let mut command = Command::new(exe);
    command.env_clear();
    for key in ["PATH", "SystemRoot", "TEMP", "TMP", "LD_LIBRARY_PATH"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    for key in [
        "HOME",
        "USERPROFILE",
        "APPDATA",
        "LOCALAPPDATA",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "FERRYX_RUNTIME_DIR",
        "FERRYX_LEGACY_RUNTIME_DIR",
        "FERRYX_DATA_DIR",
        "FERRYX_SESSION_DIR",
    ] {
        command.env(key, home);
    }
    let child = command
        .args(args)
        .current_dir(home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn");
    let pid = child.id();
    let (sent, received) = std::sync::mpsc::channel();
    std::thread::spawn(move || sent.send(child.wait_with_output()));
    match received.recv_timeout(LIMIT) {
        Ok(output) => output.expect("collect output"),
        Err(_) => {
            kill(pid);
            panic!("{exe} {args:?} did not exit");
        }
    }
}

#[cfg(unix)]
fn kill(pid: u32) {
    // SAFETY: kill takes no pointers. The child outlived its limit, so its pid is still in use.
    unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
}

#[cfg(windows)]
fn kill(pid: u32) {
    let _ = Command::new("taskkill")
        .args(["/F", "/PID", &pid.to_string()])
        .status();
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

enum Stream {
    Out,
    Err,
}
use Stream::{Err as Stderr, Out as Stdout};

fn assert_answer(exe: &str, home: &Path, args: &[&str], code: i32, stream: &Stream, token: &str) {
    let output = run(exe, home, args);
    let (out, err) = (text(&output.stdout), text(&output.stderr));
    let (used, silent) = match stream {
        Stdout => (&out, &err),
        Stderr => (&err, &out),
    };
    assert_eq!(
        output.status.code(),
        Some(code),
        "{exe} {args:?}\nstdout: {out}\nstderr: {err}"
    );
    assert!(
        used.contains(token),
        "{exe} {args:?} lacks {token:?}\nstdout: {out}\nstderr: {err}"
    );
    assert!(
        silent.is_empty(),
        "{exe} {args:?} used both streams\nstdout: {out}\nstderr: {err}"
    );
}

fn assert_shared(args: &[&str], code: i32, stream: Stream, token: &str) {
    let home = tempfile::tempdir().unwrap();
    assert_answer(CLI, home.path(), args, code, &stream, token);
    assert_answer(APP, home.path(), args, code, &stream, token);
    let (cli, app) = (run(CLI, home.path(), args), run(APP, home.path(), args));
    assert_eq!(text(&cli.stdout), text(&app.stdout), "{args:?}");
    assert_eq!(text(&cli.stderr), text(&app.stderr), "{args:?}");
}

#[test]
fn shared_commands_refuse_bad_arguments_identically() {
    assert_shared(&["ask", "--bogus"], 2, Stderr, "INVALID_REQUEST");
    assert_shared(&["why", "--bogus"], 2, Stdout, "INVALID_REQUEST");
    assert_shared(&["run", "--bogus"], 2, Stderr, "usage: ferryx run");
    assert_shared(&["hub", "bogus"], 2, Stderr, "usage: ferryx hub migrate");
    assert_shared(&["open"], 2, Stderr, "OPEN_CLI_FAILED");
    assert_shared(
        &["browser", "bogus"],
        2,
        Stderr,
        "BROWSER_CLI_INVALID_OR_UNAVAILABLE",
    );
    assert_shared(&["pair", "--bogus"], 1, Stderr, "ferryx pair");
    assert_shared(&["direct-trust", "bogus"], 1, Stderr, "ferryx direct-trust");
    assert_shared(&["remote", "bogus"], 1, Stderr, "ferryx remote");
    assert_shared(
        &["daemon", "crash-report", "--bogus"],
        2,
        Stderr,
        "crash-report",
    );
}

#[test]
fn browser_on_a_host_goes_through_the_daemon() {
    assert_shared(
        &[
            "browser",
            "--host",
            "nobody",
            "snapshot",
            "--browser-id",
            "b1",
        ],
        4,
        Stderr,
        r#""code":"NOT_FOUND","message":"no Ferryx daemon is listening"#,
    );
}

#[test]
fn browser_on_a_headless_tab_goes_through_the_daemon() {
    assert_shared(
        &["browser", "snapshot", "--browser-id", "headless-parity"],
        4,
        Stderr,
        r#""code":"NOT_FOUND","message":"no Ferryx daemon is listening"#,
    );
}

#[test]
fn pairing_guidance_names_the_joining_machine() {
    assert_shared(
        &["pair", "--generate-pin"],
        2,
        Stderr,
        "run `ferryx-cli account enroll --code <code>` on the machine that should join",
    );
}

#[test]
fn internal_modes_reach_their_own_handlers() {
    #[cfg(feature = "remote-desktop")]
    assert_shared(&["rd-host", "--bogus"], 2, Stderr, "ferryx rd-host");
    assert_shared(&["_commit-owner", "--bogus"], 2, Stdout, "INVALID_REQUEST");
    assert_shared(
        &["--bogus", "--daemon-supervisor"],
        2,
        Stderr,
        "must be the first argument",
    );
    assert_shared(
        &["--daemon-crash-supervisor", "--bogus"],
        2,
        Stderr,
        "takes no arguments",
    );
}

#[test]
fn a_daemon_handover_without_a_value_is_refused_identically() {
    assert_shared(
        &["--daemon", "--handover-from"],
        1,
        Stderr,
        "missing value for --handover-from",
    );
}

#[test]
fn the_app_still_refuses_commands_that_belong_to_the_cli() {
    let home = tempfile::tempdir().unwrap();
    for arg in ["agents", "account", "--version"] {
        assert_answer(APP, home.path(), &[arg], 2, &Stderr, "UNKNOWN_COMMAND");
    }
}

#[test]
fn mcp_is_a_different_server_in_each_executable() {
    let home = tempfile::tempdir().unwrap();
    assert_answer(
        CLI,
        home.path(),
        &["mcp", "--bogus"],
        2,
        &Stderr,
        "usage: ferryx-cli mcp [--bot <id>]",
    );
    assert_answer(APP, home.path(), &["mcp"], 2, &Stdout, "MCP_DISABLED");
}
