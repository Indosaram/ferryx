//! `ferryx-cli --version` and `--help` are probes, not usage errors: the one-line installer
//! (scripts/install.sh) runs the downloaded binary to prove it executes, and wrappers check the
//! version. Both must exit 0, and the help text must list `up`, the command the installer runs.

#[allow(unused_imports)]
use crate::support::hermetic_home;
use std::process::Command;

fn run(arg: &str) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_ferryx-cli"))
        .arg(arg)
        .output()
        .expect("spawn ferryx-cli")
}

#[test]
fn version_flags_print_the_version_and_exit_zero() {
    for flag in ["--version", "-V", "version"] {
        let out = run(flag);
        assert!(
            out.status.success(),
            "{flag} must exit 0, got {:?}",
            out.status
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.starts_with("ferryx-cli "),
            "{flag} printed: {stdout}"
        );
    }
}

#[test]
fn help_flags_print_usage_with_up_and_exit_zero() {
    for flag in ["--help", "-h", "help"] {
        let out = run(flag);
        assert!(
            out.status.success(),
            "{flag} must exit 0, got {:?}",
            out.status
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("Usage: ferryx-cli <up "),
            "{flag} printed: {stdout}"
        );
    }
}

#[test]
fn no_arguments_is_still_a_usage_error() {
    let out = Command::new(env!("CARGO_BIN_EXE_ferryx-cli"))
        .output()
        .expect("spawn ferryx-cli");
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("Usage: ferryx-cli <up "));
}

/// A daemon running from `ferryx-cli` installs agent hooks that name `ferryx-cli`, and an agent
/// treats a hook's output or failure as its own.
#[test]
fn agent_hook_is_accepted_and_silent() {
    use std::io::Write;
    let home = tempfile::tempdir().expect("temporary home");
    let mut command = Command::new(env!("CARGO_BIN_EXE_ferryx-cli"));
    command.env_clear();
    for key in ["PATH", "SystemRoot", "TEMP", "TMP", "LD_LIBRARY_PATH"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    let mut child = command
        .args(["agent-hook", "claude", "Stop"])
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env("FERRYX_RUNTIME_DIR", home.path())
        .env("FERRYX_LEGACY_RUNTIME_DIR", home.path())
        .env("FERRYX_DATA_DIR", home.path())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn ferryx-cli");
    // The reporter may exit without reading its payload, which closes the pipe.
    let _ = child.stdin.take().expect("stdin").write_all(b"{}");
    let (sent, received) = std::sync::mpsc::channel();
    std::thread::spawn(move || sent.send(child.wait_with_output()));
    let out = received
        .recv_timeout(std::time::Duration::from_secs(60))
        .expect("the hook reporter must exit")
        .expect("collect output");
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "");
    assert_eq!(String::from_utf8_lossy(&out.stderr), "");
}

#[test]
fn vault_help_lists_core_and_mcp_subcommands() {
    let out = Command::new(env!("CARGO_BIN_EXE_ferryx-cli"))
        .args(["vault", "--help"])
        .output()
        .expect("spawn ferryx-cli vault --help");
    assert!(
        out.status.success(),
        "vault --help must exit 0, got {:?}, stderr: {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    for verb in ["mcp", "list", "request", "exec", "http", "audit"] {
        assert!(
            stdout.contains(verb),
            "vault --help must list `{verb}`, got:\n{stdout}"
        );
    }
}

#[test]
fn vault_mcp_stdio_answers_initialize_and_tools_list_with_pure_json() {
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::process::Stdio;

    let mut child = Command::new(env!("CARGO_BIN_EXE_ferryx-cli"))
        .args(["vault", "mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn ferryx-cli vault mcp");

    let mut stdin = child.stdin.take().expect("child stdin");
    let stdout = child.stdout.take().expect("child stdout");
    let mut reader = BufReader::new(stdout);

    stdin
        .write_all(
            br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"cli-test","version":"1"}}}
"#,
        )
        .expect("write initialize");
    stdin.flush().expect("flush initialize");
    let mut init_line = String::new();
    reader
        .read_line(&mut init_line)
        .expect("read initialize reply");

    stdin
        .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
        .expect("write initialized notification");
    stdin
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\",\"params\":{}}\n")
        .expect("write tools/list");
    stdin.flush().expect("flush tools/list");
    let mut tools_line = String::new();
    reader
        .read_line(&mut tools_line)
        .expect("read tools/list reply");

    let _ = child.kill();
    let _ = child.wait();

    let init: serde_json::Value = serde_json::from_str(&init_line)
        .unwrap_or_else(|e| panic!("non-JSON stdout on initialize `{init_line}`: {e}"));
    assert_eq!(init["id"], 1);

    let list: serde_json::Value = serde_json::from_str(&tools_line)
        .unwrap_or_else(|e| panic!("non-JSON stdout on tools/list `{tools_line}`: {e}"));
    assert_eq!(list["id"], 2);
    let mut names: Vec<String> = list["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .map(|tool| tool["name"].as_str().unwrap_or_default().to_owned())
        .collect();
    names.sort();
    assert_eq!(
        names,
        vec![
            "browser_fill_login",
            "exec_with_secret",
            "http_request",
            "lease_status",
            "list_items",
            "need_secret",
            "request_access",
            "revoke_my_leases",
        ]
    );
}
