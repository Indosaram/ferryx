//! End-to-end broker tests over real local sockets.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

#[cfg(target_os = "linux")]
use keyferryx_core::identity::{load_for_broker, Identity};
use keyferryx_core::identity::{DeviceId, FileStore, MemoryStore};
#[cfg(unix)]
use keyferryx_core::lease::{LeaseError, LeasePurpose};
#[cfg(target_os = "linux")]
use keyferryx_core::policy::apply_policy_toml;
#[cfg(unix)]
use keyferryx_core::presence::PresenceError;
use keyferryx_core::presence::{PresenceMethod, ScriptedPresence};
#[cfg(unix)]
use keyferryx_core::service::owner::{ItemInput, RevokeTarget};
#[cfg(unix)]
use keyferryx_core::service::BrokerError;
use keyferryx_core::service::{Broker, BrokerConfig, Envelope};
#[cfg(target_os = "linux")]
use keyferryx_core::store::Store;
#[cfg(unix)]
use keyferryx_core::store::{ItemId, ItemKind};
#[cfg(target_os = "linux")]
use rusqlite::Connection;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::time::timeout;

const STEP: Duration = Duration::from_secs(5);

#[cfg(unix)]
#[test]
fn unapproved_interpreter_lease_issue_is_refused() {
    // Given a pinned shell with no explicit owner acknowledgement.
    let result = LeasePurpose::exec(keyferryx_core::lease::ExecLeaseInput {
        program_path: PathBuf::from("/bin/sh"),
        argv_template: vec![],
        env_name: "KEYFERRYX_SECRET".to_owned(),
        interpreter_approved: false,
    });
    // When / Then issuance itself refuses the purpose.
    assert!(matches!(result, Err(LeaseError::InterpreterNotApproved)));
}

#[cfg(unix)]
#[tokio::test]
async fn owner_issued_lease_carries_a_pinned_exec_that_agents_cannot_request() {
    // Given: an owner-authored pinned exec over a non-interpreter program.
    let harness = Harness::with_config(accepting(), Duration::from_secs(2));
    let id = ItemId::try_from("55555555-5555-4555-8555-555555555555".to_owned()).expect("item id");
    harness
        .broker
        .owner_item_add(&ItemInput {
            id: Some(id.clone()),
            kind: ItemKind::ApiKey,
            title: "exec target".into(),
            username: None,
            secret: "hidden".into(),
            origin: None,
            tags: vec!["exec".to_owned()],
        })
        .expect("add item");
    let program = std::fs::canonicalize("/bin/echo").expect("canonical echo");
    let purpose =
        keyferryx_core::lease::LeasePurpose::exec(keyferryx_core::lease::ExecLeaseInput {
            program_path: program,
            argv_template: Vec::new(),
            env_name: "KEYFERRYX_SECRET".to_owned(),
            interpreter_approved: false,
        })
        .expect("validated exec purpose");
    // When: the owner issues it through the presence-gated owner API.
    let grant = harness
        .broker
        .owner_issue_lease(&id, "agent:cli:exec", &purpose, false)
        .expect("owner issues the lease");
    // Then: the token verifies with that purpose bound and the item readable.
    let store = harness.broker.store_for_test().expect("store");
    let leases = harness
        .broker
        .lease_state_for_test(&store)
        .expect("lease state");
    let verified = keyferryx_core::lease::decode_verified(&grant.token, &leases)
        .expect("issued token verifies and is registered");
    assert!(matches!(
        verified.purpose,
        keyferryx_core::lease::Purpose::Exec { .. }
    ));
    assert_eq!(verified.item_id.to_string(), id.to_string());
    assert_eq!(verified.principal, "agent:cli:exec");
    harness.broker.shutdown().await.expect("shutdown");
}

/// A host deciding for another machine gets the same verdict the applied policy gives: the
/// verified policy, not the stored envelope text that `policy.show` returns.
#[cfg(unix)]
#[tokio::test]
async fn evaluate_policy_uses_the_applied_signed_policy() {
    let harness = Harness::with_config(accepting(), Duration::from_secs(2));
    let request = keyferryx_core::policy::PolicyRequest {
        principal: "ferryx:remote:machine-b".to_owned(),
        machine: "machine-b".to_owned(),
        item_id: uuid::Uuid::new_v4(),
        item_tags: Vec::new(),
        purpose_kind: keyferryx_core::policy::PolicyPurposeKind::Exec,
        is_interpreter_exec: false,
    };
    // No rule yet: the engine asks.
    assert!(matches!(
        harness.broker.evaluate_policy(&request).expect("evaluate"),
        keyferryx_core::policy::PolicyDecision::Ask { .. }
    ));
    harness
        .broker
        .owner_policy_apply(
            "[[rule]]\nmatch = { principal = \"*\", machine = \"*\", item = \"*\", purpose = \"*\" }\naction = \"allow\"\nttl = \"1h\"\nmax_uses = 32\n",
        )
        .expect("apply allow policy");
    assert!(matches!(
        harness.broker.evaluate_policy(&request).expect("evaluate"),
        keyferryx_core::policy::PolicyDecision::Allow { max_uses: 32, .. }
    ));
    harness.broker.shutdown().await.expect("shutdown");
}

#[cfg(unix)]
#[tokio::test]
async fn owner_issue_lease_requires_presence_and_refuses_unacknowledged_interpreter() {
    // Given: a broker that approves both seeding writes (item add and policy apply are each
    // presence-gated) and then denies presence for the issuance itself.
    let presence = Arc::new(ScriptedPresence::new(
        std::iter::repeat_with(|| Ok(PresenceMethod::Scripted))
            .take(2)
            .chain(std::iter::repeat_with(|| Err(PresenceError::Denied)).take(8)),
    ));
    let harness = Harness::with_config(presence, Duration::from_secs(2));
    let id = ItemId::try_from("66666666-6666-4666-8666-666666666666".to_owned()).expect("item id");
    harness
        .broker
        .owner_item_add(&ItemInput {
            id: Some(id.clone()),
            kind: ItemKind::Note,
            title: "target".into(),
            username: None,
            secret: "hidden".into(),
            origin: None,
            tags: Vec::new(),
        })
        .expect("add item");
    let purpose = keyferryx_core::lease::Purpose::SshAskpass {
        host: "git.example.test".to_owned(),
    };
    harness
        .broker
        .owner_policy_apply(
            r#"
[[rule]]
match = { principal = "*", machine = "*", item = "*", purpose = "ssh" }
action = "allow"
ttl = "15m"
max_uses = 2
"#,
        )
        .expect("policy allows ssh");
    // When: issuance is attempted without a successful presence check.
    let error = harness
        .broker
        .owner_issue_lease(&id, "agent:cli:ssh", &purpose, false)
        .expect_err("presence denial must block issuance");
    // Then: it fails closed before any token exists.
    assert!(matches!(error, BrokerError::Presence(_)));
    assert!(matches!(
        harness.broker.owner_audit_tail(8),
        Ok(lines) if lines.iter().all(|line| !line.contains("lease_issued"))
    ));
    harness.broker.shutdown().await.expect("shutdown");

    // And an accepting broker still refuses an unacknowledged interpreter.
    let accepting_harness = Harness::with_config(accepting(), Duration::from_secs(2));
    accepting_harness
        .broker
        .owner_item_add(&ItemInput {
            id: Some(id.clone()),
            kind: ItemKind::Note,
            title: "target".into(),
            username: None,
            secret: "hidden".into(),
            origin: None,
            tags: Vec::new(),
        })
        .expect("add item");
    let shell = std::fs::canonicalize("/bin/sh").expect("canonical sh");
    let interpreter =
        keyferryx_core::lease::LeasePurpose::exec(keyferryx_core::lease::ExecLeaseInput {
            program_path: shell,
            argv_template: Vec::new(),
            env_name: "KEYFERRYX_SECRET".to_owned(),
            interpreter_approved: true,
        })
        .expect("interpreter purpose is constructible when acknowledged");
    let error = accepting_harness
        .broker
        .owner_issue_lease(&id, "agent:cli:exec", &interpreter, false)
        .expect_err("unacknowledged interpreter must be refused");
    assert!(matches!(error, BrokerError::InterpreterRefused));
    let acknowledged = accepting_harness
        .broker
        .owner_issue_lease(&id, "agent:cli:exec", &interpreter, true)
        .expect("acknowledged interpreter issues");
    let store = accepting_harness.broker.store_for_test().expect("store");
    let leases = accepting_harness
        .broker
        .lease_state_for_test(&store)
        .expect("lease state");
    let verified = keyferryx_core::lease::decode_verified(&acknowledged.token, &leases)
        .expect("acknowledged token verifies");
    assert!(matches!(
        verified.purpose,
        keyferryx_core::lease::Purpose::Exec {
            interpreter_approved: true,
            ..
        }
    ));
    accepting_harness.broker.shutdown().await.expect("shutdown");
}

fn accepting() -> Arc<ScriptedPresence> {
    Arc::new(ScriptedPresence::new(
        std::iter::repeat_with(|| Ok(PresenceMethod::Scripted)).take(64),
    ))
}

#[cfg(unix)]
fn denying() -> Arc<ScriptedPresence> {
    Arc::new(ScriptedPresence::new(
        std::iter::repeat_with(|| Err(PresenceError::Denied)).take(64),
    ))
}

struct Harness {
    home: PathBuf,
    #[cfg(unix)]
    device: DeviceId,
    broker: Arc<Broker>,
}

impl Harness {
    fn new() -> Self {
        Self::with_presence(accepting())
    }

    fn with_presence(presence: Arc<ScriptedPresence>) -> Self {
        Self::with_config(presence, Duration::from_millis(500))
    }

    fn with_config(presence: Arc<ScriptedPresence>, approval_timeout: Duration) -> Self {
        // Short, because the sockets inside must fit in 104 bytes below the macOS temp folder.
        let home = std::env::temp_dir().join(format!("kfx-b-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&home).expect("create home");
        let device = DeviceId::new();
        let config = if cfg!(target_os = "linux") {
            // The broker identity is created in this test process, so it needs the same
            // explicit fallback opt-in the CLI child gets; otherwise FileStore::new refuses.
            std::env::set_var("KEYFERRYX_ALLOW_FILE_IDENTITY", "1");
            let store = Arc::new(FileStore::new(&home).expect("file identity store"));
            BrokerConfig::new(home.clone(), device, store)
        } else {
            BrokerConfig::new(home.clone(), device, Arc::new(MemoryStore::default()))
        }
        .approval_timeout(approval_timeout)
        .presence_timeout(Duration::from_millis(500))
        .machine_id("test-machine".to_owned());
        let broker = Broker::start(config, presence).expect("broker start");
        Self {
            home,
            #[cfg(unix)]
            device,
            broker,
        }
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

fn request(id: &str, method: &str, params: Value) -> String {
    serde_json::to_string(&Envelope {
        id: id.to_owned(),
        method: method.to_owned(),
        params,
    })
    .expect("serialize request")
}

#[cfg(unix)]
async fn connect(path: &PathBuf) -> tokio::net::UnixStream {
    timeout(STEP, async {
        loop {
            match tokio::net::UnixStream::connect(path).await {
                Ok(stream) => return stream,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    tokio::task::yield_now().await;
                }
                Err(error) => panic!("connect socket: {error}"),
            }
        }
    })
    .await
    .expect("connect within bound")
}

#[cfg(unix)]
async fn roundtrip(path: &PathBuf, lines: &[String]) -> Vec<keyferryx_core::service::Reply> {
    let stream = connect(path).await;
    let (reader, mut writer) = tokio::io::split(stream);
    let mut reader = BufReader::new(reader);
    for line in lines {
        timeout(STEP, writer.write_all(line.as_bytes()))
            .await
            .expect("write within bound")
            .expect("write request");
        timeout(STEP, writer.write_all(b"\n"))
            .await
            .expect("write newline within bound")
            .expect("write newline");
        timeout(STEP, writer.flush())
            .await
            .expect("flush within bound")
            .expect("flush request");
    }
    let mut replies = Vec::new();
    for _ in lines {
        let mut line = String::new();
        timeout(STEP, reader.read_line(&mut line))
            .await
            .expect("reply within bound")
            .expect("read reply");
        replies.push(serde_json::from_str(&line).expect("parse reply"));
    }
    replies
}

fn error_code(reply: &keyferryx_core::service::Reply) -> &str {
    reply
        .error
        .as_ref()
        .expect("expected error reply")
        .code
        .as_str()
}

#[cfg(unix)]
fn result(reply: &keyferryx_core::service::Reply) -> &Value {
    reply.result.as_ref().expect("expected result reply")
}

#[cfg(unix)]
async fn auto_approve_once(broker: Arc<Broker>) {
    for _ in 0..100 {
        let approvals = broker.owner_approvals_list().expect("list approvals");
        if let Some(approval) = approvals.first() {
            broker
                .owner_decide(approval.id, true, None, false)
                .await
                .expect("decide approval");
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("approval never became pending");
}

fn exchange_lines(reply_lines: Vec<String>, count: usize) -> Vec<keyferryx_core::service::Reply> {
    assert_eq!(reply_lines.len(), count);
    reply_lines
        .into_iter()
        .map(|line| serde_json::from_str(&line).expect("parse reply"))
        .collect()
}

async fn tcp_exchange(
    stream: tokio::net::TcpStream,
    lines: &[String],
) -> Vec<keyferryx_core::service::Reply> {
    let (reader, mut writer) = tokio::io::split(stream);
    let mut reader = BufReader::new(reader);
    let mut replies = Vec::new();
    for line in lines {
        let mut request = line.clone();
        request.push('\n');
        timeout(STEP, writer.write_all(request.as_bytes()))
            .await
            .expect("write within bound")
            .expect("write request");
        timeout(STEP, writer.flush())
            .await
            .expect("flush within bound")
            .expect("flush request");
        let mut reply = String::new();
        timeout(STEP, reader.read_line(&mut reply))
            .await
            .expect("reply within bound")
            .expect("read reply");
        replies.push(reply);
    }
    exchange_lines(replies, lines.len())
}

#[cfg(unix)]
async fn listeners(harness: &Harness) -> tokio::task::JoinSet<()> {
    let endpoints = keyferryx_core::service::default_endpoints(&harness.home).expect("endpoints");
    timeout(
        STEP,
        keyferryx_core::service::start_all(Arc::clone(&harness.broker), endpoints),
    )
    .await
    .expect("start within bound")
    .expect("start listeners")
}

async fn tcp_harness(
    expected_token: String,
) -> (
    Harness,
    tokio::net::TcpStream,
    tokio::net::TcpStream,
    u16,
    u16,
    tokio::task::JoinHandle<Result<(), keyferryx_core::service::BrokerError>>,
    tokio::task::JoinHandle<Result<(), keyferryx_core::service::BrokerError>>,
) {
    let harness = Harness::new();
    let agent_listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("agent bind");
    let owner_listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("owner bind");
    let agent_port = agent_listener.local_addr().expect("agent addr").port();
    let owner_port = owner_listener.local_addr().expect("owner addr").port();
    agent_listener
        .set_nonblocking(true)
        .expect("agent nonblocking");
    owner_listener
        .set_nonblocking(true)
        .expect("owner nonblocking");
    let agent_listener =
        tokio::net::TcpListener::from_std(agent_listener).expect("agent tokio listener");
    let owner_listener =
        tokio::net::TcpListener::from_std(owner_listener).expect("owner tokio listener");
    let broker = Arc::clone(&harness.broker);
    let agent_connect = tokio::spawn(async move {
        timeout(
            STEP,
            tokio::net::TcpStream::connect(("127.0.0.1", agent_port)),
        )
        .await
        .expect("connect within bound")
        .expect("agent connect")
    });
    let owner_connect = tokio::spawn(async move {
        timeout(
            STEP,
            tokio::net::TcpStream::connect(("127.0.0.1", owner_port)),
        )
        .await
        .expect("connect within bound")
        .expect("owner connect")
    });
    let agent_accepted = tokio::spawn(async move {
        tokio::select! {
            accepted = agent_listener.accept() => accepted.expect("agent accept"),
            _ = tokio::time::sleep(STEP) => panic!("agent accept timed out"),
        }
    });
    let owner_accepted = tokio::spawn(async move {
        tokio::select! {
            accepted = owner_listener.accept() => accepted.expect("owner accept"),
            _ = tokio::time::sleep(STEP) => panic!("owner accept timed out"),
        }
    });
    let agent_stream = agent_connect.await.expect("agent connect task");
    let owner_stream = owner_connect.await.expect("owner connect task");
    let agent_accepted_stream = agent_accepted.await.expect("agent accept task");
    let owner_accepted_stream = owner_accepted.await.expect("owner accept task");
    let agent_server = tokio::spawn(keyferryx_core::service::agent::serve_tcp(
        Arc::clone(&broker),
        agent_accepted_stream.0,
        expected_token.clone(),
    ));
    let owner_server = tokio::spawn(keyferryx_core::service::owner::serve_tcp(
        broker,
        owner_accepted_stream.0,
        expected_token,
    ));
    (
        harness,
        agent_stream,
        owner_stream,
        agent_port,
        owner_port,
        agent_server,
        owner_server,
    )
}

async fn stop_tcp_harness(
    harness: Harness,
    agent_server: tokio::task::JoinHandle<Result<(), keyferryx_core::service::BrokerError>>,
    owner_server: tokio::task::JoinHandle<Result<(), keyferryx_core::service::BrokerError>>,
) {
    agent_server.abort();
    owner_server.abort();
    timeout(STEP, harness.broker.shutdown())
        .await
        .expect("shutdown within bound")
        .expect("shutdown");
}

#[tokio::test]
async fn tcp_agent_rejects_requests_without_a_valid_transport_token() {
    // Given: an agent TCP server with a random token, and a client with no token.
    let token =
        keyferryx_core::service::transport::TcpEndpoint::token_hex().expect("token generated");
    let (
        harness,
        agent_stream,
        _owner_stream,
        _agent_port,
        _owner_port,
        agent_server,
        owner_server,
    ) = tcp_harness(token).await;
    // When: a request is sent with an empty token and then with a wrong token.
    let replies = tcp_exchange(
        agent_stream,
        &[
            request("no-token", "status", json!({})),
            request(
                "wrong-token",
                "hello",
                json!({ "transport_token": "forged" }),
            ),
        ],
    )
    .await;
    // Then: both are refused before any handler runs.
    assert_eq!(error_code(&replies[0]), "UNAUTHORIZED");
    assert_eq!(error_code(&replies[1]), "UNAUTHORIZED");
    stop_tcp_harness(harness, agent_server, owner_server).await;
}

#[tokio::test]
async fn tcp_owner_rejects_requests_without_a_valid_transport_token() {
    // Given: an owner TCP server with a random token, and a client with no token.
    let token =
        keyferryx_core::service::transport::TcpEndpoint::token_hex().expect("token generated");
    let (
        harness,
        _agent_stream,
        owner_stream,
        _agent_port,
        _owner_port,
        agent_server,
        owner_server,
    ) = tcp_harness(token).await;
    // When: a request is sent with an empty token and then with a wrong token.
    let replies = tcp_exchange(
        owner_stream,
        &[
            request("no-token", "policy.show", json!({})),
            request(
                "wrong-token",
                "hello",
                json!({ "transport_token": "forged" }),
            ),
        ],
    )
    .await;
    // Then: both are refused before any handler runs.
    assert_eq!(error_code(&replies[0]), "UNAUTHORIZED");
    assert_eq!(error_code(&replies[1]), "UNAUTHORIZED");
    stop_tcp_harness(harness, agent_server, owner_server).await;
}

#[tokio::test]
async fn tcp_surfaces_accept_exact_transport_token() {
    // Given: agent and owner TCP servers sharing one random token.
    let token =
        keyferryx_core::service::transport::TcpEndpoint::token_hex().expect("token generated");
    let (harness, agent_stream, owner_stream, _agent_port, _owner_port, agent_server, owner_server) =
        tcp_harness(token.clone()).await;
    // When: both clients send hello carrying the exact token.
    let agent = tcp_exchange(
        agent_stream,
        &[request(
            "agent-hello",
            "hello",
            json!({ "transport_token": token }),
        )],
    )
    .await;
    let mut owner_requests = vec![request(
        "owner-hello",
        "hello",
        json!({ "transport_token": token }),
    )];
    owner_requests.push(request(
        "owner-session-mint",
        "session.mint",
        json!({ "principal": "forged" }),
    ));
    owner_requests.push(request(
        "owner-session-revoke",
        "session.revoke",
        json!({ "principal": "forged" }),
    ));
    owner_requests.push(request("owner-verify", "audit.verify", json!({})));
    let owner = tcp_exchange(owner_stream, &owner_requests).await;
    // Then: each request succeeds.
    assert_eq!(agent[0].id, "agent-hello");
    assert!(agent[0].error.is_none(), "{:?}", agent[0].error);
    assert_eq!(owner[0].id, "owner-hello");
    assert!(owner[0].error.is_none(), "{:?}", owner[0].error);
    assert_eq!(error_code(&owner[1]), "METHOD_NOT_AVAILABLE");
    assert_eq!(error_code(&owner[2]), "METHOD_NOT_AVAILABLE");
    assert_eq!(owner[3].id, "owner-verify");
    assert!(owner[3].error.is_none(), "{:?}", owner[3].error);
    stop_tcp_harness(harness, agent_server, owner_server).await;
}

#[tokio::test]
async fn session_methods_are_not_available_on_either_socket() {
    // Given: both surfaces are listening in-process.
    let harness = Harness::new();
    let forged = request("session", "session.mint", json!({ "principal": "forged" }));
    // When: the forged session request is dispatched on each surface.
    let agent = keyferryx_core::service::agent::handle_line(
        &harness.broker,
        &mut keyferryx_core::service::protocol::Principal::Anonymous,
        &forged,
        None,
    )
    .await;
    let owner = keyferryx_core::service::owner::dispatch_owner(
        &harness.broker,
        &serde_json::from_str(&forged).expect("parse request"),
    )
    .await
    .expect_err("session.mint is unavailable");
    // Then: both surfaces return METHOD_NOT_AVAILABLE.
    assert_eq!(error_code(&agent), "METHOD_NOT_AVAILABLE");
    assert!(matches!(
        owner,
        keyferryx_core::service::BrokerError::MethodNotAvailable
    ));
    harness.broker.shutdown().await.expect("shutdown");
}

#[cfg(unix)]
#[tokio::test]
async fn real_sockets_start_and_stop_cleanly() {
    let harness = Harness::new();
    let endpoints = keyferryx_core::service::default_endpoints(&harness.home).expect("endpoints");
    let tasks = timeout(
        STEP,
        keyferryx_core::service::start_all(Arc::clone(&harness.broker), endpoints),
    )
    .await
    .expect("start within bound")
    .expect("start listeners");
    timeout(STEP, harness.broker.shutdown())
        .await
        .expect("shutdown within bound")
        .expect("shutdown");
    timeout(STEP, keyferryx_core::service::stop_all(tasks))
        .await
        .expect("listener tasks stop within bound");
}

#[cfg(unix)]
#[tokio::test]
async fn agent_surface_hides_owner_methods_and_secrets() {
    let harness = Harness::new();
    let tasks = listeners(&harness).await;
    let added = keyferryx_core::service::owner::dispatch_owner(
        &harness.broker,
        &Envelope {
            id: "add".into(),
            method: "item.add".into(),
            params: json!({
                "kind": "login",
                "title": "mail",
                "secret": "hunter2",
                "origin": "https://mail.example",
            }),
        },
    )
    .await
    .expect("add item");
    let id = added["id"].as_str().expect("item id").to_owned();
    let replies = roundtrip(
        &harness.home.join("agent.sock"),
        &[
            request("hello", "hello", json!({})),
            request("list", "list_items", json!({})),
            request("decide", "approvals.decide", json!({})),
        ],
    )
    .await;
    assert_eq!(replies[0].id, "hello");
    let text = serde_json::to_string(&replies[1]).expect("serialize reply");
    assert!(!text.contains("hunter2"));
    assert!(text.contains(&id));
    assert_eq!(error_code(&replies[2]), "METHOD_NOT_AVAILABLE");
    harness.broker.shutdown().await.expect("shutdown");
    timeout(STEP, keyferryx_core::service::stop_all(tasks))
        .await
        .expect("listener tasks stop within bound");
    for method in [
        "approvals.list",
        "audit.stats",
        "reveal",
        "policy.apply",
        "import",
        "item.add",
        "item.update",
        "item.delete",
        "device.add",
        "device.remove",
        "revoke",
    ] {
        let reply = keyferryx_core::service::agent::handle_line(
            &harness.broker,
            &mut keyferryx_core::service::protocol::Principal::Anonymous,
            &request("x", method, json!({})),
            None,
        )
        .await;
        assert_eq!(error_code(&reply), "METHOD_NOT_AVAILABLE", "{method}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn owner_reveal_requires_presence_and_returns_secret() {
    let harness = Harness::new();
    let id = ItemId::try_from("11111111-1111-4111-8111-111111111111".to_owned()).expect("item id");
    harness
        .broker
        .owner_item_add(&ItemInput {
            id: Some(id.clone()),
            kind: ItemKind::Login,
            title: "mail".into(),
            username: Some("alice".into()),
            secret: "s3cr3t".into(),
            origin: None,
            tags: Vec::new(),
        })
        .expect("add item");
    let revealed = harness.broker.owner_reveal(&id).expect("reveal");
    assert_eq!(revealed.as_str(), "s3cr3t");

    let denied = Harness::with_presence(denying());
    let other =
        ItemId::try_from("22222222-2222-4222-8222-222222222222".to_owned()).expect("item id");
    denied
        .broker
        .owner_item_add(&ItemInput {
            id: Some(other),
            kind: ItemKind::Login,
            title: "mail".into(),
            username: None,
            secret: "hidden".into(),
            origin: None,
            tags: Vec::new(),
        })
        .expect_err("presence denial blocks item writes");
    denied
        .broker
        .owner_revoke(RevokeTarget::All)
        .expect_err("presence denial blocks revoke");
}

#[cfg(unix)]
#[tokio::test]
async fn socket_approval_denial_rejects_agent_request() {
    let harness = Harness::new();
    let id = ItemId::try_from("33333333-3333-4333-8333-333333333333".to_owned()).expect("item id");
    harness
        .broker
        .owner_item_add(&ItemInput {
            id: Some(id.clone()),
            kind: ItemKind::Note,
            title: "note".into(),
            username: None,
            secret: "canary".into(),
            origin: None,
            tags: Vec::new(),
        })
        .expect("add item");
    let endpoints = keyferryx_core::service::default_endpoints(&harness.home).expect("endpoints");
    let tasks = keyferryx_core::service::start_all(Arc::clone(&harness.broker), endpoints)
        .await
        .expect("start listeners");
    let replies = roundtrip(
        &harness.home.join("agent.sock"),
        &[request(
            "ask",
            "request_lease",
            json!({
                "item": id.to_string(),
                "purpose": {"kind": "browser_fill", "origin": "https://example.test"},
                "reason": "deny me",
            }),
        )],
    )
    .await;
    assert_eq!(error_code(&replies[0]), "REJECTED");
    harness.broker.shutdown().await.expect("shutdown");
    timeout(STEP, keyferryx_core::service::stop_all(tasks))
        .await
        .expect("listener tasks stop within bound");
}

#[cfg(unix)]
#[tokio::test]
async fn socket_approval_grants_lease_for_registered_agent() {
    let harness = Harness::with_config(accepting(), Duration::from_secs(2));
    let tasks = listeners(&harness).await;
    let principal = "agent:cli:agent-cap".to_owned();
    let capability = harness
        .broker
        .owner_mint_session_capability(&principal)
        .expect("register agent capability");
    let id = ItemId::try_from("44444444-4444-4444-8444-444444444444".to_owned()).expect("item id");
    harness
        .broker
        .owner_item_add(&ItemInput {
            id: Some(id.clone()),
            kind: ItemKind::Note,
            title: "note".into(),
            username: None,
            secret: "hidden".into(),
            origin: None,
            tags: vec!["agent".to_owned()],
        })
        .expect("add item");
    let approver = tokio::spawn(auto_approve_once(Arc::clone(&harness.broker)));
    let replies = roundtrip(
        &harness.home.join("agent.sock"),
        &[
            request("hello", "hello", json!({ "capability": capability })),
            request(
                "lease",
                "request_lease",
                json!({
                    "item": id.to_string(),
                    "purpose": {"kind": "browser_fill", "origin": "https://example.test"},
                    "reason": "approve me",
                }),
            ),
        ],
    )
    .await;
    assert_eq!(result(&replies[0])["principal"], json!(principal));
    assert!(replies[1].error.is_none(), "{:?}", replies[1].error);
    assert!(result(&replies[1])["token"].is_string());
    approver.await.expect("approver task");
    harness.broker.shutdown().await.expect("shutdown");
    timeout(STEP, keyferryx_core::service::stop_all(tasks))
        .await
        .expect("listener tasks stop within bound");
}

#[cfg(unix)]
#[tokio::test]
async fn unapproved_request_times_out_as_rejected() {
    let harness = Harness::with_config(accepting(), Duration::from_millis(100));
    let id = ItemId::try_from("55555555-5555-4555-8555-555555555555".to_owned()).expect("item id");
    harness
        .broker
        .owner_item_add(&ItemInput {
            id: Some(id.clone()),
            kind: ItemKind::Note,
            title: "note".into(),
            username: None,
            secret: "hidden".into(),
            origin: None,
            tags: Vec::new(),
        })
        .expect("add item");
    let endpoints = keyferryx_core::service::default_endpoints(&harness.home).expect("endpoints");
    let tasks = keyferryx_core::service::start_all(Arc::clone(&harness.broker), endpoints)
        .await
        .expect("start listeners");
    let replies = roundtrip(
        &harness.home.join("agent.sock"),
        &[request(
            "timeout",
            "request_lease",
            json!({
                "item": id.to_string(),
                "purpose": {"kind": "browser_fill", "origin": "https://example.test"},
                "reason": "nobody decides",
            }),
        )],
    )
    .await;
    assert_eq!(error_code(&replies[0]), "REJECTED");
    assert_eq!(
        replies[0].error.as_ref().expect("error").timeout,
        Some(true)
    );
    harness.broker.shutdown().await.expect("shutdown");
    timeout(STEP, keyferryx_core::service::stop_all(tasks))
        .await
        .expect("listener tasks stop within bound");
}

#[tokio::test]
async fn logging_never_contains_secrets() {
    let harness = Harness::new();
    let added = keyferryx_core::service::owner::dispatch_owner(
        &harness.broker,
        &Envelope {
            id: "add".into(),
            method: "item.add".into(),
            params: json!({
                "kind": "note",
                "title": "secret note",
                "secret": "TOPSECRET",
            }),
        },
    )
    .await
    .expect("add");
    assert!(!serde_json::to_string(&added)
        .expect("serialize")
        .contains("TOPSECRET"));
    for line in harness.broker.owner_audit_tail(50).expect("audit tail") {
        assert!(!line.contains("TOPSECRET"), "audit leaked a secret");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn single_writer_lock_is_exclusive() {
    let harness = Harness::new();
    let config = BrokerConfig::new(
        harness.home.clone(),
        harness.device,
        Arc::new(MemoryStore::default()),
    );
    assert!(matches!(
        Broker::start(config, accepting()),
        Err(keyferryx_core::service::BrokerError::Busy)
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn shutdown_releases_writer_lock_and_survives_leases() {
    let harness = Harness::new();
    let epoch = harness.broker.writer_epoch();
    harness.broker.shutdown().await.expect("shutdown");
    let restarted = Broker::start(
        BrokerConfig::new(
            harness.home.clone(),
            harness.device,
            Arc::new(MemoryStore::default()),
        ),
        accepting(),
    )
    .expect("restart after shutdown");
    assert!(restarted.writer_epoch() > epoch);
    drop(restarted);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn tampered_policy_is_audited_at_start() {
    // Given: a signed policy is stored, then tampered with directly in SQLite.
    let home = std::env::temp_dir().join(format!("kfx-broker-policy-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&home).expect("create home");
    let identity: Identity =
        load_for_broker(&MemoryStore::default(), DeviceId::new()).expect("ephemeral identity");
    let recipient = identity.recipient();
    {
        let mut store = Store::open(&home, &identity, &[recipient]).expect("open store");
        apply_policy_toml(
            &mut store,
            &identity,
            "[[rule]]\nmatch = { principal = \"*\", machine = \"*\", item = \"*\", purpose = \"*\" }\naction = \"ask\"\n",
        )
        .expect("apply signed policy");
    }
    let connection = Connection::open(home.join("vault.db")).expect("open database");
    let bytes: Vec<u8> = connection
        .query_row("SELECT value FROM meta WHERE key = 'policy'", [], |row| {
            row.get(0)
        })
        .expect("stored policy");
    let mut envelope: Value = serde_json::from_slice(&bytes).expect("parse envelope");
    let toml = envelope["toml"].as_str().expect("policy text").to_owned();
    envelope["toml"] = json!(format!("{toml}\n# tampered"));
    let tampered = serde_json::to_vec(&envelope).expect("serialize tampered envelope");
    connection
        .execute(
            "UPDATE meta SET value = ?1 WHERE key = 'policy'",
            rusqlite::params![tampered],
        )
        .expect("tamper policy row");
    drop(connection);
    let store = Arc::new(MemoryStore::default());
    let device = DeviceId::new();
    // When: the broker starts over the tampered vault.
    let config = BrokerConfig::new(home.clone(), device, store);
    let broker = Broker::start(config, accepting()).expect("broker start");
    // Then: the audit chain verifies and contains a PolicyIntegrity event.
    broker.owner_audit_verify().expect("audit chain verifies");
    let entries = broker.owner_audit_tail(10).expect("audit tail");
    assert!(entries
        .iter()
        .any(|line| line.contains("\"event\":\"policy_integrity\"")));
    timeout(STEP, broker.shutdown())
        .await
        .expect("shutdown within bound")
        .expect("shutdown");
    drop(broker);
    std::fs::remove_dir_all(&home).expect("remove home");
}

#[test]
#[cfg(unix)]
fn socket_helpers_use_same_process_uid() {
    assert!(keyferryx_core::service::transport::verify_peer_uid(
        501, 501
    ));
    assert!(!keyferryx_core::service::transport::verify_peer_uid(
        501, 502
    ));
}
