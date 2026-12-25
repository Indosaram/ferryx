//! Ferryx daemon-hosted vault broker: security-suite coverage (plan todo 23).
//!
//! Every test drives the real boundary it claims to check: either a live [`VaultBrokerHost`]
//! (the exact type the daemon publishes into `VaultBrokerSlot`, so the agent socket is the
//! production `vault-agent.sock`) or the real `DaemonServer` request loop. OS presence is the
//! one injected dependency, because a test cannot pass Touch ID; it is injected as the
//! `Presence` trait the broker itself calls, so a test that denies presence fails for the same
//! reason a real denial would.
//!
//! Scope is deliberately limited to surfaces that exist on this branch. Remote sealed leases
//! (`vaultRemoteLeaseV1`) and multi-device sync (`vaultSyncV1`) are not present here, so this
//! file has no remote canary-scan test; see the task report for the missing seam.

#![cfg(unix)]

#[path = "support/hermetic_home.rs"]
mod hermetic_home;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ferryx_lib::daemon::protocol::{DaemonRequest, DaemonResponse};
use ferryx_lib::daemon::server::DaemonServer;
use ferryx_lib::vault::{
    owner_ipc, VaultBrokerErrorCode, VaultBrokerHost, VAULT_AGENT_SOCKET_FILE,
};
use keyferryx_core::presence::{Presence, PresenceError, PresenceMethod, ScriptedPresence};
use keyferryx_core::service::Broker;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

const STEP: Duration = Duration::from_secs(10);

const CANARY: &str = "KFX-CANARY-vault23-4d91c";

const ALLOW_ALL: &str = r#"
[[rule]]
match = { principal = "*", machine = "*", item = "*", purpose = "*" }
action = "allow"
ttl = "1h"
max_uses = 32
"#;

const DENY_ANONYMOUS: &str = r#"
[[rule]]
match = { principal = "anonymous", machine = "*", item = "*", purpose = "*" }
action = "deny"

[[rule]]
match = { principal = "*", machine = "*", item = "*", purpose = "*" }
action = "allow"
ttl = "1h"
max_uses = 32
"#;

struct Isolated {
    root: tempfile::TempDir,
    home: PathBuf,
    runtime: PathBuf,
}

fn isolated() -> Isolated {
    let root = tempfile::tempdir().expect("tempdir");
    let home = root.path().join("home");
    let runtime = root.path().join("runtime");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::create_dir_all(&runtime).expect("runtime");
    Isolated {
        root,
        home,
        runtime,
    }
}

/// Linux CI has no Secret Service; macOS keeps the keychain exactly as production uses it.
fn allow_file_identity() {
    #[cfg(target_os = "linux")]
    unsafe {
        std::env::set_var("KEYFERRYX_ALLOW_FILE_IDENTITY", "1");
    }
}

fn accepts(count: usize) -> Vec<Result<PresenceMethod, PresenceError>> {
    std::iter::repeat_with(|| Ok(PresenceMethod::Scripted))
        .take(count)
        .collect()
}

async fn start_host(
    home: &Path,
    runtime: &Path,
    script: Vec<Result<PresenceMethod, PresenceError>>,
) -> VaultBrokerHost {
    allow_file_identity();
    let presence: Arc<dyn Presence> = Arc::new(ScriptedPresence::new(script));
    VaultBrokerHost::start_in(
        home.to_path_buf(),
        runtime.to_path_buf(),
        presence,
        Duration::ZERO,
    )
    .await
}

fn live_broker(host: &VaultBrokerHost) -> Arc<Broker> {
    Arc::clone(host.broker().expect("broker holds the writer lock"))
}

fn agent_socket(runtime: &Path) -> PathBuf {
    runtime.join(VAULT_AGENT_SOCKET_FILE)
}

async fn agent_reply(socket: &Path, method: &str, params: Value) -> Value {
    let mut replies = agent_session(socket, vec![(method, params)]).await;
    replies.remove(0)
}

/// One connection for all requests, so `hello` binds the principal the next request runs under.
async fn agent_session(socket: &Path, requests: Vec<(&str, Value)>) -> Vec<Value> {
    let stream = tokio::net::UnixStream::connect(socket)
        .await
        .expect("connect vault-agent.sock");
    let (read_half, mut write_half) = stream.into_split();
    for (index, (method, params)) in requests.iter().enumerate() {
        let mut line = serde_json::to_string(&json!({
            "id": format!("{method}-{index}"),
            "method": method,
            "params": params,
        }))
        .expect("serialize request");
        line.push('\n');
        write_half
            .write_all(line.as_bytes())
            .await
            .expect("write request");
    }
    write_half.flush().await.expect("flush requests");

    let mut reader = BufReader::new(read_half);
    let mut replies = Vec::with_capacity(requests.len());
    for _ in requests {
        let mut line = String::new();
        tokio::time::timeout(STEP, reader.read_line(&mut line))
            .await
            .expect("agent reply within bound")
            .expect("read reply");
        replies.push(serde_json::from_str(line.trim()).expect("parse reply"));
    }
    replies
}

fn error_code(reply: &Value) -> &str {
    reply["error"]["code"]
        .as_str()
        .unwrap_or_else(|| panic!("expected an error reply, got {reply}"))
}

fn result(reply: &Value) -> &Value {
    assert!(reply["error"].is_null(), "expected a result, got {reply}");
    &reply["result"]
}

/// Yields until the broker registers an approval, then returns its id.
async fn wait_pending(broker: &Arc<Broker>) -> uuid::Uuid {
    for _ in 0..500 {
        if let Some(info) = broker
            .owner_approvals_list()
            .expect("list approvals")
            .first()
        {
            return info.id;
        }
        tokio::task::yield_now().await;
    }
    panic!("approval never became pending");
}

async fn owner(broker: &Arc<Broker>, method: &str, params: Value) -> Result<Value, String> {
    owner_ipc::dispatch(
        broker,
        format!("sec-{method}"),
        json!({ "method": method, "params": params }),
    )
    .await
    .map_err(|error| format!("{error:?}"))
}

async fn add_item(broker: &Arc<Broker>, tags: &[&str]) -> String {
    let added = owner(
        broker,
        "item.add",
        json!({
            "kind": "api_key",
            "title": "vault-security-canary",
            "secret": CANARY,
            "tags": tags,
        }),
    )
    .await
    .expect("item.add after a confirmed presence");
    added["id"]
        .as_str()
        .expect("item.add returns the new id")
        .to_owned()
}

async fn apply_policy(broker: &Arc<Broker>, toml: &str) {
    owner(broker, "policy.apply", json!({ "toml": toml }))
        .await
        .expect("policy applied");
}

/// `printenv` is absent from the interpreter list, so a lease may pin it without a build step.
fn printenv() -> PathBuf {
    for candidate in ["/usr/bin/printenv", "/bin/printenv"] {
        let path = Path::new(candidate);
        if path.is_file() {
            return std::fs::canonicalize(path).expect("canonical printenv");
        }
    }
    panic!("printenv is required by the exec tests and was not found");
}

fn exec_purpose(program: &Path, interpreter: bool, argv: Value) -> Value {
    json!({
        "kind": "exec",
        "program_path": program.to_string_lossy(),
        "interpreter": interpreter,
        "argv_template": argv,
        "env_name": "KEYFERRYX_SECRET",
    })
}

fn scan_for(root: &Path, needle: &str) -> Vec<PathBuf> {
    let mut hits = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                stack.push(path);
            } else if file_type.is_file() {
                let Ok(bytes) = std::fs::read(&path) else {
                    continue;
                };
                if bytes
                    .windows(needle.len())
                    .any(|window| window == needle.as_bytes())
                {
                    hits.push(path);
                }
            }
        }
    }
    hits
}

async fn daemon_exchange(server: &Arc<DaemonServer>, request: DaemonRequest) -> DaemonResponse {
    // A real socket pair: the daemon refuses `VaultOwnerV1` to a connection whose process it
    // cannot identify, and the kernel names this test process as the peer of a socket pair.
    let (client, server_side) = tokio::net::UnixStream::pair().expect("socket pair");
    let handler = Arc::clone(server);
    let serving = tokio::spawn(async move { handler.handle_unix_client(server_side).await });
    let (read_half, mut write_half) = client.into_split();
    let mut line = serde_json::to_string(&request).expect("serialize daemon request");
    line.push('\n');
    write_half
        .write_all(line.as_bytes())
        .await
        .expect("write daemon request");
    write_half.flush().await.expect("flush daemon request");
    let mut reply = String::new();
    let read = tokio::time::timeout(STEP, BufReader::new(read_half).read_line(&mut reply)).await;
    serving.abort();
    let _ = serving.await;
    read.expect("daemon answered within bound")
        .expect("read daemon reply");
    serde_json::from_str(reply.trim()).expect("parse daemon reply")
}

/// IS-2: the agent surface has no owner methods at all, so an agent cannot approve itself even
/// with a valid connection to the production agent socket.
#[tokio::test]
async fn agent_socket_refuses_every_owner_method() {
    let isolated = isolated();
    let mut host = start_host(&isolated.home, &isolated.runtime, accepts(8)).await;
    assert!(host.status().ready, "{:?}", host.status());
    let socket = agent_socket(&isolated.runtime);

    for method in [
        "approvals.decide",
        "approvals.list",
        "reveal",
        "policy.apply",
        "policy.show",
        "item.add",
        "item.delete",
        "revoke",
        "session.mint",
        "device.add",
        "import",
    ] {
        let reply = agent_reply(&socket, method, json!({ "approve": true })).await;
        assert_eq!(
            error_code(&reply),
            "METHOD_NOT_AVAILABLE",
            "{method} must not exist on the agent surface: {reply}"
        );
    }

    // A live read-only method proves the refusals above are the method gate, not a dead socket.
    let status = agent_reply(&socket, "status", json!({})).await;
    assert_eq!(result(&status)["ready"], true, "{status}");

    host.stop().await.expect("stop");
}

/// IS-2: an owner operation is refused when the OS presence check denies, and the refusal
/// leaves no item behind. The next test shows the same operation succeeding once presence is
/// confirmed, so presence is isolated as the gate rather than inferred from an error code.
#[tokio::test]
async fn owner_op_with_presence_denied_writes_nothing() {
    let isolated = isolated();
    let mut host = start_host(
        &isolated.home,
        &isolated.runtime,
        vec![Err(PresenceError::Denied)],
    )
    .await;
    let broker = live_broker(&host);

    let denied = owner(
        &broker,
        "item.add",
        json!({ "kind": "api_key", "title": "denied", "secret": CANARY }),
    )
    .await;
    assert!(
        denied.is_err(),
        "a denied presence check must refuse the owner operation"
    );

    let store = broker.store_for_test().expect("store");
    assert!(
        store.list().expect("list").is_empty(),
        "a refused owner operation must not persist an item"
    );
    drop(store);
    assert_eq!(broker.pending_approvals().expect("pending"), 0);

    host.stop().await.expect("stop");
}

/// IS-2: presence is confirmed per operation and never cached. The first call is confirmed and
/// succeeds; the next is denied and must fail, even though the first approval just happened.
#[tokio::test]
async fn owner_presence_is_required_for_every_operation() {
    let isolated = isolated();
    let mut host = start_host(
        &isolated.home,
        &isolated.runtime,
        vec![Ok(PresenceMethod::Scripted), Err(PresenceError::Denied)],
    )
    .await;
    let broker = live_broker(&host);

    let id = add_item(&broker, &[]).await;
    let refused = owner(&broker, "reveal", json!({ "id": id })).await;
    assert!(
        refused.is_err(),
        "a second owner operation must ask again instead of reusing the first confirmation"
    );
    host.stop().await.expect("stop");

    // The confirmed path returns the value, so the refusal above is presence, not a broken reveal.
    let mut host = start_host(&isolated.home, &isolated.runtime, accepts(4)).await;
    let broker = live_broker(&host);
    let revealed = owner(&broker, "reveal", json!({ "id": id }))
        .await
        .expect("reveal after a confirmed presence");
    assert_eq!(revealed["secret"], CANARY);
    host.stop().await.expect("stop");
}

/// IS-2: approving a pending lease through the production owner route needs presence for the
/// decision itself. With presence denied at decision time the approval fails, no lease reaches
/// the agent, and the request stays parked until the owner rejects it.
#[tokio::test]
async fn owner_approval_with_presence_denied_issues_no_lease() {
    let isolated = isolated();
    // The first confirmation adds the item; the second is the decision and is denied.
    let mut host = start_host(
        &isolated.home,
        &isolated.runtime,
        vec![Ok(PresenceMethod::Scripted), Err(PresenceError::Denied)],
    )
    .await;
    let broker = live_broker(&host);
    let item = add_item(&broker, &[]).await;
    let socket = agent_socket(&isolated.runtime);

    // No policy is applied, so the request parks on an owner decision.
    let pending_socket = socket.clone();
    let item_for_request = item.clone();
    let mut in_flight = tokio::spawn(async move {
        agent_reply(
            &pending_socket,
            "request_lease",
            json!({
                "item": item_for_request,
                "purpose": { "kind": "browser_fill", "origin": "https://example.test" },
            }),
        )
        .await
    });
    let approval = wait_pending(&broker).await;

    let decided = owner(
        &broker,
        "approvals.decide",
        json!({ "approval_id": approval.to_string(), "approve": true }),
    )
    .await;
    assert!(
        decided.is_err(),
        "an approval under denied presence must be refused: {decided:?}"
    );
    assert_eq!(
        broker.pending_approvals().expect("pending"),
        1,
        "a refused approval must leave the request pending, not resolved"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(300), &mut in_flight)
            .await
            .is_err(),
        "the agent must not receive a lease from a refused approval"
    );

    broker
        .owner_decide(approval, false, None, false)
        .await
        .expect_err("a rejection is reported as an error");
    let refused = in_flight.await.expect("in-flight request completes");
    assert_eq!(error_code(&refused), "REJECTED", "{refused}");
    host.stop().await.expect("stop");
}

/// IS-4: a capability the broker never minted resolves to `anonymous`, and policy then denies
/// it. A capability the broker minted for this session resolves to its principal and is
/// allowed, so the denial above is the identity binding and not a blanket refusal.
#[tokio::test]
async fn forged_capability_is_anonymous_and_denied() {
    let isolated = isolated();
    let mut host = start_host(&isolated.home, &isolated.runtime, accepts(8)).await;
    let broker = live_broker(&host);
    let item = add_item(&broker, &[]).await;
    apply_policy(&broker, DENY_ANONYMOUS).await;

    let socket = agent_socket(&isolated.runtime);
    let lease_request = json!({
        "item": item,
        "reason": "capability test",
        "purpose": { "kind": "browser_fill", "origin": "https://example.test" },
    });

    let forged = agent_session(
        &socket,
        vec![
            ("hello", json!({ "capability": "forged-capability" })),
            ("request_lease", lease_request.clone()),
        ],
    )
    .await;
    assert_eq!(
        result(&forged[0])["principal"],
        "anonymous",
        "a capability the broker never minted must not bind a principal: {}",
        forged[0]
    );
    assert_eq!(
        error_code(&forged[1]),
        "DENIED",
        "anonymous must be denied by policy: {}",
        forged[1]
    );

    let minted = broker
        .owner_mint_session_capability("agent:security-suite")
        .expect("mint session capability");
    let bound = agent_session(
        &socket,
        vec![
            ("hello", json!({ "capability": minted })),
            ("request_lease", lease_request),
        ],
    )
    .await;
    assert_eq!(result(&bound[0])["principal"], "agent:security-suite");
    let lease = result(&bound[1]);
    assert!(
        lease["token"]
            .as_str()
            .is_some_and(|token| !token.is_empty()),
        "a minted capability must obtain a lease: {lease}"
    );

    host.stop().await.expect("stop");
}

/// IS-2: editing the stored policy bytes must not widen access. A damaged envelope degrades to
/// the empty policy, which asks the owner instead of allowing, and the integrity event is
/// reported so the UI can show it.
#[tokio::test]
async fn tampered_policy_envelope_degrades_to_ask_not_allow() {
    let isolated = isolated();
    let mut host = start_host(&isolated.home, &isolated.runtime, accepts(8)).await;
    let broker = live_broker(&host);
    let item = add_item(&broker, &[]).await;
    apply_policy(&broker, ALLOW_ALL).await;

    // With the signed policy in place the lease is issued without an approval.
    let socket = agent_socket(&isolated.runtime);
    let allowed = agent_reply(
        &socket,
        "request_lease",
        json!({
            "item": item,
            "purpose": { "kind": "browser_fill", "origin": "https://example.test" },
        }),
    )
    .await;
    assert!(
        result(&allowed)["token"].as_str().is_some(),
        "the applied policy must allow before tampering: {allowed}"
    );

    {
        let mut store = broker.store_for_test().expect("store");
        store
            .set_meta("policy", b"{ not a signed envelope }")
            .expect("tamper policy bytes");
    }

    host.drain_for_handover().await.expect("drain");
    let mut host = start_host(&isolated.home, &isolated.runtime, accepts(8)).await;
    let broker = live_broker(&host);

    let shown = owner(&broker, "policy.show", json!({}))
        .await
        .expect("policy.show");
    assert_eq!(
        shown["integrity"], "malformed_envelope",
        "tampered policy bytes must be reported: {shown}"
    );
    assert_ne!(
        shown["toml"], ALLOW_ALL,
        "a damaged envelope must not serve the applied policy: {shown}"
    );

    // A tampered policy must park on an owner decision, never auto-allow.
    let pending_socket = socket.clone();
    let item_for_request = item.clone();
    let mut in_flight = tokio::spawn(async move {
        agent_reply(
            &pending_socket,
            "request_lease",
            json!({
                "item": item_for_request,
                "purpose": { "kind": "browser_fill", "origin": "https://example.test" },
            }),
        )
        .await
    });
    let approval = wait_pending(&broker).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(300), &mut in_flight)
            .await
            .is_err(),
        "a tampered policy must not issue a lease without an owner decision"
    );
    broker
        .owner_decide(approval, false, None, false)
        .await
        .expect_err("a rejection is reported as an error");
    let refused = in_flight.await.expect("in-flight request completes");
    assert_eq!(error_code(&refused), "REJECTED", "{refused}");

    host.stop().await.expect("stop");
}

/// IS-2: editing `leases.json` must fail closed. The signed state file detects the damage,
/// revokes everything, and a token issued before the edit stops working.
#[tokio::test]
async fn tampered_lease_state_fails_closed_after_restart() {
    let isolated = isolated();
    let mut host = start_host(&isolated.home, &isolated.runtime, accepts(8)).await;
    let broker = live_broker(&host);
    let item = add_item(&broker, &[]).await;
    apply_policy(&broker, ALLOW_ALL).await;

    let socket = agent_socket(&isolated.runtime);
    let granted = agent_reply(
        &socket,
        "request_lease",
        json!({
            "item": item,
            "purpose": exec_purpose(&printenv(), false, json!([{ "Literal": "KEYFERRYX_SECRET" }])),
        }),
    )
    .await;
    let token = result(&granted)["token"]
        .as_str()
        .expect("exec lease token")
        .to_owned();

    host.drain_for_handover().await.expect("drain");
    std::fs::write(isolated.home.join("leases.json"), b"{ damaged }").expect("tamper leases");

    let mut host = start_host(&isolated.home, &isolated.runtime, accepts(8)).await;
    let broker = live_broker(&host);
    let socket = agent_socket(&isolated.runtime);
    let replayed = agent_reply(&socket, "exec", json!({ "lease_token": token })).await;
    assert_eq!(
        error_code(&replayed),
        "LEASE_FAILED",
        "a token from a damaged lease state must not execute: {replayed}"
    );

    let audit = owner(&broker, "audit.verify", json!({}))
        .await
        .expect("audit.verify");
    assert!(
        audit["entries"].as_u64().unwrap_or(0) >= 2,
        "the audit chain must stay verifiable across the restart: {audit}"
    );
    host.stop().await.expect("stop");
}

/// IS-6: exactly one broker writes at a time. A second host in the same home is refused and
/// leaves the first untouched; a handover increments the epoch once, keeps one audit chain, and
/// a lease issued before the handover still executes after it.
#[tokio::test]
async fn handover_keeps_one_writer_one_audit_chain_and_leases() {
    let isolated = isolated();
    let mut first = start_host(&isolated.home, &isolated.runtime, accepts(8)).await;
    assert!(first.status().ready, "{:?}", first.status());
    let epoch = first.status().writer_epoch;
    let broker = live_broker(&first);
    let item = add_item(&broker, &[]).await;
    apply_policy(&broker, ALLOW_ALL).await;

    let other_runtime = isolated.runtime.join("other");
    std::fs::create_dir_all(&other_runtime).expect("other runtime");
    let second = start_host(&isolated.home, &other_runtime, accepts(1)).await;
    assert_eq!(
        second.status().code,
        Some(VaultBrokerErrorCode::BrokerBusy),
        "a second broker in the same home must be refused: {:?}",
        second.status()
    );
    assert!(first.status().ready, "the first broker must be untouched");
    assert_eq!(first.status().writer_epoch, epoch);

    let socket = agent_socket(&isolated.runtime);
    let granted = agent_reply(
        &socket,
        "request_lease",
        json!({
            "item": item,
            "purpose": exec_purpose(&printenv(), false, json!([{ "Literal": "KEYFERRYX_SECRET" }])),
        }),
    )
    .await;
    let token = result(&granted)["token"]
        .as_str()
        .expect("exec lease token")
        .to_owned();

    first.drain_for_handover().await.expect("drain");
    assert!(!first.status().ready);
    assert!(
        tokio::net::UnixStream::connect(&socket).await.is_err(),
        "a drained broker must refuse new agent connections"
    );

    let mut successor = start_host(&isolated.home, &isolated.runtime, accepts(8)).await;
    assert!(successor.status().ready, "{:?}", successor.status());
    assert_eq!(
        successor.status().writer_epoch,
        epoch + 1,
        "one handover must increment the writer epoch exactly once"
    );
    let successor_broker = live_broker(&successor);

    let executed = agent_reply(&socket, "exec", json!({ "lease_token": token })).await;
    let output = result(&executed);
    assert_eq!(output["exit_code"], 0, "{executed}");
    assert!(
        output["stdout"]
            .as_str()
            .is_some_and(|text| text.contains("[REDACTED:")),
        "the successor must run a lease issued before the handover: {executed}"
    );

    let audit = owner(&successor_broker, "audit.verify", json!({}))
        .await
        .expect("audit.verify");
    assert!(
        audit["entries"].as_u64().unwrap_or(0) >= 4,
        "both generations must write one chain: {audit}"
    );
    let tail = owner(&successor_broker, "audit.tail", json!({ "n": 200 }))
        .await
        .expect("audit.tail");
    let starts = tail
        .as_array()
        .expect("audit tail array")
        .iter()
        .filter(|line| {
            line.as_str()
                .is_some_and(|line| line.contains("broker_started"))
        })
        .count();
    assert_eq!(
        starts, 2,
        "each generation must appear exactly once in the single chain, got {starts}: {tail}"
    );

    successor.stop().await.expect("stop");
}

/// IS-2: after a revoke, a token that was valid before it must not execute. The refusal comes
/// from the signed lease state, not from the token's own contents.
#[tokio::test]
async fn revoked_lease_token_cannot_be_replayed() {
    let isolated = isolated();
    let mut host = start_host(&isolated.home, &isolated.runtime, accepts(8)).await;
    let broker = live_broker(&host);
    let item = add_item(&broker, &[]).await;
    apply_policy(&broker, ALLOW_ALL).await;

    let socket = agent_socket(&isolated.runtime);
    let granted = agent_reply(
        &socket,
        "request_lease",
        json!({
            "item": item,
            "purpose": exec_purpose(&printenv(), false, json!([{ "Literal": "KEYFERRYX_SECRET" }])),
        }),
    )
    .await;
    let token = result(&granted)["token"]
        .as_str()
        .expect("exec lease token")
        .to_owned();

    let before = agent_reply(&socket, "exec", json!({ "lease_token": token.clone() })).await;
    assert_eq!(result(&before)["exit_code"], 0, "{before}");

    owner(&broker, "revoke", json!({ "target": "all" }))
        .await
        .expect("revoke all");

    let after = agent_reply(&socket, "exec", json!({ "lease_token": token })).await;
    assert_eq!(
        error_code(&after),
        "LEASE_FAILED",
        "a revoked token must not be replayable: {after}"
    );
    host.stop().await.expect("stop");
}

/// IS-1/IS-3: the value reaches only the pinned program, in the leased variable; output is
/// redacted and the child environment is cleared apart from the minimal set. A shell is refused
/// at lease time, directly and behind a symlink, unless the owner approved an interpreter.
#[tokio::test]
async fn exec_delivers_the_secret_only_to_the_pinned_program() {
    let isolated = isolated();
    let mut host = start_host(&isolated.home, &isolated.runtime, accepts(8)).await;
    let broker = live_broker(&host);
    let item = add_item(&broker, &[]).await;
    apply_policy(&broker, ALLOW_ALL).await;
    let socket = agent_socket(&isolated.runtime);
    let program = printenv();

    let granted = agent_reply(
        &socket,
        "request_lease",
        json!({
            "item": item,
            "purpose": exec_purpose(&program, false, json!([{ "Literal": "KEYFERRYX_SECRET" }])),
        }),
    )
    .await;
    let token = result(&granted)["token"]
        .as_str()
        .expect("token")
        .to_owned();
    let printed = agent_reply(&socket, "exec", json!({ "lease_token": token })).await;
    let stdout = result(&printed)["stdout"]
        .as_str()
        .expect("stdout")
        .to_owned();
    assert!(
        stdout.contains("[REDACTED:"),
        "the echoed value must be redacted: {printed}"
    );
    assert!(
        !stdout.contains(CANARY),
        "the raw value must never reach the agent: {printed}"
    );

    let granted = agent_reply(
        &socket,
        "request_lease",
        json!({ "item": item, "purpose": exec_purpose(&program, false, json!([])) }),
    )
    .await;
    let token = result(&granted)["token"]
        .as_str()
        .expect("token")
        .to_owned();
    let dumped = agent_reply(&socket, "exec", json!({ "lease_token": token })).await;
    let stdout = result(&dumped)["stdout"]
        .as_str()
        .expect("stdout")
        .to_owned();
    let names: BTreeSet<&str> = stdout
        .lines()
        .filter_map(|line| line.split_once('=').map(|(name, _)| name))
        .collect();
    let allowed: BTreeSet<&str> = ["PATH", "HOME", "LANG", "TERM", "KEYFERRYX_SECRET"]
        .into_iter()
        .collect();
    assert!(
        names.is_subset(&allowed),
        "the child must not inherit the daemon environment: {:?}",
        names.difference(&allowed).collect::<Vec<_>>()
    );
    assert!(
        names.contains("KEYFERRYX_SECRET"),
        "the leased variable must be present: {names:?}"
    );
    assert!(
        !stdout.contains(CANARY),
        "the dump must be redacted: {dumped}"
    );

    let shell = std::fs::canonicalize("/bin/sh").expect("canonical sh");
    let refused = agent_reply(
        &socket,
        "request_lease",
        json!({ "item": item, "purpose": exec_purpose(&shell, false, json!([])) }),
    )
    .await;
    assert_eq!(
        error_code(&refused),
        "LEASE_FAILED",
        "a shell must not be leased without an owner interpreter approval: {refused}"
    );

    let disguised = isolated.home.join("not-a-shell");
    std::os::unix::fs::symlink(&shell, &disguised).expect("symlink shell");
    let refused = agent_reply(
        &socket,
        "request_lease",
        json!({ "item": item, "purpose": exec_purpose(&disguised, false, json!([])) }),
    )
    .await;
    assert_eq!(
        error_code(&refused),
        "LEASE_FAILED",
        "a symlinked shell must be refused: {refused}"
    );

    // Claiming `interpreter: true` does not grant one; it parks on an owner decision.
    let pending_socket = socket.clone();
    let item_for_request = item.clone();
    let shell_for_request = shell.clone();
    let mut in_flight = tokio::spawn(async move {
        agent_reply(
            &pending_socket,
            "request_lease",
            json!({
                "item": item_for_request,
                "purpose": exec_purpose(&shell_for_request, true, json!([])),
            }),
        )
        .await
    });
    let approval = wait_pending(&broker).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(300), &mut in_flight)
            .await
            .is_err(),
        "an interpreter request must wait for the owner, not receive a lease"
    );
    broker
        .owner_decide(approval, false, None, false)
        .await
        .expect_err("a rejection is reported as an error");
    let refused = in_flight.await.expect("in-flight request completes");
    assert_eq!(error_code(&refused), "REJECTED", "{refused}");

    host.stop().await.expect("stop");
}

/// IS-3: an exec lease pins the program bytes seen when it was issued. Rewriting the pinned file
/// after the lease is issued must refuse execution. The same lease runs the untouched program
/// first, so the refusal is the swap and not a broken lease.
#[tokio::test]
async fn exec_refuses_pinned_program_rewritten_after_lease() {
    let isolated = isolated();
    let mut host = start_host(&isolated.home, &isolated.runtime, accepts(8)).await;
    let broker = live_broker(&host);
    let item = add_item(&broker, &[]).await;
    apply_policy(&broker, ALLOW_ALL).await;
    let socket = agent_socket(&isolated.runtime);

    let bin = isolated.root.path().join("bin");
    std::fs::create_dir_all(&bin).expect("bin dir");
    let copied = bin.join("printenv");
    std::fs::copy(printenv(), &copied).expect("copy printenv");
    let program = std::fs::canonicalize(&copied).expect("canonical copy");

    let granted = agent_reply(
        &socket,
        "request_lease",
        json!({ "item": item, "purpose": exec_purpose(&program, false, json!([])) }),
    )
    .await;
    let token = result(&granted)["token"]
        .as_str()
        .expect("token")
        .to_owned();
    let ran = agent_reply(&socket, "exec", json!({ "lease_token": token })).await;
    result(&ran);

    let mut bytes = std::fs::read(&program).expect("read pinned program");
    bytes.extend_from_slice(b"\0swapped-after-approval");
    std::fs::write(&program, bytes).expect("rewrite pinned program");

    let refused = agent_reply(&socket, "exec", json!({ "lease_token": token })).await;
    assert_eq!(
        error_code(&refused),
        "PROGRAM_CHANGED",
        "a program rewritten after approval must not run: {refused}"
    );
    host.stop().await.expect("stop");
}

/// IS-12: the HTTP lease injects one header for one allowlisted host. A foreign host, an
/// insecure scheme, and an attempt to set the leased header are all refused before any network
/// exchange happens.
#[tokio::test]
async fn http_lease_refuses_foreign_host_and_header_override_without_network() {
    let isolated = isolated();
    let mut host = start_host(&isolated.home, &isolated.runtime, accepts(8)).await;
    let broker = live_broker(&host);
    let item = add_item(&broker, &[]).await;
    apply_policy(&broker, ALLOW_ALL).await;
    let socket = agent_socket(&isolated.runtime);

    let granted = agent_reply(
        &socket,
        "request_lease",
        json!({
            "item": item,
            "purpose": {
                "kind": "http",
                "host_allow": ["api.example.test"],
                "header_name": "Authorization",
            },
        }),
    )
    .await;
    let token = result(&granted)["token"]
        .as_str()
        .expect("token")
        .to_owned();

    let foreign = agent_reply(
        &socket,
        "http_request",
        json!({
            "lease_token": token,
            "method": "GET",
            "url": "https://evil.example.test/collect",
        }),
    )
    .await;
    assert_eq!(
        error_code(&foreign),
        "HOST_NOT_ALLOWED",
        "a host outside the lease allowlist must be refused: {foreign}"
    );

    let insecure = agent_reply(
        &socket,
        "http_request",
        json!({
            "lease_token": token,
            "method": "GET",
            "url": "http://api.example.test/",
        }),
    )
    .await;
    assert_eq!(
        error_code(&insecure),
        "INSECURE_SCHEME",
        "plain http must be refused outside loopback: {insecure}"
    );

    let override_attempt = agent_reply(
        &socket,
        "http_request",
        json!({
            "lease_token": token,
            "method": "GET",
            "url": "https://api.example.test/",
            "headers": { "authorization": "Bearer attacker-chosen" },
        }),
    )
    .await;
    assert_eq!(
        error_code(&override_attempt),
        "FORBIDDEN_HEADER_OVERRIDE",
        "the agent must not be able to set the leased header: {override_attempt}"
    );

    host.stop().await.expect("stop");
}

/// Reads one HTTP/1.1 request (head plus `content-length` body) and answers 200.
async fn capture_one_request(listener: tokio::net::TcpListener) -> String {
    let (mut stream, _) = listener.accept().await.expect("accept");
    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let read = stream.read(&mut chunk).await.expect("read request");
        raw.extend_from_slice(&chunk[..read]);
        let text = String::from_utf8_lossy(&raw);
        if let Some(end) = text.find("\r\n\r\n") {
            let length = text[..end]
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(name, _)| name.trim().eq_ignore_ascii_case("content-length"))
                .map_or(0, |(_, value)| {
                    value.trim().parse::<usize>().expect("length")
                });
            if raw.len() >= end + 4 + length {
                break;
            }
        }
        assert!(
            read > 0,
            "connection closed before the request was complete"
        );
    }
    stream
        .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok")
        .await
        .expect("write response");
    String::from_utf8(raw).expect("utf-8 request")
}

/// IS-12: an HTTP body is sent literally. A `{{secret}}` placeholder in the agent's body must
/// reach the server as those bytes; the value travels only in the leased header, which the
/// server also checks so the exchange is proven to have carried the lease.
#[tokio::test]
async fn http_body_placeholder_is_sent_literally() {
    let isolated = isolated();
    let mut host = start_host(&isolated.home, &isolated.runtime, accepts(8)).await;
    let broker = live_broker(&host);
    let item = add_item(&broker, &[]).await;
    apply_policy(&broker, ALLOW_ALL).await;
    let socket = agent_socket(&isolated.runtime);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let port = listener.local_addr().expect("addr").port();
    let server = tokio::spawn(capture_one_request(listener));

    let granted = agent_reply(
        &socket,
        "request_lease",
        json!({
            "item": item,
            "purpose": {
                "kind": "http",
                "host_allow": ["127.0.0.1"],
                "header_name": "Authorization",
            },
        }),
    )
    .await;
    let token = result(&granted)["token"]
        .as_str()
        .expect("token")
        .to_owned();
    let reply = agent_reply(
        &socket,
        "http_request",
        json!({
            "lease_token": token,
            "method": "POST",
            "url": format!("http://127.0.0.1:{port}/echo"),
            "body": "{{secret}}",
        }),
    )
    .await;
    assert_eq!(result(&reply)["status"], 200, "{reply}");

    let request = tokio::time::timeout(STEP, server)
        .await
        .expect("request captured within bound")
        .expect("capture task");
    let (head, body) = request.split_once("\r\n\r\n").expect("request head");
    assert!(
        head.lines()
            .any(|line| line.eq_ignore_ascii_case(&format!("authorization: {CANARY}"))),
        "the leased header must carry the value"
    );
    assert!(
        !body.contains(CANARY),
        "the value must never be templated into the request body"
    );
    assert_eq!(body, "{{secret}}", "the body must be sent literally");
    host.stop().await.expect("stop");
}

/// IS-1: after a full flow the value exists only inside the encrypted store. The scanner is
/// proved non-vacuous by finding a planted control copy first; then the broker home (including
/// the transcript root an agent transcript writer uses) and the daemon runtime must be clean.
#[tokio::test]
async fn no_canary_reaches_disk_or_transcript_roots() {
    let isolated = isolated();

    // A planted copy must be found, otherwise a clean result proves nothing.
    let control = isolated.root.path().join("control");
    std::fs::create_dir_all(&control).expect("control dir");
    std::fs::write(control.join("leak.txt"), CANARY).expect("planted leak");
    assert_eq!(
        scan_for(&control, CANARY).len(),
        1,
        "the scanner must detect a planted copy"
    );

    // `transcript_path_in` searches one level of session subdirectories, so the fixture must
    // mirror that layout for the assertion below to mean anything.
    let sessions = isolated.home.join(".omo").join("agent").join("sessions");
    let session_dir = sessions.join("workspace-slug");
    std::fs::create_dir_all(&session_dir).expect("sessions root");
    std::fs::write(
        session_dir.join("2026-01-01_session-1.jsonl"),
        "{\"role\":\"user\"}\n",
    )
    .expect("session file");
    assert!(
        ferryx_lib::agent_transcript::transcript_path_in(&sessions, "session-1").is_some(),
        "the transcript root must be the one the transcript reader resolves"
    );

    let mut host = start_host(&isolated.home, &isolated.runtime, accepts(8)).await;
    let broker = live_broker(&host);
    let item = add_item(&broker, &[]).await;
    apply_policy(&broker, ALLOW_ALL).await;
    let socket = agent_socket(&isolated.runtime);
    let granted = agent_reply(
        &socket,
        "request_lease",
        json!({
            "item": item,
            "purpose": exec_purpose(&printenv(), false, json!([{ "Literal": "KEYFERRYX_SECRET" }])),
        }),
    )
    .await;
    let token = result(&granted)["token"]
        .as_str()
        .expect("token")
        .to_owned();
    let executed = agent_reply(&socket, "exec", json!({ "lease_token": token })).await;
    assert_eq!(result(&executed)["exit_code"], 0, "{executed}");

    for reply in [&granted, &executed] {
        assert!(
            !reply.to_string().contains(CANARY),
            "no agent reply may carry the value: {reply}"
        );
    }

    host.stop().await.expect("stop");

    let hits = scan_for(&isolated.home, CANARY);
    assert!(
        hits.is_empty(),
        "the value must not reach the broker home, its database, the transcript root, or the \
         agent runtime directory: {hits:?}"
    );
    let hits = scan_for(&isolated.runtime, CANARY);
    assert!(
        hits.is_empty(),
        "the value must not reach the daemon runtime directory: {hits:?}"
    );
}

/// IS-2: the daemon's `VaultOwnerV1` route has no local fallback. With no broker holding the
/// writer lock, an owner operation is refused as unavailable (retryable) and readiness reports
/// not-ready, instead of being served by the daemon process.
#[tokio::test]
async fn daemon_owner_route_has_no_local_fallback() {
    let root = tempfile::tempdir().expect("tempdir");
    let server = Arc::new(DaemonServer::new_with_paths(
        Some(root.path().join("config")),
        Some(root.path().join("auth")),
    ));

    match daemon_exchange(&server, DaemonRequest::VaultStatusV1).await {
        DaemonResponse::VaultStatusV1Ok { status } => {
            assert!(!status.ready, "no broker is published yet: {status:?}");
            assert_eq!(status.code, Some(VaultBrokerErrorCode::BrokerUnavailable));
            assert_eq!(status.writer_epoch, 0);
        }
        other => panic!("expected VaultStatusV1Ok, got {other:?}"),
    }

    let reply = daemon_exchange(
        &server,
        DaemonRequest::VaultOwnerV1 {
            op: json!({
                "method": "reveal",
                "params": { "id": "00000000-0000-0000-0000-000000000000" },
            }),
        },
    )
    .await;
    match reply {
        DaemonResponse::Error { code, details, .. } => {
            assert_eq!(
                code.as_deref(),
                Some("BROKER_UNAVAILABLE"),
                "an unowned owner operation must be refused as unavailable"
            );
            assert_eq!(
                details.as_ref().and_then(|value| value["retry"].as_bool()),
                Some(true),
                "the client must be told to retry rather than act unowned"
            );
        }
        other => panic!("expected an error reply, got {other:?}"),
    }
}

/// Plan task 22 acceptance: an agent on a pane requests a lease on a cloud-host-tagged item.
/// The internal cloud-host rule must not auto-allow a pane principal; the request parks as an
/// owner ask/pending approval and the secret never appears on the agent surface.
#[tokio::test]
async fn cloud_host_tagged_item_lease_from_pane_asks_and_never_returns_secret() {
    let isolated = isolated();
    let mut host = start_host(&isolated.home, &isolated.runtime, accepts(8)).await;
    let broker = live_broker(&host);

    // The internal cloud-host rule exists for the daemon's own principal; it must not grant a
    // pane agent. Installing it alone leaves other principals at default ask.
    ferryx_lib::vault::cloud_secrets::ensure_internal_rule(broker.as_ref())
        .expect("install internal cloud rule");

    let item = add_item(&broker, &["cloud-host", "daytona"]).await;
    let principal = ferryx_lib::vault::session_principal(Some("ws-cloud"), "pane-1");
    let capability = broker
        .owner_mint_session_capability(&principal)
        .expect("mint session capability");
    let socket = agent_socket(&isolated.runtime);

    // The capability binds the principal for the connection that presented it, so the lease is
    // requested on that same connection; a fresh connection would run as `anonymous`.
    let pending_socket = socket.clone();
    let item_for_request = item.clone();
    let in_flight = tokio::spawn(async move {
        let mut replies = agent_session(
            &pending_socket,
            vec![
                ("hello", json!({ "capability": capability })),
                (
                    "request_lease",
                    json!({
                        "item": item_for_request,
                        "reason": "cloud-host ask test",
                        "purpose": { "kind": "browser_fill", "origin": "https://example.test" },
                    }),
                ),
            ],
        )
        .await;
        let hello = replies.remove(0);
        (hello, replies.remove(0))
    });

    let approval = wait_pending(&broker).await;
    let pending = broker.owner_approvals_list().expect("list approvals");
    assert!(
        pending.iter().any(|info| {
            info.id == approval
                && info.principal == principal
                && info.item_id.as_ref().map(ToString::to_string).as_deref() == Some(item.as_str())
        }),
        "cloud-host lease from pane agent must park as pending owner approval: {pending:?}"
    );
    assert!(
        !in_flight.is_finished(),
        "cloud-host item must not be auto-allowed for a pane principal; request should still be pending"
    );

    broker
        .owner_decide(approval, false, None, false)
        .await
        .expect_err("rejection is reported as an error");
    let (hello, refused) = in_flight.await.expect("in-flight request completes");
    assert_eq!(
        result(&hello)["principal"],
        principal.as_str(),
        "minted capability must bind the pane principal"
    );
    assert_eq!(error_code(&refused), "REJECTED", "{refused}");
    assert!(
        !refused.to_string().contains(CANARY),
        "agent reply must never contain the secret: {refused}"
    );

    host.stop().await.expect("stop");
}
