//! `use.run` here and on a machine that does not hold the vault.

use std::path::PathBuf;
use std::sync::Arc;

use super::shared::{Harness, SECRET};
use keyferryx_core::lease::hash_executable;
use keyferryx_core::service::exec::{run_sealed, ExecError};
use keyferryx_core::service::holder::machine_principal;
use keyferryx_core::service::protocol::ApprovalInfo;
use keyferryx_core::service::use_layer::{RemoteFill, RemoteRun};
use keyferryx_core::service::Broker;
use serde_json::json;

const ITEM: &str = "33333333-3333-4333-8333-333333333333";
const ENV: &str = "API_KEY";

fn printenv() -> PathBuf {
    std::fs::canonicalize("/usr/bin/printenv").expect("printenv")
}

async fn next_approval(broker: &Arc<Broker>) -> ApprovalInfo {
    let mut changes = broker.subscribe_approvals();
    loop {
        if let Some(info) = broker.owner_approvals_list().expect("approvals").pop() {
            return info;
        }
        changes.changed().await.expect("broker is running");
    }
}

#[tokio::test]
async fn a_program_gets_the_value_and_its_output_comes_back_redacted() {
    let mut harness = Harness::new();
    harness.item(ITEM);
    let run = json!({ "item": ITEM, "program": printenv(), "args": [ENV], "env": ENV });
    let reply = harness.approved("use.run", run).await.expect("use.run");
    // `printenv NAME` exits 0 only when the variable was set.
    assert_eq!(reply["exit_code"], json!(0));
    assert!(!reply.to_string().contains(SECRET));
    harness.shutdown().await;
}

#[tokio::test]
async fn a_shell_needs_its_own_approval() {
    let mut harness = Harness::new();
    harness.item(ITEM);
    let broker = Arc::clone(&harness.broker);
    let run = json!({ "item": ITEM, "program": "/bin/sh", "args": ["-c", "true"], "env": ENV });

    // An approval that does not mention the shell ends the request without running it.
    let plain = async {
        let id = next_approval(&broker).await.id;
        broker.owner_decide(id, true, None, false).await
    };
    let (reply, decided) = tokio::join!(harness.dispatch("use.run", run.clone()), plain);
    assert!(decided.is_err());
    assert!(reply.is_err());

    let with_shell = async {
        let id = next_approval(&broker).await.id;
        broker.owner_decide(id, true, None, true).await
    };
    let (reply, decided) = tokio::join!(harness.dispatch("use.run", run), with_shell);
    decided.expect("approve the interpreter");
    assert_eq!(reply.expect("use.run")["exit_code"], json!(0));
    harness.shutdown().await;
}

#[tokio::test]
async fn another_machine_runs_exactly_the_program_the_owner_approved() {
    let harness = Harness::new();
    harness.item(ITEM);
    let broker = Arc::clone(&harness.broker);
    let program = printenv();
    let run = RemoteRun {
        item: ITEM.to_owned(),
        program: program.clone(),
        program_sha256: hash_executable(&program).expect("digest"),
        args: vec![ENV.to_owned()],
        env: ENV.to_owned(),
        reason: "remote run".to_owned(),
    };
    let asking = tokio::spawn({
        let broker = Arc::clone(&broker);
        let principal = machine_principal("linux-1", "ferryx-supervisor:bot:run").expect("name");
        async move { broker.host_remote_run(&principal, run).await }
    });
    let approval = next_approval(&broker).await;
    assert_eq!(
        approval.principal,
        "machine:linux-1/ferryx-supervisor:bot:run"
    );
    broker
        .owner_decide(approval.id, true, None, false)
        .await
        .expect("approve");
    let grant = asking.await.expect("join").expect("grant");

    let result = run_sealed(&grant.purpose, None, &grant.secret, &grant.title)
        .await
        .expect("run");
    let text = serde_json::to_string(&result).expect("json");
    assert!(text.contains("\"exit_code\":0"), "{text}");
    assert!(!text.contains(SECRET));

    let mut other = grant.purpose.clone();
    if let keyferryx_core::lease::Purpose::Exec { program_sha256, .. } = &mut other {
        program_sha256[0] ^= 1;
    }
    assert!(matches!(
        run_sealed(&other, None, &grant.secret, &grant.title).await,
        Err(ExecError::ProgramChanged)
    ));
    harness.shutdown().await;
}

#[tokio::test]
async fn another_machine_fills_only_the_site_its_login_belongs_to() {
    let harness = Harness::new();
    let id = harness.item(ITEM);
    let patch =
        serde_json::from_value(json!({ "origin": "https://example.com", "username": "me" }));
    harness
        .broker
        .owner_item_patch(&id, patch.expect("patch"))
        .expect("set the site");
    let broker = Arc::clone(&harness.broker);
    let principal = machine_principal("linux-1", "ferryx:ws:pane").expect("name");
    let fill = |origin: &str| RemoteFill {
        item: ITEM.to_owned(),
        origin: origin.to_owned(),
        reason: "sign in".to_owned(),
    };

    assert!(broker
        .host_remote_fill(&principal, fill("https://example.com.evil.test"))
        .await
        .is_err());
    assert_eq!(broker.pending_approvals().expect("pending"), 0);

    let owner = async {
        let id = next_approval(&broker).await.id;
        broker.owner_decide(id, true, None, false).await
    };
    let (grant, decided) = tokio::join!(
        broker.host_remote_fill(&principal, fill("https://example.com")),
        owner
    );
    decided.expect("approve");
    let grant = grant.expect("grant");
    assert_eq!(grant.secret.as_str(), SECRET);
    assert_eq!(grant.username.as_deref(), Some("me"));
    assert_eq!(grant.origin, "https://example.com");
    harness.shutdown().await;
}
