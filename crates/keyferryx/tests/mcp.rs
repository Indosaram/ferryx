//! MCP stdio integration tests over the real JSON-RPC wire.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use keyferryx::mcp::{serve_agent_client, McpAgentClient};
use keyferryx_core::identity::{DeviceId, IdentityError, IdentityStore, MemoryStore, Secret};
use keyferryx_core::presence::{PresenceMethod, ScriptedPresence};
use keyferryx_core::service::broker::DEFAULT_APPROVAL_TIMEOUT;
use keyferryx_core::service::owner::ItemInput;
use keyferryx_core::service::transport::Endpoint;
use keyferryx_core::service::{Broker, BrokerConfig, Envelope, Reply};
use keyferryx_core::store::{ItemId, ItemKind};
use rmcp::model::{CallToolRequestParams, ClientConfig, ProtocolVersion};
use rmcp::ServiceExt;
use serde_json::{json, Value};
use tokio::io::{duplex, AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
#[cfg(unix)]
use tokio::net::UnixStream;

const CANARY: &str = "KFX-CANARY-7f3a9";

/// Thread-safe wrapper around the ephemeral in-memory identity store.
#[derive(Default)]
struct SyncMemoryStore(Mutex<MemoryStore>);

impl IdentityStore for SyncMemoryStore {
    fn load(&self, device: DeviceId) -> Result<Option<Secret>, IdentityError> {
        self.0.lock().expect("identity store lock").load(device)
    }

    fn store(&self, device: DeviceId, secret: &Secret) -> Result<(), IdentityError> {
        self.0
            .lock()
            .expect("identity store lock")
            .store(device, secret)
    }

    fn delete(&self, device: DeviceId) -> Result<(), IdentityError> {
        self.0.lock().expect("identity store lock").delete(device)
    }
}
const STEP: Duration = Duration::from_secs(5);

#[derive(Clone, Debug)]
struct BrokerClient {
    broker: Arc<Broker>,
    capability: String,
}

impl BrokerClient {
    fn new(broker: Arc<Broker>) -> Self {
        let capability = broker
            .owner_mint_session_capability("agent:mcp:*")
            .expect("mint MCP agent capability");
        Self { broker, capability }
    }
}

impl McpAgentClient for BrokerClient {
    fn call(
        &self,
        request: Envelope,
    ) -> Pin<Box<dyn Future<Output = Result<Reply, io::Error>> + Send + '_>> {
        Box::pin(async move {
            #[cfg(unix)]
            let (reader, mut writer, transport_token) = {
                let stream = UnixStream::connect(self.broker.home().join("agent.sock"))
                    .await
                    .map_err(io::Error::other)?;
                let (reader, writer) = tokio::io::split(stream);
                (reader, writer, None::<String>)
            };
            #[cfg(not(unix))]
            let (reader, mut writer, transport_token) = {
                let text = std::fs::read_to_string(self.broker.home().join("agent.port"))?;
                let (port, token) = text.split_once('\n').unwrap_or((text.as_str(), ""));
                let port: u16 = port.trim().parse().map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData, "invalid agent port file")
                })?;
                let stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
                let (reader, writer) = tokio::io::split(stream);
                (reader, writer, Some(token.trim().to_owned()))
            };
            let mut reader = BufReader::new(reader);
            if request.method == "hello" {
                let mut hello = request;
                hello.params["capability"] = json!(self.capability);
                if let Some(token) = &transport_token {
                    hello.params["transport_token"] = json!(token);
                }
                return exchange(&mut reader, &mut writer, &hello).await;
            }
            let mut hello = Envelope {
                id: format!("{}-hello", request.id),
                method: "hello".to_owned(),
                params: json!({ "capability": self.capability }),
            };
            if let Some(token) = &transport_token {
                hello.params["transport_token"] = json!(token);
            }
            let greeting = exchange(&mut reader, &mut writer, &hello).await?;
            if greeting.error.is_some() {
                return Err(io::Error::other("broker hello failed"));
            }
            exchange(&mut reader, &mut writer, &request).await
        })
    }
}

async fn exchange<R, W>(
    reader: &mut BufReader<R>,
    writer: &mut W,
    request: &Envelope,
) -> io::Result<Reply>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    let line = serde_json::to_string(request).map_err(io::Error::other)?;
    writer
        .write_all(format!("{line}\n").as_bytes())
        .await
        .map_err(io::Error::other)?;
    writer.flush().await.map_err(io::Error::other)?;
    let mut reply = String::new();
    tokio::time::timeout(STEP, reader.read_line(&mut reply))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "broker reply timeout"))??;
    serde_json::from_str(&reply).map_err(io::Error::other)
}

#[cfg(unix)]
fn test_endpoints(home: &std::path::Path) -> Vec<Box<dyn Endpoint>> {
    keyferryx_core::service::default_endpoints(home).expect("endpoints")
}

#[cfg(not(unix))]
fn test_endpoints(home: &std::path::Path) -> Vec<Box<dyn Endpoint>> {
    use keyferryx_core::service::transport::TcpEndpoint;
    let token = TcpEndpoint::token_hex().expect("transport token");
    vec![
        Box::new(TcpEndpoint::new(0, home, token.clone(), true)),
        Box::new(TcpEndpoint::new(0, home, token, false)),
    ]
}

struct Harness {
    broker: Arc<Broker>,
    /// Keeps the temp home (and its `agent.sock`) alive for the test.
    _home: Arc<tempfile::TempDir>,
    tasks: tokio::task::JoinSet<()>,
}

impl Harness {
    async fn new() -> Self {
        let home = Arc::new(tempfile::tempdir().expect("temp home"));
        std::fs::create_dir_all(home.path()).expect("home directory");
        let store = Arc::new(SyncMemoryStore::default());
        let config = BrokerConfig::new(home.path().to_owned(), DeviceId::new(), store)
            .approval_timeout(Duration::from_millis(200))
            .presence_timeout(Duration::from_millis(200))
            .machine_id("mcp-test".to_owned());
        let presence = Arc::new(ScriptedPresence::new(vec![
            Ok(PresenceMethod::Scripted);
            64
        ]));
        let broker = Broker::start(config, presence).expect("broker start");
        let endpoints = test_endpoints(home.path());
        let listeners = keyferryx_core::service::start_all(Arc::clone(&broker), endpoints)
            .await
            .expect("listeners");
        Self {
            broker,
            _home: home,
            tasks: listeners,
        }
    }

    fn client(&self) -> BrokerClient {
        BrokerClient::new(Arc::clone(&self.broker))
    }

    #[cfg(unix)]
    fn home_path(&self) -> std::path::PathBuf {
        self._home.path().to_owned()
    }

    #[cfg(unix)]
    fn audit_tail(&self, count: usize) -> Vec<String> {
        self.broker.owner_audit_tail(count).expect("audit tail")
    }

    async fn add_item(&self, id: &str, deny: bool) -> ItemId {
        let item_id = ItemId::try_from(id.to_owned()).expect("item id");
        self.broker
            .owner_item_add(&ItemInput {
                id: Some(item_id.clone()),
                kind: ItemKind::Login,
                title: format!("item-{id}"),
                username: None,
                secret: CANARY.to_owned(),
                origin: None,
                tags: Vec::new(),
            })
            .expect("add canary item");
        if deny {
            let item = String::from(item_id.clone());
            self.broker
                .owner_policy_apply(&format!(
                    r#"
[[rule]]
match = {{ principal = "*", machine = "*", item = "{item}", purpose = "*" }}
action = "deny"
"#
                ))
                .expect("apply deny policy");
        }
        item_id
    }

    async fn shutdown(self) {
        self.broker.shutdown().await.expect("broker shutdown");
        keyferryx_core::service::stop_all(self.tasks).await;
    }
}

async fn timeout<F: Future>(future: F) -> F::Output {
    tokio::time::timeout(STEP, future)
        .await
        .expect("operation within bound")
}

/// Real stdio JSON-RPC transcript from the compiled `keyferryx mcp` binary.
#[tokio::test]
async fn compiled_binary_answers_initialize_and_tools_list_over_stdio() {
    // Given: compiled MCP binary with no broker running.
    // When: initialize, notifications/initialized and tools/list are written to stdin.
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_keyferryx"))
        .arg("mcp")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn keyferryx mcp");
    let mut stdin = child.stdin.take().expect("stdin pipe");
    let stdout = child.stdout.take().expect("stdout pipe");
    let mut reader = BufReader::new(stdout);
    let mut transcript = String::new();
    let exchange = async {
        stdin
            .write_all(
                br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}
"#,
            )
            .await?;
        read_frame(&mut reader, &mut transcript).await?;
        stdin
            .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
            .await?;
        stdin
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\",\"params\":{}}\n")
            .await?;
        read_frame(&mut reader, &mut transcript).await
    };
    timeout(exchange).await.expect("stdio exchange");
    child.kill().await.expect("stop child");
    // Then: tools/list is valid JSON-RPC with exactly the agent tools.
    let mut tools_line = None;
    for line in transcript.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let value: Value = serde_json::from_str(line).expect("valid JSON-RPC frame");
        if value["result"]["tools"].is_array() {
            tools_line = Some(line.to_owned());
        }
    }
    let list: Value =
        serde_json::from_str(&tools_line.expect("tools/list response")).expect("parse tools/list");
    let tools = list["result"]["tools"].as_array().expect("tool array");
    let mut names: Vec<String> = tools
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
    for tool in tools {
        let description = tool["description"].as_str().unwrap_or_default();
        assert!(
            description.contains("never returns secret values"),
            "{description}"
        );
    }
}

async fn read_frame<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    transcript: &mut String,
) -> io::Result<()> {
    let mut line = String::new();
    reader.read_line(&mut line).await?;
    transcript.push_str(&line);
    Ok(())
}

async fn next_frame<R: tokio::io::AsyncRead + Unpin>(reader: &mut BufReader<R>) -> Value {
    let mut line = String::new();
    timeout(read_frame(reader, &mut line))
        .await
        .expect("read frame");
    serde_json::from_str(&line).expect("JSON-RPC frame")
}

async fn connect(
    client: Arc<dyn McpAgentClient>,
) -> rmcp::service::RunningService<rmcp::RoleClient, ClientConfig> {
    let (server_io, client_io) = duplex(64 * 1024);
    tokio::spawn(async move {
        serve_agent_client(client, server_io)
            .await
            .expect("MCP server start")
            .waiting()
            .await
            .expect("MCP server end");
    });
    timeout(
        ClientConfig::default()
            .with_protocol_version(ProtocolVersion::LATEST_WITH_INITIALIZE)
            .serve(client_io),
    )
    .await
    .expect("client initialize")
}

#[tokio::test]
async fn a_call_waiting_for_the_owner_reports_progress() {
    // Given: an owner who has not answered yet.
    struct Undecided(Arc<tokio::sync::Notify>);
    impl McpAgentClient for Undecided {
        fn call(
            &self,
            request: Envelope,
        ) -> Pin<Box<dyn Future<Output = Result<Reply, io::Error>> + Send + '_>> {
            Box::pin(async move {
                self.0.notified().await;
                Ok(Reply {
                    id: request.id,
                    result: Some(json!({ "status": 200 })),
                    error: None,
                })
            })
        }
    }
    let answer = Arc::new(tokio::sync::Notify::new());
    let (server_io, client_io) = duplex(64 * 1024);
    let server = serve_agent_client(Arc::new(Undecided(Arc::clone(&answer))), server_io);
    let server = tokio::spawn(server);
    let (reader, mut writer) = tokio::io::split(client_io);
    let mut reader = BufReader::new(reader);

    // When: a caller that asked for progress sends a request.
    let hello = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
        "protocolVersion": "2025-11-25", "capabilities": {},
        "clientInfo": {"name": "test", "version": "1"}}});
    let ready = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
    let call = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
        "name": "http_request", "_meta": {"progressToken": "wait"},
        "arguments": {"item": "API", "method": "GET", "url": "https://api.example.com/"}}});
    writer
        .write_all(format!("{hello}\n").as_bytes())
        .await
        .expect("initialize");
    assert_eq!(next_frame(&mut reader).await["id"], 1);
    writer
        .write_all(format!("{ready}\n{call}\n").as_bytes())
        .await
        .expect("call");

    // Then: it hears from the server before the owner answers, and gets the answer after.
    let waiting = next_frame(&mut reader).await;
    assert_eq!(waiting["method"], "notifications/progress");
    assert_eq!(waiting["params"]["progressToken"], "wait");
    answer.notify_one();
    let answered = next_frame(&mut reader).await;
    assert_eq!(answered["id"], 2, "{answered}");
    drop(server);
}

#[tokio::test]
async fn tools_list_exposes_exactly_the_agent_tools() {
    // Given: an MCP server over a harmless injected client.
    let client = connect(hello_client()).await;
    // When: tools/list is requested.
    let tools = timeout(client.peer().list_tools(None))
        .await
        .expect("tools/list")
        .tools;
    // Then: no owner or value-returning tool is present.
    let mut names: Vec<String> = tools.iter().map(|tool| tool.name.to_string()).collect();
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
    for tool in &tools {
        let description = tool.description.as_deref().unwrap_or_default();
        assert!(
            description.contains("never returns secret values"),
            "{description}"
        );
    }
    client.cancel().await.expect("client cancel");
}

#[tokio::test]
async fn list_items_returns_metadata_without_canary() {
    // Given: a live broker holding a canary secret.
    let harness = Harness::new().await;
    harness
        .add_item("11111111-1111-4111-8111-111111111111", false)
        .await;
    let client = connect(Arc::new(harness.client())).await;
    // When: list_items is called through MCP.
    let result = timeout(
        client
            .peer()
            .call_tool(CallToolRequestParams::new("list_items")),
    )
    .await
    .expect("call within bound");
    // Then: the response carries summaries and zero canary occurrences.
    let wire = serde_json::to_string(&result).expect("serialize response");
    assert!(wire.contains("item-11111111-1111-4111-8111-111111111111"));
    assert!(!wire.contains(CANARY));
    client.cancel().await.expect("client cancel");
    harness.shutdown().await;
}

#[tokio::test]
async fn browser_fill_login_is_rejected_when_broker_lacks_capability() {
    // Given: a standalone broker that does not advertise browserFill.
    let harness = Harness::new().await;
    let client = connect(Arc::new(harness.client())).await;
    // When: browser_fill_login is called.
    let result = timeout(
        client.peer().call_tool(
            CallToolRequestParams::new("browser_fill_login").with_arguments(
                json!({"item": "11111111-1111-4111-8111-111111111111", "tab": "1"})
                    .as_object()
                    .expect("object")
                    .clone(),
            ),
        ),
    )
    .await
    .expect("call within bound");
    // Then: it is a tool error naming the Ferryx-only capability.
    assert_eq!(result.is_error, Some(true));
    let wire = serde_json::to_string(&result).expect("serialize response");
    assert!(wire.contains("Unsupported outside Ferryx"));
    client.cancel().await.expect("client cancel");
    harness.shutdown().await;
}

#[tokio::test]
async fn request_access_on_deny_item_reports_reason_without_canary() {
    // Given: a broker holding a deny-policy item.
    let harness = Harness::new().await;
    let item = harness
        .add_item("22222222-2222-4222-8222-222222222222", true)
        .await;
    let client = connect(Arc::new(harness.client())).await;
    // When: request_access is called for that item.
    let result = timeout(
        client.peer().call_tool(
            CallToolRequestParams::new("request_access").with_arguments(
                json!({
                    "item": item.to_string(),
                    "purpose": "browser_fill",
                    "reason": "https://mail.example",
                })
                .as_object()
                .expect("object")
                .clone(),
            ),
        ),
    )
    .await
    .expect("call within bound");
    // Then: a caller-visible error is returned and no secret leaks.
    assert_eq!(result.is_error, Some(true));
    let wire = serde_json::to_string(&result).expect("serialize response");
    assert!(wire.to_lowercase().contains("denied"));
    assert!(!wire.contains(CANARY));
    client.cancel().await.expect("client cancel");
    harness.shutdown().await;
}

#[test]
fn socket_request_timeout_outlives_broker_approval_window() {
    // Given: the broker's default owner-approval window.
    // When: compared with the socket client's per-request read timeout.
    // Then: an Ask-path call can wait for the whole window without a client timeout.
    assert!(keyferryx::mcp::REQUEST_TIMEOUT > DEFAULT_APPROVAL_TIMEOUT);
}

#[cfg(unix)]
#[tokio::test]
async fn socket_agent_client_keeps_authenticated_principal_across_calls() {
    // Given: a real broker whose policy allows only the Ferryx session principal.
    let principal = "ferryx:ws1:sess1";
    let harness = Harness::new().await;
    let item = harness
        .add_item("33333333-3333-4333-8333-333333333333", false)
        .await;
    harness
        .broker
        .owner_policy_apply(&format!(
            r#"
[[rule]]
match = {{ principal = "{principal}", machine = "*", item = "{item}", purpose = "browser" }}
action = "allow"
"#
        ))
        .expect("apply allow policy");
    let capability = harness
        .broker
        .owner_mint_session_capability(principal)
        .expect("mint session capability");
    let home = harness.home_path();
    let client = keyferryx::mcp::SocketAgentClient::new(home, Some(capability), None);
    let client = connect(Arc::new(client)).await;

    // When: request_access runs through the real SocketAgentClient.
    let access = timeout(
        client.peer().call_tool(
            CallToolRequestParams::new("request_access").with_arguments(
                json!({
                    "item": item.to_string(),
                    "purpose": "browser_fill",
                    "reason": "https://mail.example",
                })
                .as_object()
                .expect("object")
                .clone(),
            ),
        ),
    )
    .await
    .expect("request_access within bound");
    assert_eq!(access.is_error, Some(false), "{access:?}");
    let access_wire = serde_json::to_string(&access).expect("serialize access reply");
    let lease_id = serde_json::from_str::<Value>(&access_wire)
        .expect("parse access reply")
        .pointer("/content/0/text")
        .and_then(Value::as_str)
        .and_then(|text| serde_json::from_str::<Value>(text).ok())
        .and_then(|result| {
            result
                .get("lease_id")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .expect("lease id in access reply");

    // Then: lease_status on that lease succeeds only for the authenticated principal.
    let status = timeout(
        client.peer().call_tool(
            CallToolRequestParams::new("lease_status").with_arguments(
                json!({ "lease_id": &lease_id })
                    .as_object()
                    .expect("object")
                    .clone(),
            ),
        ),
    )
    .await
    .expect("lease_status within bound");
    assert_eq!(status.is_error, Some(false), "{status:?}");
    let audit = harness.audit_tail(50);
    assert!(
        audit.iter().any(|line| line.contains(principal)),
        "audit must name the authenticated principal: {audit:?}"
    );
    assert!(
        !audit
            .iter()
            .any(|line| line.contains("\"principal\":\"anonymous\"")),
        "no audit entry may degrade the caller to anonymous: {audit:?}"
    );
    client.cancel().await.expect("client cancel");
    harness.shutdown().await;
}

#[tokio::test]
async fn owner_tool_names_are_not_routable() {
    // Given: a running MCP server.
    let client = connect(hello_client()).await;
    // When: owner tool names are called.
    for name in ["reveal", "approvals_decide"] {
        let result = client
            .peer()
            .call_tool(CallToolRequestParams::new(name))
            .await;
        // Then: the tool is not routable.
        assert!(result.is_err(), "{name} should not be routable");
    }
    client.cancel().await.expect("client cancel");
}

mod fake {
    use super::*;

    #[derive(Clone, Debug)]
    pub struct HelloClient;

    impl McpAgentClient for HelloClient {
        fn call(
            &self,
            request: Envelope,
        ) -> Pin<Box<dyn Future<Output = Result<Reply, io::Error>> + Send + '_>> {
            let result = if request.method == "hello" {
                json!({"principal": "agent:test", "capabilities": [], "version": "v1"})
            } else {
                json!({})
            };
            Box::pin(async move {
                Ok(Reply {
                    id: request.id,
                    result: Some(result),
                    error: None,
                })
            })
        }
    }
}

fn hello_client() -> Arc<dyn McpAgentClient> {
    Arc::new(fake::HelloClient)
}
