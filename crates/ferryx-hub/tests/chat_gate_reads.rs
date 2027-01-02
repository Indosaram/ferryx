//! The chat token reads of a whole process: the Slack post behind the reply queue and behind
//! `ferryx-cli mcp`, and the switch from one bot to another. A test binary of its own, with one
//! test, because it sets `HOME` and the active bot.
#![cfg(feature = "hub-slack")]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use ferryx_hub::agent_control::{FixedLauncher, RecordingControl};
use ferryx_hub::chat::reply;
use ferryx_hub::chat::session::SessionKey;
use ferryx_hub::chat_gate::{self, Claim, Claims};
use ferryx_hub::mcp::{dispatch, McpContext};
use ferryx_hub::supervisor_home::{supervisor_home_in, SupervisorId};
use serde_json::json;

/// A loopback Slack Web API that counts the messages posted to it.
fn slack_stand_in() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let posts = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&posts);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut reader = BufReader::new(stream.unwrap());
            let mut request = String::new();
            reader.read_line(&mut request).unwrap();
            let mut length = 0;
            loop {
                let mut header = String::new();
                reader.read_line(&mut header).unwrap();
                if header.trim().is_empty() {
                    break;
                }
                if let Some((name, value)) = header.split_once(':') {
                    if name.eq_ignore_ascii_case("content-length") {
                        length = value.trim().parse().unwrap();
                    }
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            if request.contains("chat.postMessage") {
                counted.fetch_add(1, Ordering::SeqCst);
            }
            let answer = r#"{"ok":true,"channel":"C1","ts":"1.000001"}"#;
            write!(
                reader.get_mut(),
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{answer}",
                answer.len()
            )
            .unwrap();
        }
    });
    (base, posts)
}

fn bot_with_token(home: &Path, name: &str, token: &str, api: &str) -> SupervisorId {
    let bot = SupervisorId::parse(name).unwrap();
    let bot_home = supervisor_home_in(home, &bot);
    std::fs::create_dir_all(bot_home.join("secrets")).unwrap();
    std::fs::write(bot_home.join("secrets/slack-bot-token"), token).unwrap();
    std::fs::write(
        bot_home.join("env"),
        format!("FERRYX_HUB_SLACK_API={api}\n"),
    )
    .unwrap();
    bot
}

fn confirm(home: &Path, bot: &SupervisorId, token: &str) {
    let claims = Claims {
        unchecked: false,
        tokens: vec![Claim::new(
            ferryx_hub::chat::slack::PLATFORM,
            ferryx_hub::usage::sha256_hex(token),
        )],
    };
    chat_gate::store_claims(&supervisor_home_in(home, bot), &claims).unwrap();
}

/// A report of its own `topic`, so the report policy does not fold it into an earlier one.
async fn mcp_reply(context: &McpContext, topic: &str, text: &str) {
    let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
        "name":"chat.reply",
        "arguments":{"channelId":"C1","text":text,"topic":topic,"state":"completed"}}});
    let response = dispatch(context, &request).await;
    assert!(response.get("error").is_none(), "{response}");
}

#[test]
fn only_a_confirmed_token_of_the_active_bot_posts() {
    let home = tempfile_home();
    let (api, posts) = slack_stand_in();
    // Before any thread of this process reads the environment.
    std::env::set_var("HOME", &home);
    std::env::set_var("FERRYX_HUB_ISOLATED_HOME", &home);
    std::env::set_var("FERRYX_HUB_SLACK_API", &api);
    let work = bot_with_token(&home, "work", "xoxb-work", &api);
    let lab = bot_with_token(&home, "lab", "xoxb-lab", &api);
    ferryx_hub::hub_env::set_active_bot(work.clone());

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(ferryx_hub::locale::scope(
        ferryx_hub::locale::OwnerLocale::english_utc(),
        async {
            let pool = ferryx_hub::storage::memory().await.unwrap();
            let context = McpContext {
                runtime: ferryx_hub::supervisor::SupervisorRuntime::new(),
                control: Arc::new(RecordingControl::default()),
                launcher: Arc::new(FixedLauncher::new("pane")),
                pool: pool.clone(),
                meta_session_id: "meta".into(),
                tracker_token: "t".into(),
                owner_route: None,
                cron_deliver: None,
                account_quota: None,
                tracker_registry: None,
            };
            let session = SessionKey::new("slack", None::<String>, "C1", None::<String>, "cron");

            // Unconfirmed: the reply stays queued and `ferryx-cli mcp` posts nothing.
            assert!(ferryx_hub::secret_from_env("SLACK_BOT_TOKEN").is_none());
            let queued = reply::queue_and_post(&pool, &session, "stored").await;
            assert!(queued.unwrap().is_none());
            mcp_reply(&context, "task:first", "from mcp").await;
            reply::flush_pending(&pool).await.unwrap();
            assert_eq!(posts.load(Ordering::SeqCst), 0);
            assert!(!reply::pending(&pool).await.unwrap().is_empty());

            // Confirmed: the queued rows go out and the next one posts at once.
            confirm(&home, &work, "xoxb-work");
            reply::flush_pending(&pool).await.unwrap();
            assert!(reply::pending(&pool).await.unwrap().is_empty());
            let flushed = posts.load(Ordering::SeqCst);
            assert!(flushed > 0);
            mcp_reply(&context, "task:second", "after confirmation").await;
            assert!(posts.load(Ordering::SeqCst) > flushed);

            // After a bot switch the other bot's claims file decides.
            ferryx_hub::hub_env::set_active_bot(lab.clone());
            assert!(ferryx_hub::secret_from_env("SLACK_BOT_TOKEN").is_none());
            confirm(&home, &lab, "xoxb-lab");
            assert_eq!(
                ferryx_hub::secret_from_env("SLACK_BOT_TOKEN").as_deref(),
                Some("xoxb-lab")
            );

            // Both Discord names set to different values: one token under either name, and only its
            // confirmation counts.
            let lab_home = supervisor_home_in(&home, &lab);
            std::fs::write(
                lab_home.join("env"),
                "DISCORD_TOKEN=discord-second\nDISCORD_BOT_TOKEN=discord-first\n",
            )
            .unwrap();
            let read = |token: &str| {
                let sha = ferryx_hub::usage::sha256_hex(token);
                let claims = Claims {
                    unchecked: false,
                    tokens: vec![Claim::new(ferryx_hub::chat::discord::PLATFORM, sha)],
                };
                chat_gate::store_claims(&lab_home, &claims).unwrap();
                ["DISCORD_BOT_TOKEN", "DISCORD_TOKEN"]
                    .map(|name| ferryx_hub::config::usable_secret_for(name, &lab))
            };
            assert_eq!(read("discord-second"), [None, None]);
            let first = Some("discord-first".to_owned());
            assert_eq!(read("discord-first"), [first.clone(), first]);

            // A token lent to the task is read for a bot other than default too.
            std::fs::remove_file(lab_home.join("secrets/slack-bot-token")).unwrap();
            let lent = std::collections::BTreeMap::from([(
                "SLACK_BOT_TOKEN".to_owned(),
                "xoxb-lent".to_owned(),
            )]);
            let read = || ferryx_hub::config::configured_secret_for("SLACK_BOT_TOKEN", &lab);
            assert_eq!(read(), None);
            assert_eq!(
                ferryx_hub::hub_env::with_fallback(lent, async { read() })
                    .await
                    .as_deref(),
                Some("xoxb-lent")
            );
        },
    ));
    std::fs::remove_dir_all(&home).unwrap();
}

fn tempfile_home() -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!("ferryx-hub-gate-reads-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&path).unwrap();
    path
}
