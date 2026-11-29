//! Unit and live-broker integration tests for `ferryx-cli vault` and `vault mcp`.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use keyferryx::cli::{ClientTransport as _, Error as CliError, Surface};
use keyferryx_core::identity::{DeviceId, IdentityError, IdentityStore, MemoryStore, Secret};
use keyferryx_core::presence::{PresenceError, PresenceMethod, ScriptedPresence};
use keyferryx_core::service::owner::ItemInput;
use keyferryx_core::service::{Broker, BrokerConfig};
use keyferryx_core::store::{ItemId, ItemKind};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::io::{duplex, AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

use super::mcp_cmd::{run_mcp_subcommand, McpCmdContext, EXIT_OK, EXIT_USAGE};
use super::{mcp_help_text, vault_help_text, FerryxAgentClient, FerryxVaultTransport, VaultEndpoints};
use crate::vault::mcp_register::NoCliRunner;
use crate::vault::owner_ipc;

const CANARY: &str = "KFX-CANARY-7f3a9";
const STEP_TIMEOUT: Duration = Duration::from_secs(5);
const EXPECTED_MCP_TOOLS: [&str; 7] = [
    "browser_fill_login",
    "exec_with_secret",
    "http_request",
    "lease_status",
    "list_items",
    "request_access",
    "revoke_my_leases",
];

#[derive(Default)]
struct SyncMemoryStore(Mutex<MemoryStore>);

impl IdentityStore for SyncMemoryStore {
    fn load(&self, device: DeviceId) -> Result<Option<Secret>, IdentityError> {
        self.0.lock().expect("store lock").load(device)
    }
    fn store(&self, device: DeviceId, secret: &Secret) -> Result<(), IdentityError> {
        self.0.lock().expect("store lock").store(device, secret)
    }
    fn delete(&self, device: DeviceId) -> Result<(), IdentityError> {
        self.0.lock().expect("store lock").delete(device)
    }
}

fn assert_no_canary(haystack: &str) {
    let b64_std = base64::engine::general_purpose::STANDARD.encode(CANARY.as_bytes());
    let b64_url = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(CANARY.as_bytes());
    let hex_lower: String = CANARY.bytes().map(|b| format!("{b:02x}")).collect();
    for needle in [CANARY, &b64_std, &b64_url, &hex_lower] {
        assert!(!haystack.contains(needle), "canary `{needle}` leaked: {haystack}");
    }
}

#[cfg(unix)]
struct LiveBrokerFixture {
    _root: TempDir,
    broker: Arc<Broker>,
    agent_socket: std::path::PathBuf,
    tasks: tokio::task::JoinSet<()>,
}

#[cfg(unix)]
impl LiveBrokerFixture {
    async fn start(presence_script: Vec<Result<PresenceMethod, PresenceError>>) -> Self {
        let root = TempDir::new().expect("tempdir");
        let (home, runtime) = (root.path().join("home"), root.path().join("runtime"));
        std::fs::create_dir_all(&home).expect("home dir");
        std::fs::create_dir_all(&runtime).expect("runtime dir");

        let config = BrokerConfig::new(home, DeviceId::new(), Arc::new(SyncMemoryStore::default()))
            .approval_timeout(Duration::from_millis(250))
            .presence_timeout(Duration::from_millis(250))
            .machine_id("ferryx-cli-vault-test".to_owned());
        let broker = Broker::start(config, Arc::new(ScriptedPresence::new(presence_script)))
            .expect("broker start");
        let agent_socket = runtime.join("vault-agent.sock");
        let endpoint =
            keyferryx_core::service::transport::UnixEndpoint::bind(agent_socket.clone(), true)
                .expect("bind agent socket");
        let tasks = keyferryx_core::service::start_all(Arc::clone(&broker), vec![Box::new(endpoint)])
            .await
            .expect("start agent listener");
        Self { _root: root, broker, agent_socket, tasks }
    }

    fn seed_canary_item(&self, id: &str, title: &str) {
        let item_id = ItemId::try_from(id.to_owned()).expect("item id");
        self.broker
            .owner_item_add(&ItemInput {
                id: Some(item_id),
                kind: ItemKind::ApiKey,
                title: title.to_owned(),
                username: None,
                secret: CANARY.to_owned(),
                origin: Some("https://api.example.test".to_owned()),
                tags: vec!["ci".to_owned()],
            })
            .expect("seed canary item");
    }

    fn endpoints(&self, capability: Option<String>) -> VaultEndpoints {
        VaultEndpoints {
            agent_socket: self.agent_socket.clone(),
            agent_token: None,
            daemon_socket: self._root.path().join("nonexistent-daemon.sock"),
            capability,
        }
    }

    async fn shutdown(self) {
        self.broker.shutdown().await.expect("broker shutdown");
        keyferryx_core::service::stop_all(self.tasks).await;
    }
}

#[test]
fn vault_help_lists_required_subcommands() {
    let help = vault_help_text();
    let mcp_help = mcp_help_text();
    for verb in [
        "mcp", "list", "add", "edit", "rm", "reveal", "request", "exec", "http", "leases",
        "revoke", "policy", "audit", "import", "devices", "status", "whoami",
    ] {
        assert!(help.contains(verb), "vault help missing `{verb}`:\n{help}");
    }
    for verb in ["list", "install", "uninstall", "--all"] {
        assert!(mcp_help.contains(verb), "vault mcp help missing `{verb}`:\n{mcp_help}");
    }
}

#[test]
fn vault_mcp_list_install_and_uninstall_all_operate_inside_tempdir() {
    let home = TempDir::new().expect("tempdir");
    std::fs::write(home.path().join(".claude.json"), "{}").expect("seed claude config");
    let runner = NoCliRunner;

    let run = |argv: &[&str]| -> (i32, String, String) {
        let owned: Vec<String> = argv.iter().map(|w| (*w).to_owned()).collect();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut ctx = McpCmdContext {
            home_override: Some(home.path()),
            cli_runner: &runner,
            stdout: &mut out,
            stderr: &mut err,
        };
        let code = run_mcp_subcommand(&owned, &mut ctx);
        (code, String::from_utf8(out).expect("utf8 out"), String::from_utf8(err).expect("utf8 err"))
    };

    let (code, out, err) = run(&["list", "--json"]);
    assert_eq!(code, EXIT_OK, "stderr: {err}");
    let rows: Value = serde_json::from_str(&out).expect("list json");
    assert_eq!(rows.as_array().expect("array").len(), 4);
    assert!(rows.as_array().expect("array").iter().all(|r| r["enabled"] == false));

    let (code, out, err) = run(&["install", "mhc", "--json"]);
    assert_eq!(code, EXIT_OK, "stderr: {err}");
    assert_eq!(serde_json::from_str::<Value>(&out).expect("install json")["agent"], "mhc");

    let (code, out, err) = run(&["list", "--json"]);
    assert_eq!(code, EXIT_OK, "stderr: {err}");
    let rows: Value = serde_json::from_str(&out).expect("list json");
    assert!(rows.as_array().expect("array").iter().any(|r| r["agent"] == "mhc" && r["enabled"] == true));

    let (code, out, err) = run(&["uninstall", "--all", "--json"]);
    assert_eq!(code, EXIT_OK, "stderr: {err}");
    let outcomes: Value = serde_json::from_str(&out).expect("uninstall json");
    assert!(outcomes.as_array().expect("array").iter().any(|r| r["agent"] == "mhc" && r["removed"] == true));

    let (code, out, err) = run(&["list", "--json"]);
    assert_eq!(code, EXIT_OK, "stderr: {err}");
    let rows: Value = serde_json::from_str(&out).expect("list after uninstall");
    assert!(rows.as_array().expect("array").iter().all(|r| r["enabled"] == false));

    let (code, _out, err) = run(&["install", "cursor"]);
    assert_eq!(code, EXIT_USAGE);
    assert!(err.contains("AGENT_UNSUPPORTED"), "stderr: {err}");
}

#[cfg(unix)]
#[tokio::test]
async fn vault_list_against_live_broker_returns_metadata_without_canary() {
    let fixture = LiveBrokerFixture::start(vec![Ok(PresenceMethod::Scripted); 4]).await;
    fixture.seed_canary_item("api-prod", "prod-api-key");
    let cap = fixture.broker.owner_mint_session_capability("ferryx:ws:cli-test").expect("mint");
    let transport = FerryxVaultTransport::new(fixture.endpoints(Some(cap)));

    let probe_err = transport.call(Surface::Owner, "owner_items_list", json!({})).await.expect_err("probe");
    assert!(probe_err.to_string().contains("METHOD_NOT_AVAILABLE"), "{probe_err}");

    let items = transport.call(Surface::Agent, "list_items", json!({})).await.expect("list_items");
    let serialized = serde_json::to_string(&items).expect("serialize items");
    assert!(serialized.contains("prod-api-key") && serialized.contains("api-prod"), "{serialized}");
    assert_no_canary(&serialized);

    let whoami = transport.call(Surface::Agent, "hello", json!({})).await.expect("hello");
    assert_eq!(whoami["principal"], "ferryx:ws:cli-test");

    let args = vec![std::ffi::OsString::from("list"), std::ffi::OsString::from("--json")];
    let exit = keyferryx::cli::run(&args, &transport).await;
    assert_eq!(format!("{exit:?}"), format!("{:?}", std::process::ExitCode::SUCCESS));

    fixture.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn vault_mcp_over_duplex_answers_initialize_and_tools_list_with_pure_json() {
    let fixture = LiveBrokerFixture::start(vec![Ok(PresenceMethod::Scripted); 4]).await;
    fixture.seed_canary_item("mcp-item", "mcp-visible-title");
    let cap = fixture.broker.owner_mint_session_capability("ferryx:ws:mcp-test").expect("mint");
    let client = Arc::new(FerryxAgentClient::new(fixture.endpoints(Some(cap))));

    let (server_io, client_io) = duplex(64 * 1024);
    let server_task = tokio::spawn(async move {
        let svc = keyferryx::mcp::serve_agent_client(client, server_io).await.expect("start MCP");
        svc.waiting().await.expect("MCP end")
    });

    let (read_half, mut write_half) = tokio::io::split(client_io);
    let mut reader = BufReader::new(read_half);
    let mut lines = Vec::new();
    let exchange = async {
        let init = br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"ferryx-test","version":"1"}}}"#;
        let notif = br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
        for (frame, expects_reply) in [
            (&init[..], true),
            (&notif[..], false),
            (&br#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#[..], true),
            (&br#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"list_items","arguments":{}}}"#[..], true),
        ] {
            write_half.write_all(frame).await?;
            write_half.write_all(b"\n").await?;
            write_half.flush().await?;
            if expects_reply {
                let mut line = String::new();
                reader.read_line(&mut line).await?;
                lines.push(line);
            }
        }
        Ok::<(), std::io::Error>(())
    };
    tokio::time::timeout(STEP_TIMEOUT, exchange).await.expect("timeout").expect("duplex I/O");
    drop((write_half, reader));
    let _ = tokio::time::timeout(STEP_TIMEOUT, server_task).await;

    let frames: Vec<Value> = lines
        .iter()
        .map(|raw| serde_json::from_str(raw).unwrap_or_else(|e| panic!("non-JSON `{raw}`: {e}")))
        .collect();
    assert_eq!(frames.len(), 3);
    assert_eq!(frames[0]["id"], 1);
    assert!(frames[0]["result"]["serverInfo"].is_object());

    let mut names: Vec<String> = frames[1]["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .map(|t| t["name"].as_str().unwrap_or_default().to_owned())
        .collect();
    names.sort();
    assert_eq!(names, EXPECTED_MCP_TOOLS);

    let call_text = frames[2].to_string();
    assert!(call_text.contains("mcp-visible-title"), "{call_text}");
    assert_no_canary(&call_text);
    fixture.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn owner_presence_denied_maps_to_cli_denied_exit_3() {
    let fixture =
        LiveBrokerFixture::start(vec![Ok(PresenceMethod::Scripted), Err(PresenceError::Denied)])
            .await;
    fixture.seed_canary_item("secret-1", "secret-title");

    let err = owner_ipc::dispatch(
        &fixture.broker,
        "req-1".to_owned(),
        json!({ "method": "reveal", "params": { "id": "secret-1" } }),
    )
    .await
    .expect_err("presence denial must refuse reveal");
    let (message, code, _details) = err.to_daemon_error();
    assert_eq!(code.as_deref(), Some("PRESENCE_DENIED"));

    let cli_err = CliError::from_code(code.as_deref().unwrap_or_default(), &message);
    assert!(matches!(cli_err, CliError::Denied(_)), "got {cli_err:?}");
    assert_eq!(format!("{:?}", cli_err.exit_code()), format!("{:?}", std::process::ExitCode::from(3)));
    fixture.shutdown().await;
}
