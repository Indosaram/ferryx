//! CLI surface security tests: argv secret rejection and zero-canary enforcement.

use assert_cmd::Command;
use predicates::prelude::*;

use super::canary::STEP;

#[test]
fn cli_add_secret_flag_exits_two_and_rejects_argv_secret() {
    // Given: the compiled `keyferryx` CLI binary.
    let mut cmd = Command::cargo_bin("keyferryx").expect("cli binary");
    // When: an attacker tries passing a secret on the command line via `--secret`.
    let output = cmd
        .args(["add", "api_key", "--title", "t", "--secret", "x"])
        .timeout(STEP)
        .assert()
        .code(2)
        .stderr(predicate::str::contains("--secret"))
        .get_output()
        .clone();
    // Then: exit status is 2 (usage error) and stdout is empty.
    assert!(output.stdout.is_empty());
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_list_audit_and_denied_reveal_leak_zero_canary() {
    use keyferryx_core::presence::{PresenceError, PresenceMethod};
    use serde_json::Value;

    use super::canary::{assert_no_canary, LiveBroker, CANARY};

    // Given: a live broker seeded via `--stdin`, then presence denies reveal.
    let mut outcomes = vec![Ok(PresenceMethod::Scripted)];
    outcomes.extend(std::iter::repeat_with(|| Err(PresenceError::Denied)).take(8));
    let live = LiveBroker::start(outcomes).await;
    let run_cli = |args: &[&str], stdin: Option<&str>| {
        let mut cmd = Command::cargo_bin("keyferryx").expect("cli binary");
        cmd.env("KEYFERRYX_HOME", live.temp.path())
            .env("KEYFERRYX_ALLOW_FILE_IDENTITY", "1")
            .env("HOME", live.temp.path())
            .args(args)
            .timeout(STEP);
        if let Some(input) = stdin {
            cmd.write_stdin(input);
        }
        cmd.output().expect("run cli")
    };

    // When: item is added via stdin, then list, audit tail, whoami, and denied reveal run.
    let added = run_cli(
        &[
            "add",
            "api_key",
            "--title",
            "canary-cli",
            "--stdin",
            "--json",
        ],
        Some(&format!("{CANARY}\n")),
    );
    assert!(added.status.success(), "add failed: {:?}", added);
    assert_no_canary("cli add stdout", &added.stdout);
    assert_no_canary("cli add stderr", &added.stderr);
    let added_json: Value = serde_json::from_slice(&added.stdout).expect("parse add");
    let item_id = added_json["id"].as_str().expect("item id");

    for args in [
        &["list", "--json"][..],
        &["audit", "tail", "--json"][..],
        &["whoami", "--json"][..],
    ] {
        let out = run_cli(args, None);
        assert!(out.status.success(), "args={args:?}");
        assert_no_canary("cli stdout", &out.stdout);
        assert_no_canary("cli stderr", &out.stderr);
    }

    let denied = run_cli(&["reveal", item_id], None);
    // Then: denied reveal exits 3 and leaks zero canary.
    assert_eq!(denied.status.code(), Some(3));
    assert_no_canary("denied reveal stdout", &denied.stdout);
    assert_no_canary("denied reveal stderr", &denied.stderr);
    live.stop().await;
}
