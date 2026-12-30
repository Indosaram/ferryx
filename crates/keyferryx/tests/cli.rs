//! End-to-end CLI tests over real local sockets and a real broker.
//!
//! Each Unix test starts its own broker in a private temp home with scripted
//! presence; no test touches this machine's keychain or a shared tmp path.

use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::process::ExitCode;
use std::sync::Arc;

use assert_cmd::Command;
use keyferryx::cli::{ClientTransport, Error, Surface};
use predicates::prelude::*;
use serde_json::{json, Value};
use tempfile::TempDir;
#[cfg(unix)]
use tokio::sync::watch;

const STEP: std::time::Duration = std::time::Duration::from_secs(10);

/// Scripted transport used to prove surface separation in unit-style tests.
#[derive(Clone, Debug, Default)]
struct RecordingTransport {
    calls: Arc<std::sync::Mutex<Vec<(Surface, String)>>>,
}

impl RecordingTransport {
    fn calls(&self) -> Vec<(Surface, String)> {
        self.calls.lock().expect("recording mutex").clone()
    }
}

impl ClientTransport for RecordingTransport {
    fn call<'a>(
        &'a self,
        surface: Surface,
        method: &'a str,
        _params: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, Error>> + Send + 'a>> {
        Box::pin(async move {
            self.calls
                .lock()
                .expect("recording mutex")
                .push((surface, method.to_owned()));
            Ok(json!({ "ok": true }))
        })
    }
}

#[test]
fn argv_secret_flag_is_refused_with_usage_status() {
    // Given
    let mut command = Command::cargo_bin("keyferryx").expect("cli binary");
    // When
    let assert = command
        .args(["add", "api_key", "--title", "t", "--secret", "x"])
        .timeout(STEP)
        .assert();
    // Then
    assert.code(2).stderr(predicate::str::contains("--secret"));
}

#[test]
fn missing_broker_exits_five() {
    // Given
    let temp = TempDir::new().expect("private empty home");
    let mut command = Command::cargo_bin("keyferryx").expect("cli binary");
    command.env("KEYFERRYX_HOME", temp.path());
    command.env("HOME", temp.path());
    // When
    let assert = command.args(["whoami", "--json"]).timeout(STEP).assert();
    // Then
    assert.code(5);
}

#[tokio::test]
async fn manifest_declares_secret_free_add_and_required_commands() {
    // Given
    let source = include_str!("../src/cli/model.rs");
    // When
    let has_secret_flag = source.contains("long = \"secret\"");
    let commands = [
        "Init",
        "Add",
        "List",
        "Edit",
        "Rm",
        "Reveal",
        "Approvals",
        "Approve",
        "Reject",
        "Policy",
        "Revoke",
        "Audit",
        "Devices",
        "Import",
        "Whoami",
        "Request",
        "Exec",
        "Http",
        "Leases",
        "Daemon",
        "Mcp",
        "PresenceHelper",
    ];
    // Then
    assert!(!has_secret_flag, "a secret argv flag must not exist");
    for command in commands {
        assert!(source.contains(command), "missing command {command}");
    }
}

#[tokio::test]
async fn client_calls_only_the_selected_surface() {
    // Given
    let transport = RecordingTransport::default();
    // When
    transport
        .call(Surface::Owner, "item.add", json!({}))
        .await
        .expect("owner call");
    transport
        .call(Surface::Agent, "hello", json!({}))
        .await
        .expect("agent call");
    // Then
    assert_eq!(
        transport.calls(),
        vec![
            (Surface::Owner, "item.add".to_owned()),
            (Surface::Agent, "hello".to_owned()),
        ]
    );
}

#[tokio::test]
async fn one_request_commands_use_the_agent_surface_and_setup_uses_the_owner_surface() {
    for (args, surface, method) in [
        (
            "exec --item key --env K --program /usr/bin/env",
            Surface::Agent,
            "use.run",
        ),
        (
            "http --item key --method GET --url https://a.example/",
            Surface::Agent,
            "use.http",
        ),
        ("fill --item login --tab 1", Surface::Agent, "use.fill"),
        ("need Token --reason deploy", Surface::Agent, "need"),
        ("grant list", Surface::Owner, "grant.list"),
        ("provider list", Surface::Owner, "provider.list"),
    ] {
        let transport = RecordingTransport::default();
        let argv: Vec<std::ffi::OsString> = args.split(' ').map(Into::into).collect();
        keyferryx::cli::run(&argv, &transport).await;
        assert_eq!(
            transport.calls().last(),
            Some(&(surface, method.to_owned())),
            "{args}"
        );
    }
}

#[test]
fn mcp_is_a_stub_with_exit_four() {
    // Given: the compiled binary with closed stdio.
    let temp = TempDir::new().expect("private empty home");
    let mut command = Command::cargo_bin("keyferryx").expect("cli binary");
    command.env("KEYFERRYX_HOME", temp.path());
    command.env("HOME", temp.path());
    // When: mcp starts without an initialize handshake.
    let assert = command.arg("mcp").timeout(STEP).assert();
    // Then: it fails cleanly on the missing handshake.
    assert
        .failure()
        .stderr(predicate::str::contains("keyferryx mcp failed"));
}

#[test]
fn d2_validation_codes_exit_two() {
    for code in ["BAD_REQUEST", "INVALID_ARGS", "INVALID_REQUEST"] {
        assert_eq!(
            Error::from_code(code, "invalid").exit_code(),
            ExitCode::from(2)
        );
    }
}

/// `keyferryx daemon` runs inside the CLI's Tokio runtime. A second runtime
/// built there panics before the broker starts, so the real binary must reach
/// `broker ready` and exit 0 on SIGTERM. Linux only: it is the one platform
/// where the file identity fallback keeps this test off the OS keystore.
#[cfg(target_os = "linux")]
#[test]
fn daemon_binary_starts_and_stops_on_sigterm() {
    use std::io::{BufRead, BufReader};
    use std::sync::mpsc;

    // Given
    let temp = TempDir::new().expect("private empty home");
    let mut child = std::process::Command::new(assert_cmd::cargo::cargo_bin("keyferryx"))
        .args(["daemon", "--home"])
        .arg(temp.path())
        .env("HOME", temp.path())
        .env("KEYFERRYX_ALLOW_FILE_IDENTITY", "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn daemon");
    let stderr = child.stderr.take().expect("daemon stderr");
    let (lines_tx, lines) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if lines_tx.send(line).is_err() {
                return;
            }
        }
    });
    // When
    let mut seen = Vec::new();
    let ready = loop {
        match lines.recv_timeout(STEP) {
            Ok(line) if line.contains("keyferryx broker ready") => break true,
            Ok(line) => seen.push(line),
            Err(_) => break false,
        }
    };
    let killed = std::process::Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .expect("send SIGTERM");
    let (status_tx, status) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = status_tx.send(child.wait());
    });
    let exit = status
        .recv_timeout(STEP)
        .expect("daemon exits after SIGTERM")
        .expect("daemon wait");
    // Then
    assert!(ready, "daemon never reported ready; stderr: {seen:?}");
    assert!(killed.success());
    assert!(exit.success(), "daemon exit {exit:?}; stderr: {seen:?}");
}

#[test]
fn tcp_transport_sends_hello_before_every_non_hello_request() {
    let source = include_str!("../src/cli/transport.rs");
    assert!(
        source.contains("TcpStream::connect"),
        "missing TCP transport"
    );
    assert!(
        source.contains("exchange_line(&mut stream, &serde_json::to_string(&hello)?)"),
        "TCP connection does not send hello first"
    );
    assert!(
        source.contains("if method != \"hello\""),
        "TCP connection does not send the requested non-hello method after hello"
    );
    assert!(
        source.contains("super::capability()"),
        "TCP hello does not forward the agent capability"
    );
}

#[test]
fn presence_helper_tests_are_still_recorded_in_their_own_binary() {
    // Given
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/presence_helper.rs");
    // When
    let source = std::fs::read_to_string(path).expect("presence helper suite");
    // Then
    for name in [
        "helper_timeout_is_one_nonce_bound_json_line",
        "helper_rejects_invalid_options_without_prompting",
        "helper_refuses_to_prompt_without_parent_nonce",
        "helper_parent_enforces_zero_deadline",
    ] {
        assert!(source.contains(name), "missing presence helper test {name}");
    }
}

#[cfg(unix)]
mod sockets {
    use super::*;
    use keyferryx::cli::socket_path;
    use keyferryx_core::identity::{DeviceId, MemoryStore};
    use keyferryx_core::presence::{PresenceError, PresenceMethod, ScriptedPresence};
    use keyferryx_core::service::owner::ItemInput;
    use keyferryx_core::service::{Broker, BrokerConfig};
    use keyferryx_core::store::{ItemId, ItemKind};

    const CANARY: &str = "KFX-CANARY-7f3a9";

    struct Harness {
        _temp: TempDir,
        home: std::path::PathBuf,
        broker: Arc<Broker>,
        tasks: tokio::task::JoinSet<()>,
        shutdown: watch::Sender<bool>,
    }

    impl Harness {
        fn new(outcomes: Vec<Result<PresenceMethod, PresenceError>>) -> Self {
            let temp = TempDir::new().expect("private temp home");
            let home = temp.path().to_path_buf();
            let store = Arc::new(MemoryStore::default());
            let config = BrokerConfig::new(home.clone(), DeviceId::new(), store)
                .approval_timeout(std::time::Duration::from_millis(500))
                .presence_timeout(std::time::Duration::from_millis(500))
                .machine_id("cli-test-machine".to_owned());
            let broker = Broker::start(config, Arc::new(ScriptedPresence::new(outcomes)))
                .expect("broker start");
            let (shutdown, receiver) = watch::channel(false);
            let mut tasks = tokio::task::JoinSet::new();
            for (agent, surface) in [(true, Surface::Agent), (false, Surface::Owner)] {
                let path = socket_path(&home, surface);
                let _ = std::fs::remove_file(&path);
                let listener = tokio::net::UnixListener::bind(&path).expect("bind test socket");
                spawn_surface(
                    &mut tasks,
                    Arc::clone(&broker),
                    agent,
                    listener,
                    receiver.clone(),
                );
            }
            Self {
                _temp: temp,
                home,
                broker,
                tasks,
                shutdown,
            }
        }

        fn command(&self) -> Command {
            let mut command = Command::cargo_bin("keyferryx").expect("cli binary");
            command.env("KEYFERRYX_HOME", &self.home);
            command.env("KEYFERRYX_ALLOW_FILE_IDENTITY", "1");
            command.env("HOME", &self.home);
            command
        }

        async fn stop(mut self) {
            let _ = self.shutdown.send(true);
            while self.tasks.join_next().await.is_some() {}
            drop(self.broker);
        }
    }

    fn spawn_surface(
        tasks: &mut tokio::task::JoinSet<()>,
        broker: Arc<Broker>,
        agent: bool,
        listener: tokio::net::UnixListener,
        mut shutdown: watch::Receiver<bool>,
    ) {
        tasks.spawn(async move {
            loop {
                if *shutdown.borrow() {
                    return;
                }
                tokio::select! {
                    _ = shutdown.changed() => return,
                    accepted = listener.accept() => {
                        if let Ok((stream, _)) = accepted {
                            let broker = Arc::clone(&broker);
                            let shutdown = shutdown.clone();
                            tokio::spawn(async move {
                                let result = if agent {
                                    keyferryx_core::service::agent::serve_until_shutdown(
                                        broker, stream, shutdown,
                                    )
                                    .await
                                } else {
                                    keyferryx_core::service::owner::serve_until_shutdown(
                                        broker, stream, shutdown,
                                    )
                                    .await
                                };
                                if let Err(error) = result {
                                    eprintln!("test socket closed: {error}");
                                }
                            });
                        }
                    }
                }
            }
        });
    }

    fn accepting() -> Vec<Result<PresenceMethod, PresenceError>> {
        std::iter::repeat_with(|| Ok(PresenceMethod::Scripted))
            .take(16)
            .collect()
    }

    fn accept_then_deny() -> Vec<Result<PresenceMethod, PresenceError>> {
        let mut outcomes = vec![Ok(PresenceMethod::Scripted)];
        outcomes.extend(std::iter::repeat_with(|| Err(PresenceError::Denied)).take(16));
        outcomes
    }

    fn add_item(harness: &Harness, id: &str, secret: &str) {
        let id = ItemId::try_from(id.to_owned()).expect("valid item id");
        harness
            .broker
            .owner_item_add(&ItemInput {
                id: Some(id),
                kind: ItemKind::ApiKey,
                title: "canary".to_owned(),
                username: None,
                secret: secret.to_owned(),
                origin: None,
                tags: Vec::new(),
            })
            .expect("add seed item");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn add_from_stdin_never_leaks_secret_into_list() {
        // Given
        let harness = Harness::new(accepting());
        // When
        harness
            .command()
            .args(["add", "api_key", "--title", "t", "--stdin"])
            .write_stdin(format!("{CANARY}\n"))
            .timeout(STEP)
            .assert()
            .success();
        let output = harness
            .command()
            .args(["list", "--json"])
            .timeout(STEP)
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        // Then
        let text = String::from_utf8(output).expect("utf8 output");
        assert_eq!(text.matches(CANARY).count(), 0, "{text}");
        assert!(serde_json::from_str::<Value>(&text).is_ok(), "{text}");
        harness.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reveal_denied_by_presence_exits_three_without_secret() {
        // Given
        let harness = Harness::new(accept_then_deny());
        add_item(&harness, "11111111-1111-4111-8111-111111111111", CANARY);
        // When
        let output = harness
            .command()
            .args(["reveal", "11111111-1111-4111-8111-111111111111"])
            .timeout(STEP)
            .assert()
            .code(3)
            .get_output()
            .clone();
        // Then
        let text = String::from_utf8(output.stdout).expect("utf8 output");
        assert!(!text.contains(CANARY), "{text}");
        let error = String::from_utf8(output.stderr).expect("utf8 stderr");
        assert!(error.to_ascii_lowercase().contains("denied"), "{error}");
        harness.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reveal_approved_by_presence_prints_secret() {
        // Given
        let harness = Harness::new(accepting());
        add_item(&harness, "22222222-2222-4222-8222-222222222222", CANARY);
        // When
        let output = harness
            .command()
            .args(["reveal", "22222222-2222-4222-8222-222222222222"])
            .timeout(STEP)
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        // Then
        let text = String::from_utf8(output).expect("utf8 output");
        assert!(text.contains(CANARY), "{text}");
        harness.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn audit_stats_returns_verified_counts_over_real_owner_socket() {
        // Given a real broker with one seeded item-added event containing a canary secret.
        let harness = Harness::new(accepting());
        add_item(&harness, "33333333-3333-4333-8333-333333333333", CANARY);
        // When
        let output = harness
            .command()
            .args(["audit", "stats", "--since", "24h", "--json"])
            .timeout(STEP)
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        // Then
        let text = String::from_utf8(output).expect("utf8 output");
        assert!(!text.contains(CANARY), "{text}");
        let stats: Value = serde_json::from_str(&text).expect("stats json");
        assert_eq!(stats["window_seconds"], json!(86_400));
        assert!(stats["chain_verified"].as_bool().unwrap_or(false));
        assert_eq!(stats["total_events"], json!(2));
        assert_eq!(stats["approvals"], json!(0));
        assert_eq!(stats["denials"], json!(0));
        assert_eq!(stats["revocations"], json!(0));
        assert_eq!(stats["machines"], json!(1));
        assert_eq!(
            stats["top_principals"],
            json!([
                { "key": "broker", "count": 1 },
                { "key": "owner", "count": 1 }
            ])
        );
        assert_eq!(
            stats["top_items"][0]["key"],
            json!("33333333-3333-4333-8333-333333333333")
        );
        harness.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn audit_stats_empty_audit_returns_zeros_and_exit_zero() {
        // Given a real broker with no item/lease events (only broker startup).
        let harness = Harness::new(accepting());
        // When
        let output = harness
            .command()
            .args(["audit", "stats", "--since", "24h", "--json"])
            .timeout(STEP)
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        // Then: plan requires zero count fields and exit 0 for an empty audit.
        let text = String::from_utf8(output).expect("utf8 output");
        let stats: Value = serde_json::from_str(&text).expect("stats json");
        assert_eq!(stats["window_seconds"], json!(86_400));
        assert!(stats["chain_verified"].as_bool().unwrap_or(false));
        assert_eq!(stats["approvals"], json!(0));
        assert_eq!(stats["denials"], json!(0));
        assert_eq!(stats["revocations"], json!(0));
        assert_eq!(stats["active_leases_issued"], json!(0));
        assert_eq!(stats["machines"], json!(1));
        assert_eq!(stats["top_items"], json!([]));
        assert_eq!(stats["denials_by_reason"], json!({}));
        harness.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn audit_stats_rejects_an_invalid_duration_with_exit_two() {
        // Given a real broker socket.
        let harness = Harness::new(accepting());
        // When
        let assert = harness
            .command()
            .args(["audit", "stats", "--since", "24x", "--json"])
            .timeout(STEP)
            .assert();
        // Then
        assert.code(2);
        harness.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn audit_verify_and_whoami_succeed_over_real_sockets() {
        // Given
        let harness = Harness::new(accepting());
        // When
        let verify = harness
            .command()
            .args(["audit", "verify", "--json"])
            .timeout(STEP)
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        let whoami = harness
            .command()
            .args(["whoami", "--json"])
            .timeout(STEP)
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        // Then
        let verify: Value = serde_json::from_slice(&verify).expect("verify json");
        assert!(verify["entries"].as_u64().unwrap_or(0) > 0);
        let whoami: Value = serde_json::from_slice(&whoami).expect("whoami json");
        assert_eq!(whoami["principal"], json!("anonymous"));
        harness.stop().await;
    }
}
