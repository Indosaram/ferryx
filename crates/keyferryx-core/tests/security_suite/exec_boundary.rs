//! Section B (part 2): Exec argv/env-name validation and stdout/stderr canary redaction.

#![cfg(unix)]

use std::time::Duration;

use keyferryx_core::lease::ArgSlot;
use serde_json::json;

use super::canary::{assert_no_canary, TITLE};
use super::exec_pinning::{approve_exec_lease, ExecLeaseSpec};
use super::fixture::{copy_fixture_to, fixture_dir};
use super::harness::{accepting, error_code, request, roundtrip, SecurityHarness};

#[tokio::test]
async fn argv_mismatch_and_invalid_env_name_are_refused_before_spawn() {
    // Given: a pinned exec lease whose parameter must match `^safe-[a-z]+$`.
    let harness = SecurityHarness::start(accepting(), Duration::from_secs(3)).await;
    harness.seed_canary_item();
    let dir = fixture_dir();
    let program = copy_fixture_to(&dir, "arg_tool");
    let marker = dir.join("should-not-exist");
    for bad_env in ["", "BAD-NAME", "FOO=BAR", "HAS SPACE"] {
        let code = approve_exec_lease(
            &harness,
            ExecLeaseSpec {
                program: &program,
                slots: Vec::new(),
                env_name: bad_env,
                interpreter_flag: false,
                owner_allows_interpreter: false,
            },
        )
        .await
        .expect_err("invalid env name must fail");
        assert_eq!(code, "LEASE_FAILED", "bad_env={bad_env}");
    }
    let token = approve_exec_lease(
        &harness,
        ExecLeaseSpec {
            program: &program,
            slots: vec![
                ArgSlot::Literal("marker".to_owned()),
                ArgSlot::Param {
                    name: "target".to_owned(),
                    pattern: "safe-[a-z]+".to_owned(),
                },
            ],
            env_name: "KEYFERRYX_SECRET",
            interpreter_flag: false,
            owner_allows_interpreter: false,
        },
    )
    .await
    .expect("issue exec lease");
    // When: agent sends mismatched arg, shell-injection arg, NUL byte, extra/missing params.
    let attacks = [
        json!({ "target": marker.to_string_lossy() }),
        json!({ "target": "safe-ok;rm -rf /" }),
        json!({ "target": "safe-ok\0extra" }),
        json!({ "target": "safe-ok", "extra": "1" }),
        json!({}),
    ];
    for params in attacks {
        let replies = roundtrip(
            &harness.agent_socket(),
            &[request(
                "exec",
                "exec",
                json!({ "lease_token": token, "params": params }),
            )],
        )
        .await;
        // Then: every attempt fails with INVALID_ARGS and child never ran.
        assert_eq!(error_code(&replies[0]), "INVALID_ARGS");
    }
    assert!(!marker.exists(), "refused exec must never spawn child");
    let _ = std::fs::remove_dir_all(&dir);
    harness.stop().await;
}

#[tokio::test]
async fn child_stdout_and_stderr_echoing_canary_encodings_are_redacted() {
    // Given: a pinned child that echoes raw, base64, hex, and URL-encoded canary to stdout+stderr.
    let harness = SecurityHarness::start(accepting(), Duration::from_secs(3)).await;
    harness.seed_canary_item();
    let dir = fixture_dir();
    let program = copy_fixture_to(&dir, "echo_tool");
    let token = approve_exec_lease(
        &harness,
        ExecLeaseSpec {
            program: &program,
            slots: vec![ArgSlot::Literal("echo_all".to_owned())],
            env_name: "KEYFERRYX_SECRET",
            interpreter_flag: false,
            owner_allows_interpreter: false,
        },
    )
    .await
    .expect("issue exec lease");
    // When: the child executes and prints every encoding to both stdout and stderr.
    let replies = roundtrip(
        &harness.agent_socket(),
        &[request("exec", "exec", json!({ "lease_token": token }))],
    )
    .await;
    // Then: every encoding is replaced with [REDACTED:<title>] and zero canary leaks.
    let result = replies[0].result.as_ref().expect("exec result");
    let stdout = result["stdout"].as_str().expect("stdout");
    let stderr = result["stderr"].as_str().expect("stderr");
    let marker = format!("[REDACTED:{TITLE}]");
    assert_eq!(stdout.matches(&marker).count(), 6, "stdout={stdout}");
    assert_eq!(stderr.matches(&marker).count(), 6, "stderr={stderr}");
    assert_no_canary("exec stdout", stdout.as_bytes());
    assert_no_canary("exec stderr", stderr.as_bytes());
    let _ = std::fs::remove_dir_all(&dir);
    harness.stop().await;
}
