//! Section B (part 1): Pinned exec byte swap, symlink swap, and interpreter refusal.

#![cfg(unix)]

use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use keyferryx_core::lease::{is_interpreter, ArgSlot, ExecLeaseInput, LeaseError, LeasePurpose};
use keyferryx_core::policy::{
    AskReason, Policy, PolicyDecision, PolicyEngine, PolicyPurposeKind, PolicyRequest,
};
use keyferryx_core::service::BrokerError;
use serde_json::json;
use uuid::Uuid;

use super::fixture::{copy_fixture_to, fixture_dir};
use super::harness::{accepting, error_code, request, roundtrip, SecurityHarness};

pub(crate) struct ExecLeaseSpec<'a> {
    pub(crate) program: &'a Path,
    pub(crate) slots: Vec<ArgSlot>,
    pub(crate) env_name: &'a str,
    pub(crate) interpreter_flag: bool,
    pub(crate) owner_allows_interpreter: bool,
}

pub(crate) async fn approve_exec_lease(
    harness: &SecurityHarness,
    spec: ExecLeaseSpec<'_>,
) -> Result<String, String> {
    let broker = Arc::clone(&harness.broker);
    let allow_interp = spec.owner_allows_interpreter;
    let approver = tokio::spawn(async move {
        for _ in 0..400 {
            if let Some(approval) = broker
                .owner_approvals_list()
                .expect("list approvals")
                .first()
            {
                return broker
                    .owner_decide(approval.id, true, None, allow_interp)
                    .await;
            }
            tokio::task::yield_now().await;
        }
        Err(BrokerError::Rejected { timeout: true })
    });
    let replies = roundtrip(
        &harness.agent_socket(),
        &[request(
            "lease",
            "request_lease",
            json!({
                "item": harness.item.to_string(),
                "reason": "security exec test",
                "purpose": {
                    "kind": "exec",
                    "program_path": spec.program.to_string_lossy(),
                    "interpreter": spec.interpreter_flag,
                    "argv_template": spec.slots,
                    "env_name": spec.env_name,
                },
            }),
        )],
    )
    .await;
    if let Some(error) = &replies[0].error {
        approver.abort();
        return Err(error.code.clone());
    }
    approver
        .await
        .expect("approver task")
        .expect("owner decision");
    Ok(replies[0].result.as_ref().expect("grant")["token"]
        .as_str()
        .expect("lease token")
        .to_owned())
}

#[tokio::test]
async fn pinned_program_byte_swap_is_refused_with_program_changed() {
    // Given: an approved exec lease pinned to a copied fixture binary.
    let harness = SecurityHarness::start(accepting(), Duration::from_secs(3)).await;
    harness.seed_canary_item();
    let dir = fixture_dir();
    let program = copy_fixture_to(&dir, "tool_a");
    let token = approve_exec_lease(
        &harness,
        ExecLeaseSpec {
            program: &program,
            slots: vec![ArgSlot::Literal("len".to_owned())],
            env_name: "KEYFERRYX_SECRET",
            interpreter_flag: false,
            owner_allows_interpreter: false,
        },
    )
    .await
    .expect("issue exec lease");
    // When: the binary on disk is overwritten with different bytes after approval.
    let mut bytes = std::fs::read(&program).expect("read pinned binary");
    bytes.extend_from_slice(b"\x00tampered");
    std::fs::write(&program, bytes).expect("overwrite pinned binary");
    let replies = roundtrip(
        &harness.agent_socket(),
        &[request("exec", "exec", json!({ "lease_token": token }))],
    )
    .await;
    // Then: execution is refused with PROGRAM_CHANGED.
    assert_eq!(error_code(&replies[0]), "PROGRAM_CHANGED");
    let _ = std::fs::remove_dir_all(&dir);
    harness.stop().await;
}

#[tokio::test]
async fn pinned_program_symlink_swap_is_refused_with_program_changed() {
    // Given: an approved exec lease pinned to a regular binary at `dir/pinned`.
    let harness = SecurityHarness::start(accepting(), Duration::from_secs(3)).await;
    harness.seed_canary_item();
    let dir = fixture_dir();
    let pinned = copy_fixture_to(&dir, "pinned");
    let decoy = copy_fixture_to(&dir, "decoy");
    let token = approve_exec_lease(
        &harness,
        ExecLeaseSpec {
            program: &pinned,
            slots: vec![ArgSlot::Literal("len".to_owned())],
            env_name: "KEYFERRYX_SECRET",
            interpreter_flag: false,
            owner_allows_interpreter: false,
        },
    )
    .await
    .expect("issue exec lease");
    // When: `dir/pinned` is replaced with a symlink pointing to `dir/decoy`.
    std::fs::remove_file(&pinned).expect("remove original");
    std::os::unix::fs::symlink(&decoy, &pinned).expect("create symlink swap");
    let replies = roundtrip(
        &harness.agent_socket(),
        &[request("exec", "exec", json!({ "lease_token": token }))],
    )
    .await;
    // Then: canonical path mismatch triggers PROGRAM_CHANGED even with identical bytes.
    assert_eq!(error_code(&replies[0]), "PROGRAM_CHANGED");
    let _ = std::fs::remove_dir_all(&dir);
    harness.stop().await;
}

#[tokio::test]
async fn interpreters_and_symlinked_shells_are_denied_by_default() {
    // Given: executable files named sh, bash, python3, node, env plus a benign symlink to sh.
    let dir = fixture_dir();
    for name in ["sh", "bash", "python3", "node", "env"] {
        let path = copy_fixture_to(&dir, name);
        let mut perms = std::fs::metadata(&path).expect("meta").permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).expect("chmod");
        assert!(is_interpreter(&path), "{name} must classify as interpreter");
        let err = LeasePurpose::exec(ExecLeaseInput {
            program_path: path,
            argv_template: Vec::new(),
            env_name: "KEYFERRYX_SECRET".to_owned(),
            interpreter_approved: false,
        })
        .expect_err("interpreter must be refused");
        assert!(matches!(err, LeaseError::InterpreterNotApproved), "{name}");
    }
    let symlink_shell = dir.join("innocent_cli");
    std::os::unix::fs::symlink(dir.join("sh"), &symlink_shell).expect("symlink to sh");
    assert!(is_interpreter(&symlink_shell));
    let policy = Policy::from_toml(
        "[[rule]]\nmatch = { principal = \"*\", machine = \"*\", item = \"*\", purpose = \"exec\" }\naction = \"allow\"\n",
    )
    .expect("parse policy");
    let decision = PolicyEngine::new(&policy).evaluate(&PolicyRequest {
        principal: "agent:x".to_owned(),
        machine: "sec-machine".to_owned(),
        item_id: Uuid::new_v4(),
        item_tags: Vec::new(),
        purpose_kind: PolicyPurposeKind::Exec,
        is_interpreter_exec: true,
    });
    assert!(matches!(
        decision,
        PolicyDecision::Ask {
            reason: AskReason::InterpreterRequiresApproval,
            ..
        }
    ));
    // When: an agent requests an exec lease for the symlinked shell without owner interpreter approval.
    let harness = SecurityHarness::start(accepting(), Duration::from_secs(3)).await;
    harness.seed_canary_item();
    let code = approve_exec_lease(
        &harness,
        ExecLeaseSpec {
            program: &symlink_shell,
            slots: Vec::new(),
            env_name: "KEYFERRYX_SECRET",
            interpreter_flag: true,
            owner_allows_interpreter: false,
        },
    )
    .await
    .expect_err("symlinked shell without owner interpreter approval must fail");
    // Then: refused with INTERPRETER_REFUSED.
    assert_eq!(code, "INTERPRETER_REFUSED");
    let _ = std::fs::remove_dir_all(&dir);
    harness.stop().await;
}
