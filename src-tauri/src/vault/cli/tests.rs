//! Unit and live-broker integration tests for `ferryx-cli vault` and `vault mcp`.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::run_vault_cli as run_cli;
use crate::daemon::protocol::{DaemonRequest, DaemonResponse, DAEMON_PROTOCOL_VERSION};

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

use super::mcp_cmd::{
    run_mcp_subcommand, McpCmdContext, EXIT_DENIED, EXIT_FAILED, EXIT_OK, EXIT_USAGE,
};
use super::{
    mcp_help_text, vault_help_text, FerryxAgentClient, FerryxVaultTransport, VaultEndpoints,
};
use crate::vault::mcp_register::NoCliRunner;
use crate::vault::owner_ipc;

const CANARY: &str = "KFX-CANARY-7f3a9";
const STEP_TIMEOUT: Duration = Duration::from_secs(5);
const EXPECTED_MCP_TOOLS: [&str; 8] = [
    "browser_fill_login",
    "exec_with_secret",
    "http_request",
    "lease_status",
    "list_items",
    "need_secret",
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
        assert!(
            !haystack.contains(needle),
            "canary `{needle}` leaked: {haystack}"
        );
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
        let tasks =
            keyferryx_core::service::start_all(Arc::clone(&broker), vec![Box::new(endpoint)])
                .await
                .expect("start agent listener");
        Self {
            _root: root,
            broker,
            agent_socket,
            tasks,
        }
    }

    fn seed_canary_item(&self, title: &str) -> ItemId {
        self.broker
            .owner_item_add(&ItemInput {
                id: None,
                kind: ItemKind::ApiKey,
                title: title.to_owned(),
                username: None,
                secret: CANARY.to_owned(),
                origin: Some("https://api.example.test".to_owned()),
                tags: vec!["ci".to_owned()],
            })
            .expect("seed canary item")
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
    // The pinned keyferryx model defines Init, Approvals, Approve and Reject; keep them listed.
    for verb in [
        "mcp",
        "list",
        "add",
        "edit",
        "rm",
        "reveal",
        "request",
        "exec",
        "http",
        "leases",
        "revoke",
        "policy",
        "audit",
        "import",
        "devices",
        "status",
        "whoami",
        "init",
        "approvals",
        "approve",
        "reject",
    ] {
        assert!(help.contains(verb), "vault help missing `{verb}`:\n{help}");
    }
    for verb in ["list", "install", "uninstall", "--all"] {
        assert!(
            mcp_help.contains(verb),
            "vault mcp help missing `{verb}`:\n{mcp_help}"
        );
    }
}

#[test]
fn vault_mcp_list_install_and_uninstall_all_operate_inside_tempdir() {
    let home = TempDir::new().expect("tempdir");
    std::fs::write(home.path().join(".claude.json"), "{}").expect("seed claude config");
    let run = |argv: &[&str]| run_mcp(home.path(), argv);

    let (code, out, err) = run(&["list", "--json"]);
    assert_eq!(code, EXIT_OK, "stderr: {err}");
    let rows: Value = serde_json::from_str(&out).expect("list json");
    let rows = rows.as_array().expect("array");
    let supported = rows.iter().filter(|row| row["supported"] == true).count();
    let unsupported = rows.iter().filter(|row| row["supported"] == false).count();
    assert_eq!(supported, 4, "the four agents with a registration path");
    assert!(
        unsupported >= 1,
        "every other known agent is listed as unsupported"
    );
    assert_eq!(rows.len(), supported + unsupported);
    assert!(rows.iter().all(|r| r["enabled"] == false));

    let (code, out, err) = run(&["install", "mhc", "--json"]);
    assert_eq!(code, EXIT_OK, "stderr: {err}");
    assert_eq!(
        serde_json::from_str::<Value>(&out).expect("install json")["agent"],
        "mhc"
    );

    let (code, out, err) = run(&["list", "--json"]);
    assert_eq!(code, EXIT_OK, "stderr: {err}");
    let rows: Value = serde_json::from_str(&out).expect("list json");
    assert!(rows
        .as_array()
        .expect("array")
        .iter()
        .any(|r| r["agent"] == "mhc" && r["enabled"] == true));

    let (code, out, err) = run(&["uninstall", "--all", "--json"]);
    assert_eq!(code, EXIT_OK, "stderr: {err}");
    let outcomes: Value = serde_json::from_str(&out).expect("uninstall json");
    assert!(outcomes
        .as_array()
        .expect("array")
        .iter()
        .any(|r| r["agent"] == "mhc" && r["removed"] == true));

    let (code, out, err) = run(&["list", "--json"]);
    assert_eq!(code, EXIT_OK, "stderr: {err}");
    let rows: Value = serde_json::from_str(&out).expect("list after uninstall");
    assert!(rows
        .as_array()
        .expect("array")
        .iter()
        .all(|r| r["enabled"] == false));

    let (code, _out, err) = run(&["install", "cursor"]);
    assert_eq!(code, EXIT_USAGE);
    assert!(err.contains("AGENT_UNSUPPORTED"), "stderr: {err}");
}

fn run_mcp(home: &std::path::Path, argv: &[&str]) -> (i32, String, String) {
    let owned: Vec<String> = argv.iter().map(|word| (*word).to_owned()).collect();
    let runner = NoCliRunner;
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let mut ctx = McpCmdContext {
        home_override: Some(home),
        cli_runner: &runner,
        stdout: &mut out,
        stderr: &mut err,
    };
    let code = run_mcp_subcommand(&owned, &mut ctx);
    (
        code,
        String::from_utf8(out).expect("utf8 out"),
        String::from_utf8(err).expect("utf8 err"),
    )
}

fn backups_of(dir: &std::path::Path, file_name: &str) -> Vec<std::path::PathBuf> {
    let prefix = format!("{file_name}.ferryx-backup-");
    std::fs::read_dir(dir)
        .expect("read home")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(&prefix))
        })
        .collect()
}

#[test]
fn vault_mcp_install_on_user_entry_exits_denied_without_writing() {
    let home = TempDir::new().expect("tempdir");
    let cfg = home.path().join(".claude.json");
    let user_entry = "{\n  \"mcpServers\": {\n    \"ferryx-vault\": {\n      \"command\": \"/opt/ferryx/ferryx-cli\",\n      \"args\": [\"vault\", \"mcp\"],\n      \"env\": { \"CUSTOM\": \"1\" }\n    }\n  }\n}\n";
    std::fs::write(&cfg, user_entry).expect("seed user entry");

    let (code, out, err) = run_mcp(home.path(), &["install", "claude"]);
    assert_eq!(code, EXIT_DENIED, "stdout: {out}");
    assert!(err.contains("NAME_TAKEN"), "stderr: {err}");
    assert!(out.is_empty(), "a refusal prints nothing on stdout: {out}");
    assert_eq!(
        std::fs::read_to_string(&cfg).expect("read config"),
        user_entry
    );
    assert!(backups_of(home.path(), ".claude.json").is_empty());

    let (code, out, err) = run_mcp(home.path(), &["uninstall", "claude", "--json"]);
    assert_eq!(code, EXIT_OK, "stderr: {err}");
    let outcome: Value = serde_json::from_str(&out).expect("uninstall json");
    assert_eq!(outcome["removed"], false);
    assert_eq!(outcome["preservedUserEntry"], true);
    assert_eq!(
        std::fs::read_to_string(&cfg).expect("read config"),
        user_entry
    );
    assert!(backups_of(home.path(), ".claude.json").is_empty());
}

#[test]
fn vault_mcp_unparsable_config_exits_failed_without_backup() {
    let home = TempDir::new().expect("tempdir");
    let cfg = home.path().join(".claude.json");
    std::fs::write(&cfg, "{ not valid json").expect("seed broken config");

    for argv in [vec!["install", "claude"], vec!["uninstall", "claude"]] {
        let (code, out, err) = run_mcp(home.path(), &argv);
        assert_eq!(code, EXIT_FAILED, "argv {argv:?}, stdout: {out}");
        assert!(
            err.contains("CONFIG_UNPARSABLE"),
            "argv {argv:?}, stderr: {err}"
        );
        assert_eq!(
            std::fs::read_to_string(&cfg).expect("read config"),
            "{ not valid json"
        );
        assert!(backups_of(home.path(), ".claude.json").is_empty());
    }

    let (code, out, err) = run_mcp(home.path(), &["list"]);
    assert_eq!(code, EXIT_OK, "stderr: {err}");
    assert!(
        out.lines()
            .any(|line| line.starts_with("claude\t") && line.contains("CONFIG_UNPARSABLE")),
        "list reports the unparsable config: {out}"
    );
}

#[test]
fn vault_mcp_uninstall_all_prints_cleanups_and_still_fails_on_one_broken_config() {
    let home = TempDir::new().expect("tempdir");
    std::fs::write(home.path().join(".claude.json"), "{ not valid json").expect("seed broken");
    let mhc_dir = home.path().join(".omo").join("agent");
    std::fs::create_dir_all(&mhc_dir).expect("create mhc dir");
    std::fs::write(mhc_dir.join("mcp.json"), "{}").expect("seed mhc config");

    let (code, out, err) = run_mcp(home.path(), &["install", "mhc"]);
    assert_eq!(code, EXIT_OK, "stderr: {err}");
    assert!(
        out.contains("config-file"),
        "human install names the method: {out}"
    );

    let (code, out, err) = run_mcp(home.path(), &["uninstall", "--all"]);
    assert_eq!(code, EXIT_FAILED, "the broken config is still an error");
    assert!(err.contains("CONFIG_UNPARSABLE"), "stderr: {err}");
    assert!(
        out.lines().any(|line| line.starts_with("mhc: removed")),
        "the successful cleanup is reported despite the failure: {out}"
    );
    assert!(
        !out.contains("claude:"),
        "the failed agent contributes no outcome line: {out}"
    );
}

#[test]
fn vault_mcp_human_list_and_uninstall_labels_are_stable() {
    let home = TempDir::new().expect("tempdir");
    std::fs::write(home.path().join(".claude.json"), "{}").expect("seed config");

    let (code, out, err) = run_mcp(home.path(), &["list"]);
    assert_eq!(code, EXIT_OK, "stderr: {err}");
    assert!(
        out.lines()
            .any(|line| line.starts_with("claude\tdisabled\t")),
        "list prints agent, state, path: {out}"
    );

    assert!(
        out.lines().any(|line| line == "cursor\tunsupported"),
        "an agent without a registration path says so instead of looking disabled: {out}"
    );

    let (code, out, err) = run_mcp(home.path(), &["install", "claude"]);
    assert_eq!(code, EXIT_OK, "stderr: {err}");
    assert!(
        out.starts_with("claude: installed (config-file) at "),
        "{out}"
    );

    let (code, out, err) = run_mcp(home.path(), &["install", "claude"]);
    assert_eq!(code, EXIT_OK, "stderr: {err}");
    assert!(
        out.starts_with("claude: installed (already-installed) at "),
        "{out}"
    );

    let (code, out, err) = run_mcp(home.path(), &["uninstall", "claude"]);
    assert_eq!(code, EXIT_OK, "stderr: {err}");
    assert!(out.starts_with("claude: removed ("), "{out}");

    let (code, out, err) = run_mcp(home.path(), &["uninstall", "claude"]);
    assert_eq!(code, EXIT_OK, "stderr: {err}");
    assert!(out.starts_with("claude: not installed ("), "{out}");
}

#[test]
fn vault_mcp_rejects_bad_usage_before_touching_any_config() {
    let home = TempDir::new().expect("tempdir");
    let cfg = home.path().join(".claude.json");
    std::fs::write(&cfg, "{}").expect("seed config");

    for argv in [
        vec!["install"],
        vec!["uninstall"],
        vec!["uninstall", "--all", "claude"],
        vec!["list", "--all"],
        vec!["list", "--nope"],
        vec!["frobnicate"],
    ] {
        let (code, out, err) = run_mcp(home.path(), &argv);
        assert_eq!(code, EXIT_USAGE, "argv {argv:?}, stdout: {out}");
        assert!(
            err.starts_with("ferryx-cli vault mcp: "),
            "argv {argv:?}, stderr: {err}"
        );
    }
    assert_eq!(std::fs::read_to_string(&cfg).expect("read config"), "{}");
    assert!(backups_of(home.path(), ".claude.json").is_empty());
}

#[test]
fn vault_mcp_extraction_skips_global_flags_before_the_verb() {
    let words =
        |items: &[&str]| -> Vec<String> { items.iter().map(|word| (*word).to_owned()).collect() };
    assert_eq!(
        super::extract_mcp_args(&words(&["--json", "mcp", "list"])),
        Some((words(&["list", "--json"]), None))
    );
    assert_eq!(
        super::extract_mcp_args(&words(&["--home", "/tmp/kfx", "mcp", "install", "claude"])),
        Some((words(&["install", "claude"]), Some("/tmp/kfx".to_owned())))
    );
    assert_eq!(
        super::extract_mcp_args(&words(&["--home=/tmp/kfx", "mcp"])),
        Some((Vec::new(), Some("/tmp/kfx".to_owned()))),
        "no verb after `mcp` is the stdio server"
    );
    assert_eq!(super::extract_mcp_args(&words(&["list"])), None);
    assert_eq!(super::extract_mcp_args(&words(&["daemon"])), None);
}

#[test]
fn vault_mcp_refuses_home_flag_for_registration_instead_of_using_the_wrong_home() {
    let other = TempDir::new().expect("tempdir");
    let other_arg = other.path().to_string_lossy().into_owned();

    let home_arg = other_arg.as_str();
    for argv in [
        vec!["ferryx-cli", "vault", "--home", home_arg, "mcp", "list"],
        vec![
            "ferryx-cli",
            "vault",
            "--home",
            home_arg,
            "mcp",
            "uninstall",
            "--all",
        ],
    ] {
        let args: Vec<String> = argv.into_iter().map(str::to_owned).collect();
        let code = run_cli(&args);
        assert_eq!(
            format!("{code:?}"),
            format!("{:?}", std::process::ExitCode::from(2)),
            "an ambiguous --home is a usage error, not a silent wrong-directory operation"
        );
    }
}

#[cfg(unix)]
#[test]
fn vault_mcp_install_runs_the_agent_cli_with_the_stable_alias_and_exact_argv() {
    use std::os::unix::fs::PermissionsExt as _;

    let home = TempDir::new().expect("tempdir");
    let alias = home.path().join(".local").join("bin").join("ferryx-cli");
    std::fs::create_dir_all(alias.parent().expect("alias parent")).expect("create alias dir");
    std::fs::write(&alias, "#!/bin/sh\n").expect("seed stable alias");
    std::fs::set_permissions(&alias, std::fs::Permissions::from_mode(0o755)).expect("chmod alias");
    // No `.claude.json` yet: the vendor CLI is only trusted to create a first config. Once the
    // user has one, Ferryx splices its entry in place so the user's bytes are preserved.

    let bin_dir = home.path().join("bin");
    std::fs::create_dir_all(&bin_dir).expect("create bin dir");
    let argv_log = home.path().join("recorded-argv.txt");
    let stub = bin_dir.join("claude");
    std::fs::write(
        &stub,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{}\"\n",
            argv_log.display()
        ),
    )
    .expect("write stub");
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).expect("chmod stub");

    let runner = crate::vault::mcp_register::SystemCliRunner::with_search_dirs(vec![bin_dir]);
    let args: Vec<String> = ["install", "claude"]
        .iter()
        .map(|word| (*word).to_owned())
        .collect();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let mut ctx = McpCmdContext {
        home_override: Some(home.path()),
        cli_runner: &runner,
        stdout: &mut out,
        stderr: &mut err,
    };
    let code = run_mcp_subcommand(&args, &mut ctx);
    assert_eq!(code, EXIT_OK, "stderr: {}", String::from_utf8_lossy(&err));
    assert!(
        String::from_utf8_lossy(&out).starts_with("claude: installed (cli) at "),
        "the vendor-CLI path is reported as `cli`"
    );

    let recorded: Vec<String> = std::fs::read_to_string(&argv_log)
        .expect("stub recorded argv")
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(recorded.len(), 9, "argv: {recorded:?}");
    assert_eq!(
        recorded[..6].to_vec(),
        vec!["mcp", "add", "--scope", "user", "ferryx-vault", "--"],
        "argv: {recorded:?}"
    );
    assert_eq!(
        recorded[7..].to_vec(),
        vec!["vault", "mcp"],
        "argv: {recorded:?}"
    );
    let executable = &recorded[6];
    assert!(
        executable.ends_with("ferryx-cli") || executable.ends_with("ferryx-cli.exe"),
        "the registered command runs ferryx-cli, got `{executable}`"
    );
    assert!(
        !executable.contains("target/debug") && !executable.contains("target/release"),
        "the registered command must not pin a build-tree path, got `{executable}`"
    );
    assert!(
        !home.path().join(".claude.json").exists(),
        "the vendor CLI owns the write (the stub writes nothing), so Ferryx must not create it"
    );
}

#[test]
fn vault_daemon_is_refused_regardless_of_global_flag_placement() {
    for argv in [
        vec!["ferryx-cli", "vault", "daemon"],
        vec!["ferryx-cli", "vault", "--json", "daemon"],
        vec![
            "ferryx-cli",
            "vault",
            "--home",
            "/tmp/keyferryx-home",
            "daemon",
        ],
    ] {
        let args: Vec<String> = argv.iter().map(|word| (*word).to_owned()).collect();
        let code = run_cli(&args);
        assert_eq!(
            format!("{code:?}"),
            format!("{:?}", std::process::ExitCode::from(2)),
            "argv: {argv:?}"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn vault_status_reports_live_broker_readiness() {
    let fixture = LiveBrokerFixture::start(vec![]).await;
    let daemon_socket = fixture._root.path().join("daemon.sock");
    let args: Vec<String> = ["ferryx-cli", "vault", "--json", "status", "--json"]
        .iter()
        .map(|word| (*word).to_owned())
        .collect();
    let (agent_socket, daemon_socket) = (fixture.agent_socket.clone(), daemon_socket.clone());
    let code = tokio::task::spawn_blocking(move || {
        super::test_run_vault_cli_with_endpoints(&args, &agent_socket, &daemon_socket)
    });
    let code = tokio::time::timeout(STEP_TIMEOUT, code)
        .await
        .expect("bounded live status call")
        .expect("blocking vault CLI call");
    assert_eq!(
        format!("{code:?}"),
        format!("{:?}", std::process::ExitCode::SUCCESS)
    );
    fixture.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn vault_status_falls_back_to_daemon_when_broker_is_unavailable() {
    let root = TempDir::new().expect("tempdir");
    let agent_socket = root.path().join("vault-agent.sock");
    let socket = root.path().join("daemon.sock");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700))
            .expect("secure daemon runtime dir");
    }
    let listener = tokio::net::UnixListener::bind(&socket).expect("bind daemon peer");
    let peer = async {
        let (stream, _) = listener.accept().await.expect("connect");
        let (reader, mut writer) = stream.into_split();
        let mut reader = BufReader::new(reader);
        let mut line = String::new();
        reader.read_line(&mut line).await.expect("read handshake");
        writer
            .write_all(
                format!(
                    "{{\"type\":\"handshakeOk\",\"version\":{DAEMON_PROTOCOL_VERSION},\"pid\":1,\"epoch\":1}}\n"
                )
                .as_bytes(),
            )
            .await
            .expect("write handshake");
        line.clear();
        reader
            .read_line(&mut line)
            .await
            .expect("read status request");
        assert!(matches!(
            serde_json::from_str::<DaemonRequest>(&line).expect("parse status request"),
            DaemonRequest::VaultStatusV1
        ));
        let response = DaemonResponse::VaultStatusV1Ok {
            status: crate::vault::VaultBrokerStatus {
                ready: false,
                code: Some(crate::vault::VaultBrokerErrorCode::BrokerUnavailable),
                writer_epoch: 9,
            },
        };
        let mut bytes = serde_json::to_vec(&response).expect("serialize status response");
        bytes.push(b'\n');
        writer
            .write_all(&bytes)
            .await
            .expect("write status response");
    };
    let socket_copy = socket.clone();
    let args: Vec<String> = ["ferryx-cli", "vault", "status", "--json"]
        .iter()
        .map(|word| (*word).to_owned())
        .collect();
    let call = async {
        tokio::task::spawn_blocking(move || {
            super::test_run_vault_cli_with_endpoints(&args, &agent_socket, &socket_copy)
        })
        .await
        .expect("blocking vault CLI call")
    };
    let (_, code) = tokio::time::timeout(STEP_TIMEOUT, async move { tokio::join!(peer, call) })
        .await
        .expect("bounded status exchange");
    assert_eq!(
        format!("{code:?}"),
        format!("{:?}", std::process::ExitCode::SUCCESS)
    );
}

#[cfg(unix)]
#[tokio::test]
async fn vault_list_against_live_broker_returns_metadata_without_canary() {
    let fixture = LiveBrokerFixture::start(vec![Ok(PresenceMethod::Scripted); 4]).await;
    let item_id = fixture.seed_canary_item("prod-api-key");
    let cap = fixture
        .broker
        .owner_mint_session_capability("ferryx:ws:cli-test")
        .expect("mint");
    let transport = FerryxVaultTransport::new(fixture.endpoints(Some(cap)));

    let probe_err = transport
        .call(Surface::Owner, "owner_items_list", json!({}))
        .await
        .expect_err("probe");
    assert!(
        probe_err.to_string().contains("METHOD_NOT_AVAILABLE"),
        "{probe_err}"
    );

    let items = transport
        .call(Surface::Agent, "list_items", json!({}))
        .await
        .expect("list_items");
    let serialized = serde_json::to_string(&items).expect("serialize items");
    let item_id_str = String::from(item_id);
    assert!(
        serialized.contains("prod-api-key") && serialized.contains(&item_id_str),
        "{serialized}"
    );
    assert_no_canary(&serialized);

    let whoami = transport
        .call(Surface::Agent, "hello", json!({}))
        .await
        .expect("hello");
    assert_eq!(whoami["principal"], "ferryx:ws:cli-test");

    let args = vec![
        std::ffi::OsString::from("list"),
        std::ffi::OsString::from("--json"),
    ];
    let exit = keyferryx::cli::run(&args, &transport).await;
    assert_eq!(
        format!("{exit:?}"),
        format!("{:?}", std::process::ExitCode::SUCCESS)
    );

    fixture.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn vault_mcp_over_duplex_answers_initialize_and_tools_list_with_pure_json() {
    let fixture = LiveBrokerFixture::start(vec![Ok(PresenceMethod::Scripted); 4]).await;
    let _item_id = fixture.seed_canary_item("mcp-visible-title");
    let cap = fixture
        .broker
        .owner_mint_session_capability("ferryx:ws:mcp-test")
        .expect("mint");
    let client = Arc::new(FerryxAgentClient::new(fixture.endpoints(Some(cap))));

    let (server_io, client_io) = duplex(64 * 1024);
    let server_task = tokio::spawn(async move {
        let svc = keyferryx::mcp::serve_agent_client(client, server_io)
            .await
            .expect("start MCP");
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
    tokio::time::timeout(STEP_TIMEOUT, exchange)
        .await
        .expect("timeout")
        .expect("duplex I/O");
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
    let fixture = LiveBrokerFixture::start(vec![
        Ok(PresenceMethod::Scripted),
        Err(PresenceError::Denied),
    ])
    .await;
    let item_id = String::from(fixture.seed_canary_item("secret-title"));

    let err = owner_ipc::dispatch(
        &fixture.broker,
        "req-1".to_owned(),
        json!({ "method": "reveal", "params": { "id": item_id } }),
    )
    .await
    .expect_err("presence denial must refuse reveal");
    let (message, code, _details) = err.to_daemon_error();
    assert_eq!(code.as_deref(), Some("PRESENCE_DENIED"));

    let cli_err = CliError::from_code(code.as_deref().unwrap_or_default(), &message);
    assert!(matches!(cli_err, CliError::Denied(_)), "got {cli_err:?}");
    assert_eq!(
        format!("{:?}", cli_err.exit_code()),
        format!("{:?}", std::process::ExitCode::from(3))
    );
    fixture.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn vault_devices_reaches_device_list_handler() {
    let root = TempDir::new().expect("tempdir");
    let agent_socket = root.path().join("vault-agent.sock");
    let socket = root.path().join("daemon.sock");
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700))
            .expect("secure daemon runtime dir");
    }
    let listener = tokio::net::UnixListener::bind(&socket).expect("bind daemon peer");
    let peer = async {
        let (stream, _) = listener.accept().await.expect("connect");
        let (reader, mut writer) = stream.into_split();
        let mut reader = BufReader::new(reader);
        let mut line = String::new();
        reader.read_line(&mut line).await.expect("read handshake");
        writer
            .write_all(
                format!(
                    "{{\"type\":\"handshakeOk\",\"version\":{DAEMON_PROTOCOL_VERSION},\"pid\":1,\"epoch\":1}}\n"
                )
                .as_bytes(),
            )
            .await
            .expect("write handshake");
        line.clear();
        reader.read_line(&mut line).await.expect("read request");
        let request: DaemonRequest = serde_json::from_str(&line).expect("parse daemon request");
        let DaemonRequest::VaultOwnerV1 { op } = request else {
            panic!("expected VaultOwnerV1 request");
        };
        assert_eq!(op["method"], "devices.list");
        assert_eq!(op["params"], json!({}));
        let response = DaemonResponse::VaultOwnerV1Ok {
            result: json!([
                { "deviceId": "dev-1", "name": "primary", "addedAtMs": 1 }
            ]),
        };
        let mut bytes = serde_json::to_vec(&response).expect("serialize response");
        bytes.push(b'\n');
        writer.write_all(&bytes).await.expect("write response");
    };
    let socket_copy = socket.clone();
    let args: Vec<String> = ["ferryx-cli", "vault", "devices", "--json"]
        .iter()
        .map(|word| (*word).to_owned())
        .collect();
    let call = async {
        tokio::task::spawn_blocking(move || {
            super::test_run_vault_cli_with_endpoints(&args, &agent_socket, &socket_copy)
        })
        .await
        .expect("blocking vault CLI call")
    };
    let (_, code) = tokio::time::timeout(STEP_TIMEOUT, async move { tokio::join!(peer, call) })
        .await
        .expect("bounded devices exchange");
    assert_eq!(
        format!("{code:?}"),
        format!("{:?}", std::process::ExitCode::SUCCESS)
    );
}

#[cfg(unix)]
#[tokio::test]
async fn vault_holder_and_approver_send_expected_daemon_methods_and_params() {
    let cases: &[(&[&str], &str, Value)] = &[
        (&["ferryx-cli", "vault", "holder"], "holder.get", json!({})),
        (
            &["ferryx-cli", "vault", "holder", "show"],
            "holder.get",
            json!({}),
        ),
        (
            &["ferryx-cli", "vault", "holder", "use", "host-42"],
            "holder.set",
            json!({ "host_id": "host-42" }),
        ),
        (
            &["ferryx-cli", "vault", "holder", "local"],
            "holder.set",
            json!({ "host_id": null }),
        ),
        (
            &["ferryx-cli", "vault", "approver"],
            "approver.list",
            json!({}),
        ),
        (
            &["ferryx-cli", "vault", "approver", "list"],
            "approver.list",
            json!({}),
        ),
        (
            &["ferryx-cli", "vault", "approver", "requests"],
            "approver.requests",
            json!({}),
        ),
        (
            &["ferryx-cli", "vault", "approver", "accept", "dev-1"],
            "approver.accept",
            json!({ "id": "dev-1" }),
        ),
        (
            &["ferryx-cli", "vault", "approver", "dismiss", "dev-2"],
            "approver.dismiss",
            json!({ "id": "dev-2" }),
        ),
        (
            &["ferryx-cli", "vault", "approver", "remove", "dev-3"],
            "approver.remove",
            json!({ "id": "dev-3" }),
        ),
    ];

    let root = TempDir::new().expect("tempdir");
    let agent_socket = root.path().join("vault-agent.sock");
    let socket = root.path().join("daemon.sock");
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700))
            .expect("secure daemon runtime dir");
    }
    let listener = tokio::net::UnixListener::bind(&socket).expect("bind daemon peer");

    for (raw_args, expected_method, expected_params) in cases {
        let peer = async {
            let (stream, _) = listener.accept().await.expect("connect");
            let (reader, mut writer) = stream.into_split();
            let mut reader = BufReader::new(reader);
            let mut line = String::new();
            reader.read_line(&mut line).await.expect("read handshake");
            writer
                .write_all(
                    format!(
                        "{{\"type\":\"handshakeOk\",\"version\":{DAEMON_PROTOCOL_VERSION},\"pid\":1,\"epoch\":1}}\n"
                    )
                    .as_bytes(),
                )
                .await
                .expect("write handshake");
            line.clear();
            reader.read_line(&mut line).await.expect("read request");
            let request: DaemonRequest = serde_json::from_str(&line).expect("parse daemon request");
            let DaemonRequest::VaultOwnerV1 { op } = request else {
                panic!("expected VaultOwnerV1 request");
            };
            assert_eq!(op["method"], *expected_method, "args: {raw_args:?}");
            assert_eq!(op["params"], *expected_params, "args: {raw_args:?}");
            let response = DaemonResponse::VaultOwnerV1Ok {
                result: json!({ "ok": true }),
            };
            let mut bytes = serde_json::to_vec(&response).expect("serialize response");
            bytes.push(b'\n');
            writer.write_all(&bytes).await.expect("write response");
        };
        let socket_copy = socket.clone();
        let agent_copy = agent_socket.clone();
        let args: Vec<String> = raw_args.iter().map(|word| (*word).to_owned()).collect();
        let call = async {
            tokio::task::spawn_blocking(move || {
                super::test_run_vault_cli_with_endpoints(&args, &agent_copy, &socket_copy)
            })
            .await
            .expect("blocking vault CLI call")
        };
        let (_, code) = tokio::time::timeout(STEP_TIMEOUT, async move { tokio::join!(peer, call) })
            .await
            .expect("bounded daemon verb exchange");
        assert_eq!(
            format!("{code:?}"),
            format!("{:?}", std::process::ExitCode::SUCCESS),
            "args: {raw_args:?}"
        );
    }
}

#[test]
fn vault_holder_and_approver_reject_missing_and_unknown_arguments() {
    let invalid_cases: &[&[&str]] = &[
        &["ferryx-cli", "vault", "holder", "use"],
        &["ferryx-cli", "vault", "holder", "bogus"],
        &["ferryx-cli", "vault", "holder", "show", "extra"],
        &["ferryx-cli", "vault", "approver", "accept"],
        &["ferryx-cli", "vault", "approver", "dismiss"],
        &["ferryx-cli", "vault", "approver", "remove"],
        &["ferryx-cli", "vault", "approver", "bogus"],
    ];
    for raw_args in invalid_cases {
        let args: Vec<String> = raw_args.iter().map(|word| (*word).to_owned()).collect();
        let code = run_cli(&args);
        assert_eq!(
            format!("{code:?}"),
            format!("{:?}", std::process::ExitCode::from(2)),
            "args: {raw_args:?}"
        );
    }
}
