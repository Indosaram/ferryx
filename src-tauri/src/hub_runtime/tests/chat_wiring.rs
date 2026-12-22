//! The production calls that wire the chat token check (D4) into the hub. Each scenario runs in
//! a child test process with its own home and environment, so the real readers, the real gate
//! and the real entry points are driven without touching this process's globals.

use super::*;
use crate::daemon::protocol::{DaemonRequest, DaemonResponse};
use crate::hub_runtime::chat_tokens::tests::Relay;
use crate::hub_runtime::chat_tokens::{Saved, TEST_TRANSPORT, WIRING_CHILD};
use ferryx_hub::control::ControlOp;
use ferryx_hub::supervisor_home::SupervisorId;
use ferryx_hub::usage::sha256_hex;
use parking_lot::Mutex;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const APP: &str = "xapp-wiring";
const BOT: &str = "xoxb-wiring";
const DISCORD: &str = "discord-wiring";

/// True in the child, which then runs the scenario; the parent runs the child and checks it.
fn in_child(name: &str) -> bool {
    if std::env::var_os(WIRING_CHILD).is_some() {
        return true;
    }
    let home = tempfile::tempdir().unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            &format!("hub_runtime::tests::chat_wiring::{name}"),
            "--exact",
            "--nocapture",
        ])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home.path())
        .env("FERRYX_RUNTIME_DIR", home.path().join("runtime"))
        .env("FERRYX_DATA_DIR", home.path().join("data"))
        .env("SLACK_APP_TOKEN", APP)
        .env("SLACK_BOT_TOKEN", BOT)
        .env("DISCORD_BOT_TOKEN", DISCORD)
        .env("FERRYX_HUB_DISCORD", "1")
        .env(WIRING_CHILD, "1")
        .output()
        .expect("run the wiring scenario");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "wiring scenario failed: {stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    false
}

/// An enrolled machine hosting `default`, whose relay already has `work` using `taken`.
fn enrolled(taken: &[(&str, &str)]) -> Arc<Relay> {
    ferryx_hub::chat_gate::install_enrollment(|| true);
    set_hosted_state_for_test(Some(HostedBot::Bot(SupervisorId::default())));
    let relay = Relay::new(true);
    for (platform, token) in taken {
        relay.taken_by_work(platform, token);
    }
    *TEST_TRANSPORT.lock() = relay.machine("mach-holder");
    relay
}

/// What each production send point could read when the hub open reached it.
#[derive(Default)]
struct Reads(Mutex<Vec<(&'static str, Option<String>, Option<String>)>>);

impl Reads {
    fn note(&self, at: &'static str) {
        self.0.lock().push((
            at,
            ferryx_hub::secret_from_env("SLACK_BOT_TOKEN"),
            ferryx_hub::secret_from_env("DISCORD_BOT_TOKEN"),
        ));
    }

    fn at(&self, at: &str) -> (Option<String>, Option<String>) {
        let reads = self.0.lock();
        let found = reads.iter().find(|read| read.0 == at).expect(at);
        (found.1.clone(), found.2.clone())
    }
}

#[async_trait]
impl GenerationEffects for Reads {
    async fn flush_pending(&self, _pool: &ferryx_hub::goals::SqlitePool) {
        self.note("flush");
    }

    async fn launch_pane(&self, _launch: &HubLaunch, _cwd: &str, _command: &[String]) {}

    async fn spawn(&self, _launch: &HubLaunch) -> Generation {
        Generation {
            tasks: Vec::new(),
            mhc_supervisor: None,
            supervisor: ferryx_hub::supervisor::SupervisorRuntime::new(),
            installed: Default::default(),
        }
    }

    async fn start_cron(&self, _launch: &HubLaunch) {
        self.note("cron");
    }
}

async fn open_hub_as(holder: bool) -> (Arc<Reads>, SupervisorView) {
    let counting = CountingEffects::new();
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let (mut launch, _control) = test_launch(pool, HubConfig::default(), &counting);
    let reads = Arc::new(Reads::default());
    launch.effects = reads.clone();
    let (_gate, view) = start_opened_with(launch, holder).await;
    (reads, view)
}

#[tokio::test]
async fn the_boot_flush_runs_after_the_first_claim_round() {
    if !in_child("the_boot_flush_runs_after_the_first_claim_round") {
        return;
    }
    let _relay = enrolled(&[]);
    let (reads, _view) = open_hub_as(true).await;
    assert_eq!(reads.at("flush").0.as_deref(), Some(BOT));
}

#[tokio::test]
async fn a_standbys_cron_reads_only_confirmed_tokens() {
    if !in_child("a_standbys_cron_reads_only_confirmed_tokens") {
        return;
    }
    let _relay = enrolled(&[("discord", DISCORD)]);
    let (reads, _view) = open_hub_as(false).await;
    assert_eq!(reads.at("cron"), (Some(BOT.to_owned()), None));
}

#[tokio::test]
async fn the_hub_start_reply_carries_the_refusal() {
    if !in_child("the_hub_start_reply_carries_the_refusal") {
        return;
    }
    let _relay = enrolled(&[("slack", BOT)]);
    let _open = open_hub_as(true).await;
    let reply: Value = serde_json::from_str(&control_reply(Ok(ControlOp::Start)).await).unwrap();
    let warnings = reply["warnings"].to_string();
    assert!(warnings.contains("CHAT_TOKEN_IN_USE"), "{reply}");
    assert!(warnings.contains("bot 'work'"), "{reply}");
}

#[tokio::test]
async fn status_shows_a_withheld_token_as_configured_and_withheld() {
    if !in_child("status_shows_a_withheld_token_as_configured_and_withheld") {
        return;
    }
    let _relay = enrolled(&[("slack", BOT), ("discord", DISCORD)]);
    let _open = open_hub_as(true).await;
    let reply: Value = serde_json::from_str(&control_reply(Ok(ControlOp::Status)).await).unwrap();
    assert_eq!(reply["slack"]["configured"], true, "{reply}");
    assert_eq!(reply["discord"]["configured"], true, "{reply}");
    assert!(
        reply["problems"].to_string().contains("CHAT_TOKEN_IN_USE"),
        "{reply}"
    );
}

#[tokio::test]
async fn a_cron_delivery_reports_the_refusal_of_its_token() {
    if !in_child("a_cron_delivery_reports_the_refusal_of_its_token") {
        return;
    }
    let _relay = enrolled(&[("slack", BOT)]);
    let _open = open_hub_as(true).await;
    let item = ferryx_hub::schedule::DueDelivery {
        job_id: "job".into(),
        text: "due".into(),
        targets: vec![ferryx_hub::schedule::Delivery {
            platform: "slack".into(),
            chat_id: "C1".into(),
            thread_id: None,
        }],
        ack: None,
    };
    let error = post_cron_delivery(&item).await.expect("not delivered");
    assert!(error.contains("CHAT_TOKEN_IN_USE"), "{error}");
}

/// One data-protocol request over the daemon's client handler.
async fn over_the_wire(
    server: &Arc<crate::daemon::server::DaemonServer>,
    request: DaemonRequest,
) -> DaemonResponse {
    let (client, server_side) = tokio::io::duplex(64 * 1024);
    let serving = tokio::spawn(Arc::clone(server).handle_client(server_side));
    let (read_half, mut write_half) = tokio::io::split(client);
    let mut frame = serde_json::to_string(&request).unwrap();
    frame.push('\n');
    write_half.write_all(frame.as_bytes()).await.unwrap();
    let mut line = String::new();
    BufReader::new(read_half)
        .read_line(&mut line)
        .await
        .unwrap();
    serving.abort();
    serde_json::from_str(line.trim()).unwrap()
}

#[tokio::test]
async fn the_daemon_answers_a_chat_token_claim_over_the_wire() {
    if !in_child("the_daemon_answers_a_chat_token_claim_over_the_wire") {
        return;
    }
    let _relay = enrolled(&[("telegram", "1:taken")]);
    let root = tempfile::tempdir().unwrap();
    let server = Arc::new(crate::daemon::server::DaemonServer::new_with_paths(
        Some(root.path().join("config")),
        Some(root.path().join("auth")),
    ));
    let ask = |token: &str| {
        let request = DaemonRequest::SupervisorChatToken {
            sha256: Some(sha256_hex(token)),
        };
        over_the_wire(&server, request)
    };
    let DaemonResponse::SupervisorChatTokenOk { value } = ask("2:free").await else {
        panic!("not a chat token reply");
    };
    assert_eq!(value["status"], "ok", "{value}");
    let DaemonResponse::SupervisorChatTokenOk { value } = ask("1:taken").await else {
        panic!("not a chat token reply");
    };
    assert_eq!(value["code"], "CHAT_TOKEN_IN_USE", "{value}");
    assert!(value["error"].to_string().contains("bot 'work'"), "{value}");
}

#[test]
fn set_token_asks_the_daemon_before_storing() {
    let home = tempfile::tempdir().unwrap();
    let work = SupervisorId::parse("work").unwrap();
    let mut sent = Vec::new();
    let saved = save_checked_token("1:new", home.path(), &work, true, |request| {
        sent.push(request);
        Some(DaemonResponse::SupervisorChatTokenOk {
            value: json!({"status": "ok"}),
        })
    })
    .unwrap();
    assert!(matches!(saved, Saved::Active(_)));
    assert!(
        matches!(&sent[..], [DaemonRequest::SupervisorChatToken { sha256: Some(sha) }] if *sha == sha256_hex("1:new")),
        "{sent:?}"
    );
}
