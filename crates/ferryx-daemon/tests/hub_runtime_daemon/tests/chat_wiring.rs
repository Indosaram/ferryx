//! The production calls that wire the chat token check (D4) into the hub. Each scenario runs in
//! a child test process with its own home and environment, so the real readers, the real gate
//! and the real entry points are driven without touching this process's globals.

use super::*;
use crate::chat_relay::Relay;
use crate::daemon::protocol::{DaemonRequest, DaemonResponse};
use crate::hub_runtime::chat_tokens::{Saved, TEST_TRANSPORT, WIRING_CHILD};
use ferryx_hub::control::ControlOp;
use ferryx_hub::supervisor_home::SupervisorId;
use ferryx_hub::usage::sha256_hex;
use parking_lot::Mutex;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

const APP: &str = "xapp-wiring";
const BOT: &str = "xoxb-wiring";
const DISCORD: &str = "discord-wiring";

/// True in the child, which then runs the scenario; the parent runs the child and checks it.
fn in_child(name: &str) -> bool {
    in_child_with(name, &[])
}

/// [`in_child`] with these variables on top; an empty value unsets one.
fn in_child_with(name: &str, vars: &[(&str, &str)]) -> bool {
    if std::env::var_os(WIRING_CHILD).is_some() {
        return true;
    }
    let home = tempfile::tempdir().unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap());
    child
        .args([
            &format!(
                "{}::{name}",
                module_path!().split_once("::").expect("test module path").1
            ),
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
        .env(WIRING_CHILD, "1");
    // Cargo's loader path for the build's dynamic libraries (libghostty-vt) survives the clearing.
    for key in [
        "DYLD_FALLBACK_LIBRARY_PATH",
        "DYLD_LIBRARY_PATH",
        "LD_LIBRARY_PATH",
    ] {
        if let Some(value) = std::env::var_os(key) {
            child.env(key, value);
        }
    }
    for (key, value) in vars {
        if value.is_empty() {
            child.env_remove(key);
        } else {
            child.env(key, value);
        }
    }
    let output = child.output().expect("run the wiring scenario");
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

fn daemon() -> (tempfile::TempDir, Arc<crate::daemon::server::DaemonServer>) {
    let root = tempfile::tempdir().unwrap();
    let server = Arc::new(crate::daemon::server::DaemonServer::new_with_paths(
        Some(root.path().join("config")),
        Some(root.path().join("auth")),
    ));
    (root, server)
}

/// What a switch does to the process: the hosted bot and the bot its readers follow.
fn host(bot: &SupervisorId) {
    ferryx_hub::hub_env::set_active_bot(bot.clone());
    set_hosted_state_for_test(Some(HostedBot::Bot(bot.clone())));
}

/// The claims file of `bot` in this child's home.
fn claims_of(bot: &SupervisorId) -> ferryx_hub::chat_gate::Claims {
    let home = ferryx_hub::hub_env::home_dir().unwrap();
    ferryx_hub::chat_gate::load_claims(&ferryx_hub::supervisor_home::supervisor_home_in(&home, bot))
}

/// `hub telegram set-token` for `bot`, asking `server` over the data protocol.
async fn set_token(
    server: &Arc<crate::daemon::server::DaemonServer>,
    home: &std::path::Path,
    bot: &SupervisorId,
) -> Result<Saved, String> {
    let (server, home, bot) = (Arc::clone(server), home.to_path_buf(), bot.clone());
    let runtime = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        save_checked_token("1:new", &home, &bot, true, |request| {
            Some(runtime.block_on(over_the_wire(&server, request)))
        })
    })
    .await
    .unwrap()
}

/// Discord configured twice with different values: `vars` in the environment and `file` in the
/// secrets file. Discord itself is off, so a delivery that is let through posts nothing.
async fn a_discord_delivery_uses(name: &str, vars: &[(&str, &str)], file: &str, used: &str) {
    let vars = [vars, &[("FERRYX_HUB_DISCORD", "")]].concat();
    if !in_child_with(name, &vars) {
        return;
    }
    let _relay = enrolled(&[]);
    let default = SupervisorId::default();
    let home = ferryx_hub::hub_env::home_dir().unwrap();
    ferryx_hub::config::store_secret_for("DISCORD_BOT_TOKEN", file, &home, &default).unwrap();
    let _open = open_hub_as(true).await;
    let item = ferryx_hub::schedule::DueDelivery {
        job_id: "job".into(),
        text: "due".into(),
        targets: vec![ferryx_hub::schedule::Delivery {
            platform: "discord".into(),
            chat_id: "1".into(),
            thread_id: None,
        }],
        ack: None,
    };
    let error = post_cron_delivery(&item).await.expect("discord is off");
    assert!(!error.contains("CHAT_TOKEN"), "{error}");
    for name in ["DISCORD_BOT_TOKEN", "DISCORD_TOKEN"] {
        let read = ferryx_hub::secret_from_env(name);
        assert_eq!(read.as_deref(), Some(used), "{name}");
    }
    let confirmed = claims_of(&default).tokens;
    let discord: Vec<_> = confirmed
        .iter()
        .filter(|token| token.platform == "discord")
        .collect();
    assert_eq!(discord.len(), 1);
    assert_eq!(discord[0].sha256, sha256_hex(used));
}

#[tokio::test]
async fn a_cron_delivery_goes_out_with_a_discord_token_over_an_older_file() {
    let name = "a_cron_delivery_goes_out_with_a_discord_token_over_an_older_file";
    a_discord_delivery_uses(name, &[], "discord-file", DISCORD).await;
}

#[tokio::test]
async fn a_cron_delivery_goes_out_with_a_discord_file_over_the_other_name() {
    let name = "a_cron_delivery_goes_out_with_a_discord_file_over_the_other_name";
    let vars = [("DISCORD_BOT_TOKEN", ""), ("DISCORD_TOKEN", "discord-env")];
    a_discord_delivery_uses(name, &vars, "discord-file", "discord-file").await;
}

#[tokio::test]
async fn a_cron_delivery_goes_out_with_both_discord_names_set() {
    let name = "a_cron_delivery_goes_out_with_both_discord_names_set";
    let vars = [("DISCORD_TOKEN", "discord-env")];
    a_discord_delivery_uses(name, &vars, "discord-file", DISCORD).await;
}

#[tokio::test]
async fn a_standbys_checkpoint_token_outlives_the_round_that_confirmed_it() {
    let name = "a_standbys_checkpoint_token_outlives_the_round_that_confirmed_it";
    if !in_child_with(name, &[("SLACK_APP_TOKEN", ""), ("SLACK_BOT_TOKEN", "")]) {
        return;
    }
    let _relay = enrolled(&[]);
    let (_root, server) = daemon();
    let env = std::collections::BTreeMap::from([("SLACK_BOT_TOKEN".into(), "xoxb-lent".into())]);
    let read = || {
        let env = env.clone();
        ferryx_hub::hub_env::with_fallback(env, async {
            ferryx_hub::secret_from_env("SLACK_BOT_TOKEN")
        })
    };
    let delivery = SelfCheckDelivery::new(DeliverySettings {
        home: "home".into(),
        env: env.clone(),
        complete: true,
    });
    // Each start runs one whole round.
    for _ in 0..3 {
        chat_tokens::start(Arc::clone(server.remote_state())).await;
        assert_eq!(read().await.as_deref(), Some("xoxb-lent"));
    }
    drop(delivery);
    chat_tokens::start(Arc::clone(server.remote_state())).await;
    assert_eq!(read().await, None);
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
    let (_root, server) = daemon();
    let ask = |token: &str| {
        let request = DaemonRequest::SupervisorChatToken {
            sha256: Some(sha256_hex(token)),
            supervisor_id: None,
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

#[tokio::test]
async fn set_token_is_unconfirmed_while_the_daemon_hosts_no_bot() {
    if !in_child("set_token_is_unconfirmed_while_the_daemon_hosts_no_bot") {
        return;
    }
    let relay = enrolled(&[]);
    // As with FERRYX_HUB=off: supervisors.json was never read.
    set_hosted_state_for_test(None);
    let (_root, server) = daemon();
    let home = tempfile::tempdir().unwrap();
    let bot = SupervisorId::default();
    let saved = set_token(&server, home.path(), &bot).await;
    assert!(matches!(saved, Ok(Saved::Inactive(_))), "{saved:?}");
    assert_eq!(relay.token_claims_of(&bot), 0);
}

#[tokio::test]
async fn set_token_on_a_parked_hub_is_refused_by_the_relay_and_keeps_the_old_token() {
    if !in_child("set_token_on_a_parked_hub_is_refused_by_the_relay_and_keeps_the_old_token") {
        return;
    }
    let default = SupervisorId::default();
    let relay = Relay::new(true);
    relay.taken_by_work("telegram", "1:new");
    *TEST_TRANSPORT.lock() = relay.machine("mach-holder");
    let record = crate::account::enroll_client::enrollment_record_path().unwrap();
    std::fs::create_dir_all(record.parent().unwrap()).unwrap();
    // Unreadable, which is still not the same as never enrolled.
    std::fs::write(record, "{").unwrap();
    let home = tempfile::tempdir().unwrap();
    let key = ferryx_hub::chat::telegram::TOKEN_KEY;
    ferryx_hub::config::store_secret_for(key, "1:old", home.path(), &default).unwrap();

    // The boot of a parked hub: it learns its bot and opens nothing.
    let hosted = seed_local_checkpoint_for_boot_in(Some(home.path().to_path_buf()), None).await;
    assert_eq!(hosted.bot(), Some(&default));
    assert!(ferryx_hub::chat_gate::needs_check(&default));
    let (_root, server) = daemon();
    let refused = set_token(&server, home.path(), &default).await;
    let refused = refused.expect_err("refused");
    assert!(refused.contains("CHAT_TOKEN_IN_USE"), "{refused}");
    let stored = ferryx_hub::config::secret_file_path_for(key, home.path(), &default).unwrap();
    assert_eq!(std::fs::read_to_string(stored).unwrap().trim(), "1:old");
}

#[tokio::test]
async fn set_token_for_a_bot_that_is_not_hosted_claims_and_stores_nothing() {
    if !in_child("set_token_for_a_bot_that_is_not_hosted_claims_and_stores_nothing") {
        return;
    }
    let relay = enrolled(&[]);
    let (_root, server) = daemon();
    let home = tempfile::tempdir().unwrap();
    let refused = set_token(&server, home.path(), &relay.work).await;
    let refused = refused.expect_err("refused");
    assert!(refused.contains("SUPERVISOR_NOT_HOSTED"), "{refused}");
    assert_eq!(relay.token_claims_of(&SupervisorId::default()), 0);
    assert_eq!(relay.token_claims_of(&relay.work), 0);
    let key = ferryx_hub::chat::telegram::TOKEN_KEY;
    let stored = ferryx_hub::config::secret_file_path_for(key, home.path(), &relay.work);
    assert!(!stored.unwrap().exists());
}

#[tokio::test]
async fn a_switch_during_the_opening_claim_claims_nothing_for_the_old_bot() {
    if !in_child("a_switch_during_the_opening_claim_claims_nothing_for_the_old_bot") {
        return;
    }
    let relay = enrolled(&[]);
    let default = SupervisorId::default();
    host(&relay.work);
    let (_root, server) = daemon();
    let mut rounds = ferryx_hub::chat_gate::gate().subscribe_rounds();
    // Only `default` has tokens here, so a claim for `work` would name its tokens.
    let start = chat_tokens::start(Arc::clone(server.remote_state()));
    relay
        .while_parked(|claim| claim.fingerprints.is_empty(), start, async {
            host(&default)
        })
        .await;
    let confirmed = rounds.wait_for(|_| claims_of(&default).tokens.len() == 3);
    tokio::time::timeout(std::time::Duration::from_secs(10), confirmed)
        .await
        .expect("the new bot's tokens are confirmed")
        .unwrap();
    assert_eq!(relay.token_claims_of(&relay.work), 0);
    assert_eq!(claims_of(&relay.work), Default::default());
}

#[tokio::test]
async fn a_switch_between_two_groups_claims_nothing_more_for_the_old_bot() {
    if !in_child("a_switch_between_two_groups_claims_nothing_more_for_the_old_bot") {
        return;
    }
    let relay = enrolled(&[]);
    let default = SupervisorId::default();
    host(&default);
    let (_root, server) = daemon();
    let start = chat_tokens::start(Arc::clone(server.remote_state()));
    relay
        .while_parked(|claim| !claim.fingerprints.is_empty(), start, async {
            host(&relay.work)
        })
        .await;
    // Slack was on its way; Discord and the release never followed.
    assert_eq!(relay.token_claims_of(&default), 1);
    assert_eq!(claims_of(&default), Default::default());
    assert!(claims_of(&relay.work).tokens.is_empty());
}

#[tokio::test]
async fn starting_the_checks_again_clears_what_the_previous_bot_left() {
    if !in_child("starting_the_checks_again_clears_what_the_previous_bot_left") {
        return;
    }
    let _relay = enrolled(&[("slack", BOT)]);
    let (_root, server) = daemon();
    chat_tokens::start(Arc::clone(server.remote_state())).await;
    let gate = ferryx_hub::chat_gate::gate();
    assert!(gate.withheld("slack").is_some());
    set_hosted_state_for_test(Some(HostedBot::Unhosted));
    chat_tokens::start(Arc::clone(server.remote_state())).await;
    assert!(gate.all().is_empty());
}

/// The production bot switch from this child's home; `target`'s hub does not open.
async fn switch_to(
    server: &Arc<crate::daemon::server::DaemonServer>,
    target: Option<&SupervisorId>,
) -> Result<Option<LeftBot>, ferryx_hub::supervisor::request::RequestFailure> {
    let home = ferryx_hub::hub_env::home_dir().unwrap();
    let unopened = |_, _| async { Err("the database is locked".to_owned()) };
    switch_hosted_bot_in(&home, Arc::clone(server), None, target.cloned(), unopened).await
}

#[tokio::test]
async fn an_unhost_ends_the_token_checks_of_the_bot_it_left() {
    if !in_child("an_unhost_ends_the_token_checks_of_the_bot_it_left") {
        return;
    }
    let _relay = enrolled(&[("slack", BOT)]);
    let (_root, server) = daemon();
    chat_tokens::start(Arc::clone(server.remote_state())).await;
    let gate = ferryx_hub::chat_gate::gate();
    assert!(gate.withheld("slack").is_some());
    assert!(switch_to(&server, None).await.unwrap().is_some());
    assert_eq!(hosted_bot(), None);
    assert!(gate.all().is_empty());
}

/// The bot that comes back parked has its tokens checked, and neither the answer nor the
/// transition lock waits for the relay.
#[tokio::test]
async fn a_rollback_to_a_parked_bot_checks_its_tokens_behind_the_answer() {
    if !in_child("a_rollback_to_a_parked_bot_checks_its_tokens_behind_the_answer") {
        return;
    }
    let relay = enrolled(&[]);
    let default = SupervisorId::default();
    let (_root, server) = daemon();
    let mut rounds = ferryx_hub::chat_gate::gate().subscribe_rounds();
    let (answered, answer) = tokio::sync::oneshot::channel();
    let switch = async {
        let refused = switch_to(&server, Some(&relay.work)).await.err();
        assert_eq!(refused.unwrap().code, "SUPERVISOR_SWITCH_FAILED");
        assert!(HUB_TRANSITION.try_lock().is_ok());
        answered.send(()).unwrap();
    };
    // The relay answers no claim before the switch did.
    let bound = std::time::Duration::from_secs(10);
    relay
        .while_parked(|claim| !claim.fingerprints.is_empty(), switch, async {
            let answer = tokio::time::timeout(bound, answer).await;
            answer
                .expect("the switch does not wait for a claim")
                .unwrap();
        })
        .await;
    assert_eq!(hosted_bot(), Some(default.clone()));
    let confirmed = rounds.wait_for(|_| claims_of(&default).tokens.len() == 3);
    tokio::time::timeout(bound, confirmed)
        .await
        .expect("the parked bot's tokens are confirmed")
        .unwrap();
}

/// The unsent lines are outbox ids: once a takeover replaced the database, the same ids are
/// another machine's rows.
#[tokio::test]
async fn a_takeover_drops_the_unsent_lines_of_the_database_it_replaced() {
    if !in_child("a_takeover_drops_the_unsent_lines_of_the_database_it_replaced") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let effects = CountingEffects::new();
    let launch = generation::hub_with_staged_state(dir.path(), &effects).await;
    let running = Arc::new(tokio::sync::Mutex::new(None));
    publish_hub(&launch, &running);
    UNSENT_LINES.send_modify(|lines| lines.ids.push(7));
    assert!(start_generation(&running, &launch).await.unwrap());
    assert!(launch.hub.pool.is_closed(), "the database was replaced");
    assert_eq!(*UNSENT_LINES.borrow(), UnsentLines::default());
}

#[tokio::test]
async fn taking_the_lease_asks_for_a_claim_round() {
    if !in_child("taking_the_lease_asks_for_a_claim_round") {
        return;
    }
    let mut wake = ferryx_hub::chat_gate::gate().subscribe_wake();
    let (wanted, decisions) = tokio::sync::watch::channel(false);
    let follower = tokio::spawn(follow_lease(decisions, Arc::default(), || async { None }));
    wanted.send_replace(true);
    tokio::time::timeout(std::time::Duration::from_secs(10), wake.changed())
        .await
        .expect("a claim round is asked for")
        .unwrap();
    follower.abort();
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
        matches!(
            &sent[..],
            [DaemonRequest::SupervisorChatToken { sha256: Some(sha), supervisor_id: Some(bot) }]
                if *sha == sha256_hex("1:new") && bot == "work"
        ),
        "{sent:?}"
    );
}

/// A standby that is told `holder`, or that no relay answers (`gone`), or that no machine holds
/// the lease (neither).
struct Follower {
    holder: Option<&'static str>,
    gone: bool,
}

const SPAN: Option<(u64, u64)> = Some((3, 100));

#[async_trait]
impl LeaseGate for Follower {
    fn allows_hub(&self) -> bool {
        false
    }

    fn current_role(&self) -> Role {
        match self.holder {
            Some(label) => Role::Standby {
                holder_machine_id: Some("mach-b".into()),
                holder_label: Some(label.into()),
                fence: Some(3),
            },
            None => Role::standby_unknown(),
        }
    }

    async fn try_acquire(&self) -> Option<Role> {
        Some(self.current_role())
    }

    fn no_holder_alert(&self) -> bool {
        self.holder.is_none() && !self.gone
    }

    fn no_holder_span(&self) -> Option<(u64, u64)> {
        SPAN.filter(|_| self.no_holder_alert())
    }

    fn unavailable(&self) -> Option<(&'static str, &'static str)> {
        self.gone.then_some(("RELAY_CLIENT_MISSING", "relay-gone"))
    }
}

/// A loopback Slack Web API that hands over what each posted message carried.
async fn slack_stand_in() -> (String, tokio::sync::mpsc::UnboundedReceiver<String>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (posted, posts) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let mut stream = BufReader::new(stream);
            let (mut head, mut length) = (String::new(), 0);
            loop {
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                if line.trim().is_empty() {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    if name.eq_ignore_ascii_case("content-length") {
                        length = value.trim().parse().unwrap();
                    }
                }
                head.push_str(&line);
            }
            let mut body = vec![0; length];
            stream.read_exact(&mut body).await.unwrap();
            if head.contains("chat.postMessage") {
                let _ = posted.send(format!("{head}{}", String::from_utf8_lossy(&body)));
            }
            let answer = r#"{"ok":true,"channel":"CHOME","ts":"1.000001"}"#;
            let answer = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                 content-length: {}\r\nconnection: close\r\n\r\n{answer}",
                answer.len()
            );
            stream.write_all(answer.as_bytes()).await.unwrap();
        }
    });
    (base, posts)
}

/// A machine with no Slack setting of its own, on standby as `gate` says, whose stored
/// checkpoint `ck-1` carries a Slack token and home channel.
struct StandbyMachine {
    relay: Arc<Relay>,
    launch: HubLaunch,
    posts: tokio::sync::mpsc::UnboundedReceiver<String>,
    _root: tempfile::TempDir,
}

const NO_SLACK: &[(&str, &str)] = &[
    ("SLACK_APP_TOKEN", ""),
    ("SLACK_BOT_TOKEN", ""),
    ("DISCORD_BOT_TOKEN", ""),
    ("FERRYX_HUB_DISCORD", ""),
];

impl StandbyMachine {
    async fn new(gate: Follower, reachable: bool) -> Self {
        let (api, posts) = slack_stand_in().await;
        // A test never reads the hub env file; this process runs only this test.
        std::env::set_var("FERRYX_HUB_SLACK_API", api);
        let relay = enrolled(&[]);
        relay.set_reachable(reachable);
        let (root, server) = daemon();
        chat_tokens::start(Arc::clone(server.remote_state())).await;
        let keys = [
            ("SLACK_BOT_TOKEN", "xoxb-lent"),
            ("SLACK_HOME_CHANNEL", "CHOME"),
        ];
        let keys = keys.map(|(key, value)| (key.to_owned(), value.to_owned()));
        *DELIVERY_ENV.lock().unwrap() = Some(("ck-1".into(), keys.into()));
        store_checkpoint("ck-1");
        set_lease_gate(Some(Arc::new(gate)));
        let pool = ferryx_hub::storage::memory().await.unwrap();
        let counting = CountingEffects::new();
        let (launch, _control) = test_launch(pool, HubConfig::default(), &counting);
        Self {
            relay,
            launch,
            posts,
            _root: root,
        }
    }

    /// The check of the hub start, which waits for no relay and posts nothing itself.
    async fn self_check(&mut self) {
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            DaemonEffects.self_check(&self.launch),
        )
        .await
        .expect("the hub start does not wait for the relay");
        assert!(self.posts.try_recv().is_err());
    }

    fn publish(&self) {
        publish_hub(&self.launch, &Arc::new(tokio::sync::Mutex::new(None)));
    }

    /// The next post, sooner than a second attempt would send it.
    async fn posted(&mut self) -> String {
        let post = tokio::time::timeout(std::time::Duration::from_secs(15), self.posts.recv())
            .await
            .expect("posted by the first attempt")
            .unwrap();
        assert!(post.contains("Bearer xoxb-lent"), "{post}");
        assert!(post.contains("CHOME"), "{post}");
        post
    }
}

fn store_checkpoint(id: &str) {
    crate::supervisor_checkpoint::shared().set_local(Some(
        crate::supervisor_checkpoint::StoredCheckpoint {
            id: id.into(),
            at: 1,
            pulled: true,
        },
    ));
}

#[tokio::test]
async fn a_standby_behind_a_holder_has_nothing_to_tell() {
    let name = "a_standby_behind_a_holder_has_nothing_to_tell";
    if !in_child_with(name, NO_SLACK) {
        return;
    }
    let gate = Follower {
        holder: Some("LaptopB"),
        gone: false,
    };
    let mut machine = StandbyMachine::new(gate, true).await;
    // A missing owner is told whatever the lease says; here only the lease is judged.
    let config = HubConfig {
        messengers: ferryx_hub::config::messenger_settings([("ownerSlackId", "UOWNER")]),
        ..HubConfig::default()
    };
    let pool = ferryx_hub::storage::memory().await.unwrap();
    machine.launch = test_launch(pool, config, &CountingEffects::new()).0;
    machine.self_check().await;
    assert!(UNSENT_LINES.borrow().ids.is_empty());
    let queued: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM chat_outbox")
        .fetch_one(&machine.launch.hub.pool)
        .await
        .unwrap();
    assert_eq!(queued, 0);
}

#[tokio::test]
async fn a_failed_start_check_goes_out_once_the_relay_answers() {
    let name = "a_failed_start_check_goes_out_once_the_relay_answers";
    if !in_child_with(name, NO_SLACK) {
        return;
    }
    let gate = Follower {
        holder: None,
        gone: true,
    };
    let mut machine = StandbyMachine::new(gate, false).await;
    machine.self_check().await;
    let retry = tokio::spawn(retry_unsent_lines_without_client());
    machine.publish();
    // The attempt lent its token, and a round got no answer about it.
    let gate = ferryx_hub::chat_gate::gate();
    let mut rounds = gate.subscribe_rounds();
    while gate.withheld("slack").is_none() {
        rounds.changed().await.unwrap();
    }
    assert!(machine.posts.try_recv().is_err());
    machine.relay.set_reachable(true);
    assert!(machine.posted().await.contains("relay-gone"));
    retry.abort();
}

#[tokio::test]
async fn a_no_holder_line_goes_out_once_and_its_span_is_told() {
    let name = "a_no_holder_line_goes_out_once_and_its_span_is_told";
    if !in_child_with(name, NO_SLACK) {
        return;
    }
    let gate = Follower {
        holder: None,
        gone: false,
    };
    let mut machine = StandbyMachine::new(gate, true).await;
    machine.self_check().await;
    let id = UNSENT_LINES.borrow().ids[0];
    machine.publish();
    let (_client, alive) = tokio::sync::watch::channel(true);
    let (told, mut spans) = tokio::sync::mpsc::unbounded_channel();
    let retry = tokio::spawn(retry_unsent_lines(
        UNSENT_LINES.subscribe(),
        alive,
        move |span| told.send(span).unwrap(),
        retry_self_check_line,
    ));
    machine.posted().await;
    let span = tokio::time::timeout(std::time::Duration::from_secs(10), spans.recv()).await;
    assert_eq!(span.unwrap(), Some(SPAN));
    // Another check of the same outcome and another attempt find it told.
    machine.self_check().await;
    let (outcome, _loan) = retry_self_check_line(id).await;
    assert_eq!(outcome, ferryx_hub::readiness::LineDelivery::Delivered);
    assert!(machine.posts.try_recv().is_err());
    retry.abort();
}

#[tokio::test]
async fn an_unreadable_checkpoint_neither_loses_the_line_nor_replaces_its_loan() {
    let name = "an_unreadable_checkpoint_neither_loses_the_line_nor_replaces_its_loan";
    if !in_child_with(name, NO_SLACK) {
        return;
    }
    let gate = Follower {
        holder: None,
        gone: false,
    };
    let mut machine = StandbyMachine::new(gate, true).await;
    machine.publish();
    store_checkpoint("ck-missing");
    machine.self_check().await;
    let id = UNSENT_LINES.borrow().ids[0];
    let (outcome, loan) = retry_self_check_line(id).await;
    assert_eq!(outcome, ferryx_hub::readiness::LineDelivery::Pending);
    assert!(loan.is_none());
    store_checkpoint("ck-1");
    let (outcome, loan) = retry_self_check_line(id).await;
    assert_eq!(outcome, ferryx_hub::readiness::LineDelivery::Delivered);
    assert!(loan.is_some());
    machine.posted().await;
}
