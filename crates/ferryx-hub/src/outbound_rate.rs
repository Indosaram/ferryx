//! Per-conversation cap on the bot's plain posts to owner-facing conversations.
//!
//! Every conversation the hub posts to belongs to the owner (his DM, the home and work channels
//! and their threads), so every Slack `chat.postMessage` without blocks counts against [`CAP`]
//! posts per [`WINDOW`] for its (platform, channel, thread). A post past the cap is not sent: it
//! is stored, already redacted, in `outbound_overflow`, and once the conversation has room again
//! [`RateCap::flush_due`] posts one line naming how many were collapsed with the first line of up
//! to [`COLLAPSE_LINES`] of them. While a conversation has held posts, every later plain post is
//! held too, so the collapse line comes first and order is kept.
//!
//! Never held: posts with blocks (approval and other cards), edits, reactions, posts made under
//! [`keep`] (holding and progress lines, direct answers to the owner, posts whose `ts` the caller
//! needs; they still count toward the cap) and posts into a conversation where the owner wrote
//! within [`OWNER_REPLY_GRACE`].
use std::sync::Arc;
#[cfg(test)]
use std::sync::Mutex;

use chrono::{DateTime, Duration, Utc};
use sqlx::SqlitePool;

use crate::error::Result;
use crate::running_bot::BotSlot;

/// Plain posts one conversation may receive per [`WINDOW`].
pub const CAP: usize = 12;
pub const WINDOW: Duration = Duration::minutes(10);
/// A post into a conversation the owner wrote in this recently is his reply and always goes out.
pub const OWNER_REPLY_GRACE: Duration = Duration::seconds(60);
/// Held posts whose first line the collapse line quotes.
pub const COLLAPSE_LINES: usize = 5;
const LINE_CHARS: usize = 120;
/// How often [`serve`] looks for conversations whose held posts can be collapsed.
pub const FLUSH_EVERY: std::time::Duration = std::time::Duration::from_secs(30);
/// The dashboard route that lists held posts in full (`dashboard_api::outbound_overflow`).
pub const DASHBOARD_ROUTE: &str = "/api/outbound/overflow";

tokio::task_local! {
    static KEEP: ();
}

/// Runs `future` with its posts exempt from being held; they still count toward the cap.
pub async fn keep<F: std::future::Future>(future: F) -> F::Output {
    KEEP.scope((), future).await
}

#[cfg(feature = "hub-slack")]
fn kept() -> bool {
    KEEP.try_with(|_| ()).is_ok()
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Conversation {
    pub platform: String,
    pub channel: String,
    pub thread: Option<String>,
}

struct OwnerMessage {
    platform: String,
    channel: String,
    thread: Option<String>,
    ts: String,
    at: DateTime<Utc>,
}

static OWNER_MESSAGES: BotSlot<Vec<OwnerMessage>> = BotSlot::new();
const OWNER_MESSAGES_KEPT: usize = 64;

const DISCORD_EPOCH_MS: u64 = 1_420_070_400_000;

/// Records an owner message (Slack `<secs>.<micros>`, RFC3339, Discord snowflake, or Telegram
/// Unix epoch seconds) so the bot's replies to it within [`OWNER_REPLY_GRACE`] are never held.
pub fn note_owner_message(platform: &str, channel: &str, thread: Option<&str>, ts: &str) {
    let Some(at) = message_ts_time(ts) else {
        return;
    };
    OWNER_MESSAGES.with(|messages| {
        messages.retain(|message| at - message.at <= WINDOW);
        if messages.len() >= OWNER_MESSAGES_KEPT {
            messages.remove(0);
        }
        messages.push(OwnerMessage {
            platform: platform.to_owned(),
            channel: channel.to_owned(),
            thread: thread.map(str::to_owned),
            ts: ts.to_owned(),
            at,
        });
    });
}

fn message_ts_time(ts: &str) -> Option<DateTime<Utc>> {
    let trimmed = ts.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt.with_timezone(&Utc));
    }
    if let Some((secs_str, micros_str)) = trimmed.split_once('.') {
        if !secs_str.is_empty()
            && secs_str.bytes().all(|byte| byte.is_ascii_digit())
            && !micros_str.is_empty()
            && micros_str.bytes().all(|byte| byte.is_ascii_digit())
        {
            let secs = secs_str.parse::<i64>().ok()?;
            let frac_len = micros_str.len().min(6);
            let nanos = micros_str[..frac_len]
                .parse::<u32>()
                .ok()
                .map(|value| {
                    let scale = 10_u32.pow(6_u32.saturating_sub(frac_len as u32));
                    value.saturating_mul(scale).saturating_mul(1_000)
                })
                .filter(|&nanos| nanos < 1_000_000_000)
                .unwrap_or(0);
            return DateTime::from_timestamp(secs, nanos);
        }
        return None;
    }
    if trimmed.bytes().all(|byte| byte.is_ascii_digit()) {
        let len = trimmed.len();
        if (17..=20).contains(&len) {
            let snowflake = trimmed.parse::<u64>().ok()?;
            let millis = (snowflake >> 22).checked_add(DISCORD_EPOCH_MS)?;
            let millis_i64 = i64::try_from(millis).ok()?;
            return DateTime::from_timestamp_millis(millis_i64);
        }
        if (9..=11).contains(&len) {
            let secs = trimmed.parse::<i64>().ok()?;
            return DateTime::from_timestamp(secs, 0);
        }
    }
    None
}

fn replies_to_owner(conversation: &Conversation, now: DateTime<Utc>) -> bool {
    let replies = |message: &OwnerMessage| {
        message.platform == conversation.platform
            && message.channel == conversation.channel
            && (now - message.at).abs() <= OWNER_REPLY_GRACE
            && match conversation.thread.as_deref() {
                None => true,
                Some(thread) => message.thread.as_deref() == Some(thread) || message.ts == thread,
            }
    };
    OWNER_MESSAGES.with(|messages| messages.iter().any(replies))
}

#[derive(Clone)]
enum Clock {
    System,
    #[cfg(test)]
    Manual(Arc<Mutex<DateTime<Utc>>>),
}

impl Clock {
    fn now(&self) -> DateTime<Utc> {
        match self {
            Self::System => Utc::now(),
            #[cfg(test)]
            Self::Manual(at) => *at.lock().unwrap(),
        }
    }
}

/// The cap's state lives in the hub store: when each conversation's counted posts went out
/// (`outbound_sent`, so a restart does not grant a fresh [`CAP`]) and the posts it held.
pub struct RateCap {
    pool: SqlitePool,
    clock: Clock,
}

type HeldRow = (i64, String, String, Option<String>, String);

impl RateCap {
    pub fn new(pool: SqlitePool) -> Self {
        Self {
            pool,
            clock: Clock::System,
        }
    }

    async fn has_room(&self, conversation: &Conversation, now: DateTime<Utc>) -> Result<bool> {
        let sent: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM outbound_sent
              WHERE platform = ? AND channel = ? AND thread IS ? AND sent_at > ?",
        )
        .bind(&conversation.platform)
        .bind(&conversation.channel)
        .bind(&conversation.thread)
        .bind((now - WINDOW).to_rfc3339())
        .fetch_one(&self.pool)
        .await?;
        Ok(usize::try_from(sent).unwrap_or(usize::MAX) < CAP)
    }

    async fn count(&self, conversation: &Conversation, now: DateTime<Utc>) -> Result<()> {
        sqlx::query("DELETE FROM outbound_sent WHERE sent_at <= ?")
            .bind((now - WINDOW).to_rfc3339())
            .execute(&self.pool)
            .await?;
        sqlx::query(
            "INSERT INTO outbound_sent (platform, channel, thread, sent_at) VALUES (?, ?, ?, ?)",
        )
        .bind(&conversation.platform)
        .bind(&conversation.channel)
        .bind(&conversation.thread)
        .bind(now.to_rfc3339())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn has_held(&self, conversation: &Conversation) -> Result<bool> {
        Ok(sqlx::query_scalar::<_, i64>(
            "SELECT EXISTS(SELECT 1 FROM outbound_overflow WHERE flushed_at IS NULL
               AND platform = ? AND channel = ? AND thread IS ?)",
        )
        .bind(&conversation.platform)
        .bind(&conversation.channel)
        .bind(&conversation.thread)
        .fetch_one(&self.pool)
        .await?
            == 1)
    }

    /// Whether a post may leave now; one that may is counted.
    async fn take_room(&self, conversation: &Conversation, keep: bool) -> Result<bool> {
        let now = self.clock.now();
        let room = keep
            || replies_to_owner(conversation, now)
            || (!self.has_held(conversation).await? && self.has_room(conversation, now).await?);
        if room {
            self.count(conversation, now).await?;
        }
        Ok(room)
    }

    /// Decides one plain post: `false` sends it (and counts it), `true` stored it in
    /// `outbound_overflow` instead.
    pub async fn admit(&self, conversation: &Conversation, text: &str, keep: bool) -> Result<bool> {
        if self.take_room(conversation, keep).await? {
            return Ok(false);
        }
        sqlx::query(
            "INSERT INTO outbound_overflow (platform, channel, thread, text, created_at)
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(&conversation.platform)
        .bind(&conversation.channel)
        .bind(&conversation.thread)
        .bind(text)
        .bind(self.clock.now().to_rfc3339())
        .execute(&self.pool)
        .await?;
        Ok(true)
    }

    /// Posts one collapse line for every conversation whose held posts can go out now (it has
    /// room under the cap again) and marks those posts flushed. `post` sends the line and says
    /// whether it was posted; a conversation it did not post keeps its rows for the next pass.
    /// Returns how many collapse lines were posted.
    pub async fn flush_due<P, F>(&self, post: P) -> Result<usize>
    where
        P: Fn(Conversation, String) -> F,
        F: std::future::Future<Output = Result<bool>>,
    {
        let rows: Vec<HeldRow> = sqlx::query_as(
            "SELECT id, platform, channel, thread, text FROM outbound_overflow
              WHERE flushed_at IS NULL ORDER BY id",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut held: Vec<(Conversation, i64, Vec<String>)> = Vec::new();
        for (id, platform, channel, thread, text) in rows {
            let conversation = Conversation {
                platform,
                channel,
                thread,
            };
            match held.iter_mut().find(|(known, _, _)| *known == conversation) {
                Some((_, last, texts)) => {
                    *last = id;
                    texts.push(text);
                }
                None => held.push((conversation, id, vec![text])),
            }
        }
        let mut posted = 0;
        for (conversation, last, texts) in held {
            if !self.has_room(&conversation, self.clock.now()).await? {
                continue;
            }
            match post(conversation.clone(), collapse_text(&texts)).await {
                Ok(true) => {}
                Ok(false) => continue,
                Err(error) if error.permanent_refusal().is_some() => {
                    tracing::error!(%error, channel = %conversation.channel, "held posts can never be delivered; they stay on the dashboard only");
                }
                Err(error) => {
                    tracing::warn!(%error, channel = %conversation.channel, "collapse line for held posts was not posted");
                    continue;
                }
            }
            posted += 1;
            sqlx::query(
                "UPDATE outbound_overflow SET flushed_at = ?
                  WHERE flushed_at IS NULL AND id <= ? AND platform = ? AND channel = ? AND thread IS ?",
            )
            .bind(self.clock.now().to_rfc3339())
            .bind(last)
            .bind(&conversation.platform)
            .bind(&conversation.channel)
            .bind(&conversation.thread)
            .execute(&self.pool)
            .await?;
        }
        Ok(posted)
    }
}

fn first_line(text: &str) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    if line.chars().count() > LINE_CHARS {
        format!("{}...", line.chars().take(LINE_CHARS).collect::<String>())
    } else {
        line.to_owned()
    }
}

/// The one line that replaces `texts`, the held posts of one conversation, in the owner's
/// language.
pub fn collapse_text(texts: &[String]) -> String {
    let count = texts.len();
    let mut text = crate::locale::text(
        &format!("{count}개 메시지를 묶었어요. 10분 동안 이 대화에 보낼 글이 너무 많아 첫 줄만 모았어요."),
        &format!("Collapsed {count} messages: this conversation had too many posts in 10 minutes, so here are their first lines."),
    );
    for held in texts.iter().take(COLLAPSE_LINES) {
        text.push_str("\n- ");
        text.push_str(&first_line(held));
    }
    if count > COLLAPSE_LINES {
        let more = count - COLLAPSE_LINES;
        text.push_str(&crate::locale::text(
            &format!("\n- 외 {more}개"),
            &format!("\n- and {more} more"),
        ));
    }
    text.push_str(&crate::locale::text(
        &format!("\n전체 내용은 대시보드({DASHBOARD_ROUTE})에서 볼 수 있어요."),
        &format!("\nThe full messages are on the dashboard ({DASHBOARD_ROUTE})."),
    ));
    text
}

static GLOBAL: BotSlot<Arc<RateCap>> = BotSlot::new();

#[cfg(all(test, feature = "hub-slack"))]
tokio::task_local! {
    static TEST_CAP: Arc<RateCap>;
}

/// The cap in force. Tests never see the process-wide one: only a test that scopes its own
/// cap is capped, so the crate's other tests posting to the mock are unaffected.
#[cfg(feature = "hub-slack")]
fn current() -> Option<Arc<RateCap>> {
    #[cfg(test)]
    {
        TEST_CAP.try_with(Arc::clone).ok()
    }
    #[cfg(not(test))]
    {
        GLOBAL.get()
    }
}

/// Installs the cap on `pool` for this process and collapses held posts every [`FLUSH_EVERY`].
/// A later call (a new hub generation) replaces the cap; aborting the task stops the flushing.
pub async fn serve(pool: SqlitePool) {
    let cap = Arc::new(RateCap::new(pool));
    GLOBAL.set(cap.clone());
    let mut every = tokio::time::interval(FLUSH_EVERY);
    loop {
        every.tick().await;
        if let Err(error) = cap.flush_due(post_collapse).await {
            tracing::warn!(%error, "held owner-channel posts were not collapsed");
        }
    }
}

/// Posts a collapse line into its conversation. It counts toward the cap like any post.
async fn post_collapse(conversation: Conversation, text: String) -> Result<bool> {
    #[cfg(feature = "hub-slack")]
    if conversation.platform == "slack" {
        let mut body = serde_json::json!({"channel": conversation.channel, "text": text});
        if let Some(thread) = conversation.thread {
            body["thread_ts"] = serde_json::json!(thread);
        }
        return keep(crate::chat::slack::call_method("chat.postMessage", body)).await;
    }
    #[cfg(feature = "hub-discord")]
    if conversation.platform == "discord" {
        return keep(crate::chat::discord::deliver(&conversation.channel, &text)).await;
    }
    #[cfg(feature = "hub-telegram")]
    if conversation.platform == "telegram" {
        return keep(crate::chat::telegram::deliver(&conversation.channel, &text)).await;
    }
    let _ = (conversation, text);
    Ok(false)
}

#[cfg(feature = "hub-slack")]
tokio::task_local! {
    static IN_LEDGER: ();
}

/// Posts a `chat_outbox` row. A post the cap holds is not sent and not copied: its row stays
/// undelivered and the outbox retry posts it once there is room.
#[cfg(feature = "hub-slack")]
pub(crate) async fn in_ledger<F: std::future::Future>(post: F) -> F::Output {
    IN_LEDGER.scope((), post).await
}

/// Whether the transport must hold this Slack write instead of sending it. Only a plain
/// `chat.postMessage` (no blocks) is ever held; a cap that cannot read its store sends.
#[cfg(feature = "hub-slack")]
pub(crate) async fn hold_slack_post(method: &str, body: &serde_json::Value) -> bool {
    use serde_json::Value;
    if method != "chat.postMessage" || body.get("blocks").is_some_and(|blocks| !blocks.is_null()) {
        return false;
    }
    let Some(cap) = current() else { return false };
    let Some(channel) = body.get("channel").and_then(Value::as_str) else {
        return false;
    };
    let conversation = Conversation {
        platform: "slack".to_owned(),
        channel: channel.to_owned(),
        thread: body
            .get("thread_ts")
            .and_then(Value::as_str)
            .map(str::to_owned),
    };
    let text = body.get("text").and_then(Value::as_str).unwrap_or_default();
    let held = if IN_LEDGER.try_with(|()| ()).is_ok() {
        cap.take_room(&conversation, kept()).await.map(|room| !room)
    } else {
        cap.admit(&conversation, text, kept()).await
    };
    match held {
        Ok(held) => {
            if held {
                tracing::info!(channel, "owner-channel post held by the outbound rate cap");
            }
            held
        }
        Err(error) => {
            tracing::warn!(%error, "outbound rate cap could not decide; posting");
            false
        }
    }
}

/// The `ok` answer a held post reports in place of Slack's: no `ts`, `held: true`.
#[cfg(feature = "hub-slack")]
pub(crate) fn held_response(body: &serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "ok": true,
        "channel": body.get("channel").cloned().unwrap_or_default(),
        "held": true,
    })
}

#[cfg(feature = "hub-slack")]
pub(crate) fn was_held(response: &serde_json::Value) -> bool {
    response.get("held").and_then(serde_json::Value::as_bool) == Some(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(seconds: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000 + seconds, 0).unwrap()
    }

    #[test]
    fn collapse_text_names_the_count_and_quotes_five_first_lines() {
        let texts: Vec<String> = (0..8)
            .map(|i| format!("cron line {i}\nsecond line"))
            .collect();
        let text = collapse_text(&texts);
        eprintln!("collapse line: {text}");
        assert!(text.starts_with("8개 메시지를 묶었어요"), "{text}");
        for i in 0..5 {
            assert!(text.contains(&format!("- cron line {i}")), "{text}");
        }
        assert!(!text.contains("cron line 5"), "{text}");
        assert!(!text.contains("second line"), "{text}");
        assert!(text.contains("외 3개"), "{text}");
        assert!(text.contains(DASHBOARD_ROUTE), "{text}");
        let english = crate::locale::with(crate::locale::OwnerLocale::english_utc(), || {
            collapse_text(&texts)
        });
        assert!(english.starts_with("Collapsed 8 messages"), "{english}");
        assert!(!english.contains("묶었어요"), "{english}");
    }

    #[test]
    fn a_long_first_line_is_cut() {
        let line = first_line(&format!("\n  {}  \nrest", "x".repeat(300)));
        assert_eq!(line.chars().count(), LINE_CHARS + 3);
        assert!(line.ends_with("..."));
    }

    #[tokio::test]
    async fn the_cap_holds_the_thirteenth_post_and_counts_kept_posts() {
        let clock = Arc::new(Mutex::new(at(0)));
        let cap = RateCap {
            pool: crate::storage::memory().await.unwrap(),
            clock: Clock::Manual(clock.clone()),
        };
        let other = Conversation {
            platform: "slack".into(),
            channel: "C-OTHER-8".into(),
            thread: None,
        };
        let thread = Conversation {
            thread: Some("1800000000.000100".into()),
            ..other.clone()
        };
        for _ in 0..11 {
            assert!(!cap.admit(&other, "x", false).await.unwrap());
        }
        assert!(
            !cap.admit(&other, "holding line", true).await.unwrap(),
            "a kept post is sent"
        );
        assert!(
            cap.admit(&other, "13th", false).await.unwrap(),
            "the kept post counted"
        );
        assert!(
            !cap.admit(&other, "kept", true).await.unwrap(),
            "a kept post is never held"
        );
        assert!(!cap
            .admit(&thread, "another thread has its own cap", false)
            .await
            .unwrap());
        *clock.lock().unwrap() = at(11 * 60);
        assert!(cap
            .admit(&other, "waits behind the held post", false)
            .await
            .unwrap());
    }

    #[test]
    fn message_ts_time_parses_slack_discord_telegram_and_rfc3339() {
        // Slack "<secs>.<micros>"
        assert_eq!(
            message_ts_time("1800000060.000200"),
            DateTime::from_timestamp(1_800_000_060, 200_000)
        );
        // RFC3339 (UTC and offset)
        let expected_rfc = DateTime::from_timestamp(1_798_165_800, 0).unwrap();
        assert_eq!(message_ts_time("2026-12-25T02:30:00Z"), Some(expected_rfc));
        assert_eq!(
            message_ts_time("2026-12-25T11:30:00+09:00"),
            Some(expected_rfc)
        );
        // Discord snowflake (17..=20 ASCII digits)
        let target_ms: u64 = 1_798_156_800_000;
        let snowflake = (target_ms - DISCORD_EPOCH_MS) << 22;
        let snowflake_str = snowflake.to_string();
        assert!((17..=20).contains(&snowflake_str.len()));
        assert_eq!(
            message_ts_time(&snowflake_str),
            DateTime::from_timestamp_millis(target_ms as i64)
        );
        // Telegram Unix epoch seconds (9..=11 ASCII digits)
        assert_eq!(
            message_ts_time("1798156800"),
            DateTime::from_timestamp(1_798_156_800, 0)
        );
        assert_eq!(
            message_ts_time("999999999"),
            DateTime::from_timestamp(999_999_999, 0)
        );
        // Invalid or non-timestamp numbers are rejected
        assert_eq!(message_ts_time(""), None);
        assert_eq!(message_ts_time("12345"), None);
        assert_eq!(message_ts_time("1234567890123"), None);
        assert_eq!(message_ts_time("not-a-timestamp"), None);
    }

    #[tokio::test]
    async fn note_owner_message_honors_multi_platform_timestamps_for_reply_grace() {
        let base = DateTime::from_timestamp(1_798_156_800, 0).unwrap();
        let clock = Arc::new(Mutex::new(base + Duration::seconds(10)));
        let cap = RateCap {
            pool: crate::storage::memory().await.unwrap(),
            clock: Clock::Manual(clock.clone()),
        };

        let target_ms = u64::try_from(base.timestamp_millis()).unwrap();
        let discord_snowflake = ((target_ms - DISCORD_EPOCH_MS) << 22).to_string();
        let telegram_unix = base.timestamp().to_string();
        let rfc3339 = base.to_rfc3339();
        let slack_ts = format!("{}.000100", base.timestamp());

        let cases = [
            ("slack", "C-MP-SLACK", slack_ts),
            ("discord", "C-MP-DISCORD", discord_snowflake),
            ("telegram", "C-MP-TELEGRAM", telegram_unix),
            ("discord", "C-MP-RFC3339", rfc3339),
        ];

        for (platform, channel, ts) in cases {
            let conv = Conversation {
                platform: platform.into(),
                channel: channel.into(),
                thread: None,
            };
            for _ in 0..CAP {
                assert!(!cap.admit(&conv, "fill", false).await.unwrap());
            }
            assert!(
                cap.admit(&conv, "held before owner msg", false)
                    .await
                    .unwrap(),
                "{platform}/{channel} should hold once cap is full"
            );
            note_owner_message(platform, channel, None, &ts);
            assert!(
                !cap.admit(&conv, "reply within grace", false).await.unwrap(),
                "{platform}/{channel} reply within grace must bypass hold"
            );
        }
    }

    #[cfg(feature = "hub-slack")]
    mod transport {
        use super::*;
        use crate::chat::slack_web::mock;

        const CHANNEL: &str = "C-RATE-CAP-8";

        fn posts(calls: &mock::Calls) -> Vec<serde_json::Value> {
            calls
                .lock()
                .unwrap()
                .iter()
                .filter(|(method, _)| method == "chat.postMessage")
                .map(|(_, body)| body.clone())
                .collect()
        }

        fn text_of(body: &serde_json::Value) -> &str {
            body["text"].as_str().unwrap_or_default()
        }

        #[tokio::test]
        async fn forty_posts_in_a_minute_send_twelve_then_one_collapse_line_after_the_window() {
            let pool = crate::storage::memory().await.unwrap();
            let clock = Arc::new(Mutex::new(at(0)));
            let cap = Arc::new(RateCap {
                pool: pool.clone(),
                clock: Clock::Manual(clock.clone()),
            });
            let (base, calls) = mock::serve("B1").await;
            let flushed = crate::chat::slack::with_test_api(
                base,
                "xoxb-test".into(),
                TEST_CAP.scope(cap.clone(), async {
                    let post = |text: String| {
                        crate::chat::slack::call_method(
                            "chat.postMessage",
                            serde_json::json!({"channel": CHANNEL, "text": text}),
                        )
                    };
                    for i in 0..40 {
                        *clock.lock().unwrap() = at(i * 3 / 2);
                        assert!(post(format!("cron line {i}\n인증번호 483920 detail")).await.unwrap());
                        if i == 20 {
                            assert!(crate::chat::slack::call_method("chat.postMessage", serde_json::json!({
                                "channel": CHANNEL, "text": "Approval needed: deploy",
                                "blocks": [{"type": "section", "text": {"type": "mrkdwn", "text": "Approve deploy?"}}],
                            })).await.unwrap());
                            assert!(keep(post("holding line under flood".into())).await.unwrap());
                            crate::chat::slack::call_method("chat.update", serde_json::json!({
                                "channel": CHANNEL, "ts": "1800000000.000001", "text": "edited under flood",
                            })).await.unwrap();
                        }
                    }
                    note_owner_message("slack", CHANNEL, None, "1800000060.000200");
                    assert!(post("reply to the owner within 60 s".into()).await.unwrap());
                    *clock.lock().unwrap() = at(5 * 60);
                    assert_eq!(cap.flush_due(post_collapse).await.unwrap(), 0, "the window is still full");
                    *clock.lock().unwrap() = at(11 * 60);
                    let flushed = cap.flush_due(post_collapse).await.unwrap();
                    assert_eq!(cap.flush_due(post_collapse).await.unwrap(), 0, "held posts collapse once");
                    flushed
                }),
            )
            .await;
            assert_eq!(flushed, 1);
            let posts = posts(&calls);
            for body in &posts {
                eprintln!("posted: {}", text_of(body).replace('\n', " | "));
            }
            let plain: Vec<&str> = posts
                .iter()
                .map(text_of)
                .filter(|text| text.starts_with("cron line"))
                .collect();
            assert_eq!(plain.len(), 12, "{plain:?}");
            assert!(
                posts.iter().any(|body| body.get("blocks").is_some()),
                "the approval card was sent"
            );
            assert!(posts
                .iter()
                .any(|body| text_of(body) == "holding line under flood"));
            assert!(posts
                .iter()
                .any(|body| text_of(body) == "reply to the owner within 60 s"));
            assert!(calls
                .lock()
                .unwrap()
                .iter()
                .any(|(method, _)| method == "chat.update"));
            let collapse = text_of(posts.last().unwrap());
            assert!(collapse.starts_with("28개 메시지를 묶었어요"), "{collapse}");
            assert!(collapse.contains("- cron line 12"), "{collapse}");
            assert!(collapse.contains("- cron line 16"), "{collapse}");
            assert!(!collapse.contains("cron line 17"), "{collapse}");
            assert!(!collapse.contains("483920"), "{collapse}");
            assert_eq!(posts.len(), 12 + 1 + 1 + 1 + 1);
            let (held, unflushed, raw): (i64, i64, i64) = sqlx::query_as(
                "SELECT COUNT(*), SUM(flushed_at IS NULL), SUM(text LIKE '%483920%') FROM outbound_overflow",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(
                (held, unflushed, raw),
                (28, 0, 0),
                "held rows are stored redacted and flushed"
            );
        }

        #[tokio::test]
        async fn an_owner_answer_after_the_grace_posts_under_a_flood() {
            use crate::chat::slack::deliver_omo_chunks;
            const OWNER_CHANNEL: &str = "C-RATE-CAP-8-OWNER";
            let pool = crate::storage::memory().await.unwrap();
            let clock = Arc::new(Mutex::new(at(0)));
            let cap = Arc::new(RateCap {
                pool: pool.clone(),
                clock: Clock::Manual(clock.clone()),
            });
            let (base, calls) = mock::serve("B1").await;
            let (answer, held) = crate::chat::slack::with_test_api(
                base,
                "xoxb-test".into(),
                TEST_CAP.scope(cap.clone(), async {
                    note_owner_message("slack", OWNER_CHANNEL, None, "1800000000.000100");
                    for i in 0..12 {
                        *clock.lock().unwrap() = at(i);
                        crate::chat::slack::call_method(
                            "chat.postMessage",
                            serde_json::json!({"channel": OWNER_CHANNEL, "text": format!("cron {i}")}),
                        )
                        .await
                        .unwrap();
                    }
                    *clock.lock().unwrap() = at(61);
                    let held = deliver_omo_chunks(OWNER_CHANNEL, None, "cron 12").await.unwrap();
                    let answer = crate::chat::slack::deliver_omo(
                        OWNER_CHANNEL,
                        None,
                        "continuation answer 61 s later",
                    )
                    .await
                    .unwrap();
                    (answer, held)
                }),
            )
            .await;
            assert!(!held, "a held chunk is not reported as delivered");
            assert!(answer);
            let posts = posts(&calls);
            assert!(posts
                .iter()
                .any(|body| text_of(body) == "continuation answer 61 s later"));
            assert!(!posts.iter().any(|body| text_of(body) == "cron 12"));
            assert_eq!(posts.len(), 13);
            let counted: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM outbound_sent")
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(
                counted, 13,
                "the sent counts live in the store and survive a restart"
            );
            let restarted = RateCap {
                pool,
                clock: Clock::Manual(clock.clone()),
            };
            let conversation = Conversation {
                platform: "slack".into(),
                channel: OWNER_CHANNEL.into(),
                thread: None,
            };
            assert!(!restarted.has_room(&conversation, at(61)).await.unwrap());
        }
    }
}
