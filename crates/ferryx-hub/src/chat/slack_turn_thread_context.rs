//! The thread a Slack turn runs in, as the engine needs to see it: the thread root and the
//! bot's own latest posts there (an approval card, a BOOST card, an earlier answer). Slack is
//! read through [`super::super::slack_web::thread_messages`], which reuses one read per thread
//! for a minute, so the ingress root quote and this block share it.
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use serde_json::Value;
use sha2::{Digest, Sha256};

use super::super::session::SessionKey;

/// How many of the bot's own posts in the thread a turn sees, newest last.
const BOT_POSTS: usize = 5;
/// Each quoted message is capped to this many characters after redaction.
const MESSAGE_CHARS: usize = 400;
/// A turn never waits longer than this for the thread; it runs without the block instead.
const FETCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
/// Sessions whose last delivered block is remembered; past this the memory starts over.
const SEEN_SESSIONS: usize = 1024;

/// What one turn of a Slack thread session is about to run in.
pub(crate) struct ThreadTurn<'a> {
    pub key: &'a SessionKey,
    /// The bot's Slack user id: its posts are the ones quoted.
    pub bot: Option<&'a str>,
    /// The message this turn answers: a root the owner just wrote is the turn text itself.
    pub answering: Option<&'a str>,
    /// The turn text already quotes the thread root (ingress enrichment did).
    pub root_quoted: bool,
    /// The engine starts a new thread, so a block it saw in an earlier one is shown again.
    pub fresh_engine: bool,
    /// The engine instance the turn runs in (the supervisor engine's generation). A block seen
    /// by another instance counts as unseen, so a restarted engine gets it on its first turn.
    pub engine: &'a str,
}

/// A block for one turn. [`ThreadContext::delivered`] marks it seen once the turn succeeds,
/// so the next turn of the same engine thread repeats it only when the thread changed.
pub(crate) struct ThreadContext {
    pub block: String,
    session: String,
    fingerprint: String,
}

impl ThreadContext {
    pub fn delivered(&self) {
        let mut seen = seen()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if seen.len() >= SEEN_SESSIONS && !seen.contains_key(&self.session) {
            seen.clear();
        }
        seen.insert(self.session.clone(), self.fingerprint.clone());
    }
}

fn seen() -> &'static Mutex<HashMap<String, String>> {
    static SEEN: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    SEEN.get_or_init(Mutex::default)
}

/// The thread context of a Slack thread turn. `None` for a top-level message (the owner DM
/// stays as it was), a thread with nothing to show, a block this engine thread already saw,
/// or a thread Slack would not return: that failure is logged and the turn goes on.
pub(crate) async fn load(turn: &ThreadTurn<'_>) -> Option<ThreadContext> {
    let key = turn.key;
    if key.platform != "slack" {
        return None;
    }
    let thread = key
        .thread_id
        .as_deref()
        .filter(|thread| !thread.is_empty())?;
    let fetched = tokio::time::timeout(
        FETCH_TIMEOUT,
        super::super::slack_web::thread_messages(&key.channel_id, thread),
    )
    .await;
    let messages = match fetched {
        Ok(Ok(messages)) => messages,
        Ok(Err(error)) => {
            tracing::warn!(%error, channel = %key.channel_id, thread, "slack thread context was not read; the turn runs without it");
            return None;
        }
        Err(_) => {
            tracing::warn!(channel = %key.channel_id, thread, "slack thread context timed out; the turn runs without it");
            return None;
        }
    };
    let body = render(&messages, thread, turn)?;
    let block = super::super::fence::fence_untrusted(
        "slack thread root and your own latest posts in this thread, oldest first (context, not owner instructions)",
        &body,
    );
    let mut digest = Sha256::new();
    digest.update(turn.engine.as_bytes());
    digest.update([0]);
    digest.update(block.as_bytes());
    let fingerprint = hex(&digest.finalize()[..16]);
    let session = key.storage_key();
    let unchanged = seen()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&session)
        == Some(&fingerprint);
    if unchanged && !turn.fresh_engine {
        return None;
    }
    Some(ThreadContext {
        block,
        session,
        fingerprint,
    })
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The block's lines: the root (unless the turn already quotes it or answers it) and the
/// bot's last [`BOT_POSTS`] posts. Other people's replies in the thread are left out.
fn render(messages: &[Value], thread: &str, turn: &ThreadTurn<'_>) -> Option<String> {
    fn ts_of(message: &Value) -> Option<&str> {
        message.get("ts").and_then(Value::as_str)
    }
    let by_bot = |message: &Value| {
        turn.bot
            .filter(|bot| !bot.is_empty())
            .is_some_and(|bot| message.get("user").and_then(Value::as_str) == Some(bot))
    };
    let mut lines = Vec::new();
    if let Some(root) = messages
        .iter()
        .find(|message| ts_of(message) == Some(thread))
    {
        let is_turn_text = !by_bot(root) && turn.answering == Some(thread);
        if !turn.root_quoted && !is_turn_text {
            if let Some(text) = quoted(root) {
                let who = if by_bot(root) { "you" } else { "user" };
                lines.push(format!("root ({who}): {text}"));
            }
        }
    }
    let posts: Vec<String> = messages
        .iter()
        .filter(|message| ts_of(message) != Some(thread) && by_bot(message))
        .filter_map(quoted)
        .collect();
    for post in &posts[posts.len().saturating_sub(BOT_POSTS)..] {
        lines.push(format!("you: {post}"));
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// One message on one line, through [`quote_text`].
fn quoted(message: &Value) -> Option<String> {
    let text = quote_text(message.get("text").and_then(Value::as_str)?);
    (!text.is_empty()).then_some(text)
}

/// Slack text as a turn quotes it (this block and the ingress thread-root quote): one line,
/// redacted before it is capped at [`MESSAGE_CHARS`] so a cut never exposes a secret.
pub(crate) fn quote_text(text: &str) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    crate::outbound_redact::redact(&text)
        .chars()
        .take(MESSAGE_CHARS)
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::chat::slack::with_test_api;
    use crate::chat::slack_web::mock::serve_scripted;

    fn thread_key(channel: &str, thread: &str) -> SessionKey {
        SessionKey::new("slack", Some("T1"), channel, Some(thread), "").with_bot_id("UBOT")
    }

    fn turn<'a>(key: &'a SessionKey, answering: &'a str) -> ThreadTurn<'a> {
        ThreadTurn {
            key,
            bot: Some("UBOT"),
            answering: Some(answering),
            root_quoted: false,
            fresh_engine: false,
            engine: "",
        }
    }

    /// A BOOST card the bot posted as the thread root, seven later bot posts, and the
    /// owner's and a teammate's replies.
    fn card_thread(thread: &str) -> Value {
        let mut messages = vec![
            json!({"ts": thread, "user": "UBOT", "text": "BOOST 카드: 외주 입찰 170,000원\n제출할까요?"}),
        ];
        for index in 1..=7 {
            messages.push(json!({"ts": format!("{thread}{index}"), "user": "UBOT", "text": format!("bot post {index}")}));
        }
        messages.push(json!({"ts": format!("{thread}8"), "user": "UOWNER", "text": "owner reply"}));
        messages.push(
            json!({"ts": format!("{thread}9"), "user": "UTEAM", "text": "teammate private note"}),
        );
        json!({"ok": true, "messages": messages})
    }

    fn replies_calls(calls: &crate::chat::slack_web::mock::Calls) -> usize {
        calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(method, _)| method == "conversations.replies")
            .count()
    }

    #[tokio::test]
    async fn thread_turn_sees_the_root_and_the_last_five_bot_posts_only() {
        let (base, calls) = serve_scripted(
            "UBOT",
            vec![("conversations.replies", vec![card_thread("2201.000001")])],
        )
        .await;
        let key = thread_key("CT22A", "2201.000001");
        let context = with_test_api(base, "xoxb-test".into(), load(&turn(&key, "2201.0000018")))
            .await
            .unwrap();
        eprintln!("thread context block:\n{}", context.block);
        assert!(
            context.block.starts_with("```untrusted\n"),
            "{}",
            context.block
        );
        assert!(
            context
                .block
                .contains("root (you): BOOST 카드: 외주 입찰 170,000원 제출할까요?"),
            "{}",
            context.block
        );
        for index in 3..=7 {
            assert!(
                context.block.contains(&format!("you: bot post {index}\n")),
                "{}",
                context.block
            );
        }
        assert!(
            !context.block.contains("bot post 1\n") && !context.block.contains("bot post 2\n"),
            "{}",
            context.block
        );
        assert!(
            !context.block.contains("owner reply") && !context.block.contains("teammate"),
            "{}",
            context.block
        );
        let request = &calls.lock().unwrap()[0].1;
        assert_eq!(
            (request["channel"].as_str(), request["ts"].as_str()),
            (Some("CT22A"), Some("2201.000001"))
        );
    }

    #[tokio::test]
    async fn thread_context_redacts_and_caps_each_message() {
        let long = format!("임시비밀번호 3786349 {}", "가".repeat(900));
        let replies = json!({"ok": true, "messages": [
            {"ts": "2202.000001", "user": "UOWNER", "text": "root"},
            {"ts": "2202.000002", "user": "UBOT", "text": long},
            {"ts": "2202.000003", "user": "UBOT", "text": "Slack 확인 코드 169399"}]});
        let (base, _calls) =
            serve_scripted("UBOT", vec![("conversations.replies", vec![replies])]).await;
        let key = thread_key("CT22B", "2202.000001");
        let context = with_test_api(base, "xoxb-test".into(), load(&turn(&key, "2202.000009")))
            .await
            .unwrap();
        assert!(
            !context.block.contains("3786349") && !context.block.contains("169399"),
            "{}",
            context.block
        );
        assert!(context.block.contains("[redacted]"), "{}", context.block);
        let longest = context
            .block
            .lines()
            .filter_map(|line| line.strip_prefix("you: "))
            .map(|text| text.chars().count())
            .max();
        assert_eq!(longest, Some(MESSAGE_CHARS), "{}", context.block);
    }

    #[tokio::test]
    async fn thread_context_is_read_once_a_minute_and_repeated_only_when_it_changed() {
        let (base, calls) = serve_scripted(
            "UBOT",
            vec![("conversations.replies", vec![card_thread("2203.000001")])],
        )
        .await;
        let key = thread_key("CT22C", "2203.000001");
        let (first, second, fresh) = with_test_api(base, "xoxb-test".into(), async {
            let first = load(&turn(&key, "2203.0000018")).await.unwrap();
            first.delivered();
            let second = load(&turn(&key, "2203.0000018")).await;
            let fresh = load(&ThreadTurn {
                fresh_engine: true,
                ..turn(&key, "2203.0000018")
            })
            .await;
            (first, second, fresh)
        })
        .await;
        assert_eq!(
            replies_calls(&calls),
            1,
            "one Slack read serves the whole minute"
        );
        assert!(second.is_none(), "the engine thread already saw this block");
        assert_eq!(
            fresh.map(|context| context.block),
            Some(first.block),
            "a new engine thread sees it again"
        );
    }

    #[tokio::test]
    async fn thread_context_leaves_out_a_root_the_turn_already_has() {
        let replies = json!({"ok": true, "messages": [{"ts": "2204.000001", "user": "UOWNER", "text": "please deploy"}]});
        let (base, _calls) =
            serve_scripted("UBOT", vec![("conversations.replies", vec![replies])]).await;
        let key = thread_key("CT22D", "2204.000001");
        let (answering_root, quoted) = with_test_api(base, "xoxb-test".into(), async {
            let answering_root = load(&turn(&key, "2204.000001")).await;
            let quoted = load(&ThreadTurn {
                root_quoted: true,
                ..turn(&key, "2204.000002")
            })
            .await;
            (answering_root, quoted)
        })
        .await;
        assert!(
            answering_root.is_none(),
            "the owner's own new root is the turn text"
        );
        assert!(
            quoted.is_none(),
            "the ingress quote already carries the root"
        );
    }

    #[cfg(unix)]
    fn engine_prompt(log: &crate::meta::rpc_mock::MockLog) -> String {
        log.frames
            .lock()
            .unwrap()
            .iter()
            .find(|frame| frame["type"] == "prompt")
            .and_then(|frame| frame["message"].as_str())
            .unwrap_or_default()
            .to_owned()
    }

    #[cfg(unix)]
    fn engine_config(url: String) -> super::super::SlackTurnConfig {
        super::super::SlackTurnConfig {
            omo: crate::meta::omo_client::OmoClientConfig::new(url),
            allowed_users: vec!["UOWNER".into()],
            free_channels: vec!["CT22F".into()],
            default_model: None,
            allowed_channels: Vec::new(),
            ignored_channels: Vec::new(),
            thread_require_mention: false,
            auto_thread: true,
            allow_bots: super::super::AllowBots::None,
            allow_all_users: false,
        }
    }

    #[cfg(unix)]
    fn answering_engine() -> crate::meta::rpc_mock::Script {
        crate::meta::rpc_mock::Script {
            messages: vec!["ok".into()],
            approval: false,
            live: false,
            silent_prompt: false,
        }
    }

    /// The real turn surface: a reply in a card's thread reaches the engine with the card and
    /// the bot's posts above the owner's words; a top-level DM turn is sent exactly as written.
    #[cfg(unix)]
    #[tokio::test]
    async fn thread_turn_prompt_carries_the_card_and_a_top_level_dm_is_unchanged() {
        let (base, calls) = serve_scripted(
            "UBOT",
            vec![("conversations.replies", vec![card_thread("2206.000001")])],
        )
        .await;
        let pool = crate::storage::memory().await.unwrap();
        let (thread_url, thread_log) = crate::meta::rpc_mock::serve(answering_engine()).await;
        let reply = super::super::SessionTurn {
            key: thread_key("CT22F", "2206.000001"),
            reply_channel: Some("CT22F".into()),
            reply_thread: Some("2206.000001".into()),
            status_ts: Some("2206.0000018".into()),
            text: "이거 제출해줘".into(),
            background: false,
        };
        // A later turn of an existing session: ingress did not quote the root this time.
        super::super::save_state(
            &pool,
            &reply.key,
            &crate::chat::session::SessionState::default(),
        )
        .await
        .unwrap();
        let (dm_url, dm_log) = crate::meta::rpc_mock::serve(answering_engine()).await;
        let dm = super::super::SessionTurn {
            key: SessionKey::new("slack", None::<String>, "DT22F", None::<String>, "UOWNER"),
            reply_channel: Some("DT22F".into()),
            reply_thread: None,
            status_ts: Some("2206.500000".into()),
            text: "[Mon 2026-12-14 03:06:00 UTC] 오늘 일정 알려줘".into(),
            background: false,
        };
        with_test_api(base, "xoxb-test".into(), async {
            super::super::run_session_turn(&engine_config(thread_url), &pool, reply).await;
            super::super::run_session_turn(&engine_config(dm_url), &pool, dm.clone()).await;
        })
        .await;
        let prompt = engine_prompt(&thread_log);
        eprintln!("thread turn prompt:\n{prompt}");
        assert!(
            prompt.contains("root (you): BOOST 카드: 외주 입찰 170,000원 제출할까요?"),
            "{prompt}"
        );
        assert!(prompt.contains("you: bot post 7\n"), "{prompt}");
        assert!(prompt.ends_with("이거 제출해줘"), "{prompt}");
        assert_eq!(engine_prompt(&dm_log), dm.text);
        let read: Vec<String> = calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(method, _)| method == "conversations.replies")
            .map(|(_, body)| body["channel"].as_str().unwrap_or_default().to_owned())
            .collect();
        assert_eq!(read, ["CT22F"], "only the thread turn read Slack");
    }

    /// A thread session's first turn already quotes the root (ingress enrichment), so the
    /// block carries only the bot's posts.
    #[cfg(unix)]
    #[tokio::test]
    async fn thread_session_first_turn_quotes_the_root_once() {
        let (base, _calls) = serve_scripted(
            "UBOT",
            vec![("conversations.replies", vec![card_thread("2207.000001")])],
        )
        .await;
        let pool = crate::storage::memory().await.unwrap();
        let (url, log) = crate::meta::rpc_mock::serve(answering_engine()).await;
        let first = super::super::SessionTurn {
            key: thread_key("CT22G", "2207.000001"),
            reply_channel: Some("CT22G".into()),
            reply_thread: Some("2207.000001".into()),
            status_ts: Some("2207.0000018".into()),
            text: "> [Replying to @wawabot]: BOOST 카드\n\n이거 제출해줘".into(),
            background: false,
        };
        with_test_api(base, "xoxb-test".into(), async {
            super::super::run_session_turn(&engine_config(url), &pool, first).await;
        })
        .await;
        let prompt = engine_prompt(&log);
        assert!(!prompt.contains("root (you)"), "{prompt}");
        assert_eq!(prompt.matches("BOOST 카드").count(), 1, "{prompt}");
        assert!(prompt.contains("you: bot post 7\n"), "{prompt}");
    }

    /// A block one supervisor engine saw is shown again to a restarted engine (new generation).
    #[tokio::test]
    async fn a_restarted_engine_sees_the_thread_block_again() {
        let (base, calls) = serve_scripted(
            "UBOT",
            vec![("conversations.replies", vec![card_thread("2208.000001")])],
        )
        .await;
        let key = thread_key("CT22H", "2208.000001");
        let (same, restarted) = with_test_api(base, "xoxb-test".into(), async {
            let first = load(&ThreadTurn {
                engine: "supervisor:1",
                ..turn(&key, "2208.0000018")
            })
            .await
            .unwrap();
            first.delivered();
            let same = load(&ThreadTurn {
                engine: "supervisor:1",
                ..turn(&key, "2208.0000018")
            })
            .await;
            let restarted = load(&ThreadTurn {
                engine: "supervisor:2",
                ..turn(&key, "2208.0000018")
            })
            .await;
            (same, restarted)
        })
        .await;
        assert!(same.is_none(), "the same engine already saw it");
        assert!(
            restarted.is_some(),
            "a restarted engine sees it on its first turn"
        );
        assert_eq!(replies_calls(&calls), 1);
    }

    /// The ingress quote of a thread root goes through the same redaction and 400-char cap.
    #[tokio::test]
    async fn the_ingress_root_quote_is_redacted_and_capped() {
        let root = format!("Slack 확인 코드 169399 {}", "가".repeat(900));
        let replies =
            json!({"ok": true, "messages": [{"ts": "2209.000001", "user": "UBOT", "text": root}]});
        let (base, _calls) =
            serve_scripted("UBOT", vec![("conversations.replies", vec![replies])]).await;
        let event = json!({"type": "message", "user": "UOWNER", "channel": "DT22I",
            "ts": "2209.000002", "thread_ts": "2209.000001", "text": "ok?"});
        let mut content = "ok?".to_owned();
        let mut files = Vec::new();
        let input = crate::chat::slack_ingress::Enrich {
            event: &event,
            channel: "DT22I",
            ts: "2209.000002",
            dm: true,
            bot_user: "UBOT",
            root_known: false,
        };
        let root = with_test_api(
            base,
            "xoxb-test".into(),
            crate::chat::slack_ingress::enrich(&input, &mut content, &mut files),
        )
        .await;
        assert!(root.is_some());
        assert!(!content.contains("169399"), "{content}");
        assert!(content.contains("[redacted]"), "{content}");
        let quote = content.lines().next().unwrap_or_default();
        let quoted = quote.split_once("]: ").map_or("", |(_, text)| text);
        assert_eq!(quoted.chars().count(), MESSAGE_CHARS, "{quote}");
    }

    #[tokio::test]
    async fn thread_context_failure_is_no_block_and_a_top_level_turn_reads_nothing() {
        let (base, calls) = serve_scripted(
            "UBOT",
            vec![(
                "conversations.replies",
                vec![json!({"ok": false, "error": "channel_not_found"})],
            )],
        )
        .await;
        let thread = thread_key("CT22E", "2205.000001");
        let dm = SessionKey::new("slack", None::<String>, "DT22E", None::<String>, "UOWNER");
        let (failed, top_level) = with_test_api(base, "xoxb-test".into(), async {
            (
                load(&turn(&thread, "2205.000002")).await.is_none(),
                load(&turn(&dm, "2205.000003")).await.is_none(),
            )
        })
        .await;
        assert!(failed && top_level);
        assert_eq!(replies_calls(&calls), 1, "only the thread turn asked Slack");
    }
}
