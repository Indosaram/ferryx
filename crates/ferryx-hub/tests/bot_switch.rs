//! One daemon that hosts bot `default`, switches to `work` and back: neither uses the Slack
//! settings, workspace, attachments, store or token of the other. A test binary of its own, with
//! one test, because it sets the process environment and the active bot.
#![cfg(feature = "hub-slack")]

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use ferryx_hub::chat::slack_turn::{self, SlackTurnConfig};
use ferryx_hub::chat_gate::{self, Claim, Claims};
use ferryx_hub::hub_env::set_active_bot;
use ferryx_hub::supervisor_home::{supervisor_home_in, SupervisorId, WORKSPACE_DIR};
use serde_json::{json, Value};

/// A loopback Slack that serves every file and records the token each request carried.
fn slack_stand_in() -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let tokens = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&tokens);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut reader = BufReader::new(stream.unwrap());
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line.trim().is_empty() {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    if name.eq_ignore_ascii_case("authorization") {
                        let token = value.trim().trim_start_matches("Bearer ").to_owned();
                        seen.lock().unwrap().push(token);
                    }
                }
            }
            write!(
                reader.get_mut(),
                "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: 5\r\nconnection: close\r\n\r\nnotes"
            )
            .unwrap();
        }
    });
    (base, tokens)
}

/// What tells one bot from the other.
struct Bot {
    id: SupervisorId,
    owner: &'static str,
    channel: &'static str,
    token: &'static str,
    workspace: PathBuf,
}

fn confirm(home: &Path, bot: &Bot) {
    let claims = Claims {
        unchecked: false,
        tokens: vec![Claim::new(
            chat_gate::SLACK,
            ferryx_hub::usage::sha256_hex(bot.token),
        )],
    };
    chat_gate::store_claims(&supervisor_home_in(home, &bot.id), &claims).unwrap();
}

/// A direct message of `user` with one file.
fn message(user: &str, api: &str, ts: &str) -> Value {
    json!({
        "team_id": "T1",
        "authorizations": [{"user_id": "UBOT"}],
        "event": {
            "type": "message", "subtype": "file_share", "channel_type": "im",
            "channel": "D1", "user": user, "ts": ts, "text": "read this",
            "files": [{"id": "F1", "name": "notes.txt", "mimetype": "text/plain",
                       "url_private": format!("{api}/files/notes.txt"), "size": 5}],
        },
    })
}

/// The hub of `bot` starts, as a hub generation does it, and answers a message of its owner.
async fn serves_only_itself(
    bot: &Bot,
    other: &Bot,
    api: &str,
    tokens: &Mutex<Vec<String>>,
    ts: &str,
) -> Arc<SlackTurnConfig> {
    set_active_bot(bot.id.clone());
    assert!(
        slack_turn::installed().is_none(),
        "a hub that did not install yet answers with nothing of the last one"
    );
    slack_turn::install(SlackTurnConfig::from_env("mhc", None));
    let config = slack_turn::installed().unwrap();
    assert_eq!(config.allowed_users, [bot.owner]);
    assert_eq!(config.free_channels, [bot.channel]);
    assert_eq!(config.allow_all_users, bot.id.is_default());
    let turns_run_in = config.omo.workspace.as_ref().unwrap().cwd.clone();
    assert_eq!(Path::new(&turns_run_in), bot.workspace);

    let pool = ferryx_hub::storage::memory().await.unwrap();
    let strange = message(other.owner, api, ts);
    if !config.allow_all_users {
        assert!(slack_turn::admit_for_hub(&pool, &config, &strange)
            .await
            .is_none());
    }
    let admitted = slack_turn::admit_for_hub(&pool, &config, &message(bot.owner, api, ts))
        .await
        .unwrap();
    let prompt = slack_turn::prepare_prompt(&pool, &admitted).await;
    let saved = bot.workspace.join("attachments").join("slack");
    assert!(prompt.contains(&*saved.to_string_lossy()), "{prompt}");
    assert!(
        !prompt.contains(&*other.workspace.to_string_lossy()),
        "{prompt}"
    );
    let mut used = std::mem::take(&mut *tokens.lock().unwrap());
    used.dedup();
    assert_eq!(used, [bot.token]);
    config
}

/// The hub's children see the running bot's Slack and Telegram settings alone.
#[cfg(unix)]
fn child_sees() -> String {
    let output = ferryx_hub::child_env::std_command("/bin/sh")
        .args([
            "-c",
            r#"printf '%s|%s|%s' "$SLACK_HOME_CHANNEL" "$TELEGRAM_BOT_TOKEN" "$FERRYX_HUB_TELEGRAM_OWNER""#,
        ])
        .output()
        .unwrap();
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn a_switch_to_another_bot_and_back_uses_nothing_of_the_other() {
    let home = std::env::temp_dir().join(format!("ferryx-hub-switch-{}", uuid::Uuid::new_v4()));
    let (api, tokens) = slack_stand_in();
    let first = Bot {
        id: SupervisorId::default(),
        owner: "UFIRST",
        channel: "CFIRST",
        token: "xoxb-first",
        workspace: supervisor_home_in(&home, &SupervisorId::default()).join(WORKSPACE_DIR),
    };
    let id = SupervisorId::parse("work").unwrap();
    let second = Bot {
        owner: "USECOND",
        channel: "CSECOND",
        token: "xoxb-second",
        workspace: supervisor_home_in(&home, &id).join(WORKSPACE_DIR),
        id,
    };
    // Before any thread but the stand-in's: the daemon carries the settings of `default`.
    std::env::set_var("HOME", &home);
    std::env::set_var("FERRYX_HUB_ISOLATED_HOME", &home);
    std::env::remove_var("OMON_WORKSPACE_ROOT");
    std::env::set_var("FERRYX_HUB_SLACK_API", &api);
    std::env::set_var("SLACK_BOT_TOKEN", first.token);
    std::env::set_var("SLACK_ALLOWED_USERS", first.owner);
    std::env::set_var("SLACK_ALLOW_ALL_USERS", "1");
    std::env::set_var("SLACK_HOME_CHANNEL", first.channel);
    std::env::set_var("TELEGRAM_BOT_TOKEN", "telegram-first");
    std::env::set_var("FERRYX_HUB_TELEGRAM_OWNER", "7");
    let second_home = supervisor_home_in(&home, &second.id);
    std::fs::create_dir_all(second_home.join("secrets")).unwrap();
    std::fs::write(second_home.join("secrets/slack-bot-token"), second.token).unwrap();
    std::fs::write(
        second_home.join("env"),
        format!(
            "FERRYX_HUB_SLACK_API={api}\nSLACK_ALLOWED_USERS={}\nSLACK_HOME_CHANNEL={}\n",
            second.owner, second.channel
        ),
    )
    .unwrap();
    confirm(&home, &first);
    confirm(&home, &second);

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let mine = serves_only_itself(&first, &second, &api, &tokens, "100.000001").await;
        #[cfg(unix)]
        assert_eq!(child_sees(), "CFIRST|telegram-first|7");

        // A turn of the first bot is still running when the daemon switches.
        let (switched, wait) = tokio::sync::oneshot::channel::<()>();
        let turn = tokio::spawn(ferryx_hub::running_bot::carry(async move {
            wait.await.unwrap();
            let blocking =
                ferryx_hub::running_bot::carry_blocking(ferryx_hub::hub_env::workspace_root);
            (
                tokio::task::spawn_blocking(blocking).await.unwrap(),
                ferryx_hub::secret_from_env("SLACK_BOT_TOKEN"),
                slack_turn::installed(),
            )
        }));
        tokio::task::yield_now().await;

        let theirs = serves_only_itself(&second, &first, &api, &tokens, "200.000001").await;
        #[cfg(unix)]
        assert_eq!(child_sees(), "CSECOND||");
        switched.send(()).unwrap();
        let (workspace, token, config) = turn.await.unwrap();
        assert_eq!(
            workspace,
            Some(first.workspace.clone()),
            "it ends as it began"
        );
        assert_ne!(token.as_deref(), Some(second.token));
        assert!(config.is_none_or(|config| Arc::ptr_eq(&config, &mine)));

        let again = serves_only_itself(&first, &second, &api, &tokens, "300.000001").await;
        assert!(!Arc::ptr_eq(&again, &mine));

        // The end of an earlier hub leaves the running one alone; its own end removes it.
        slack_turn::clear_if(&theirs);
        assert!(slack_turn::installed().is_some());
        slack_turn::clear_if(&again);
        assert!(slack_turn::installed().is_none());
        slack_turn::install(SlackTurnConfig::from_env("mhc", None));
        ferryx_hub::running_bot::leave();
        assert!(
            slack_turn::installed().is_none(),
            "a closed hub leaves nothing"
        );
    });
    std::fs::remove_dir_all(&home).unwrap();
}
