//! Shared inbound channel pipeline built on top of [`super::adapter::ChannelAdapter`].
//!
//! Enforces:
//! - **Parse-Before-Dedupe**: raw frames are parsed first; the `BotSlot` dedupe LRU is consulted
//!   and updated only after `parse_inbound` returns `Some(message)`.
//! - **Opt-in Debounce**: `FERRYX_HUB_DEBOUNCE_MS` defaults to `0` (disabled) so live turn
//!   latency never regresses.
//! - **Longest-Prefix `@botname` Resolution**: Unicode-safe case-insensitive matching sorted
//!   descending by character count with word-boundary checks.
//! - **Burn-on-Sight Pairing Code Guard**: invalidates unconsumed pairing codes leaked in
//!   public channels immediately and throttles the warning hint to 1/min per
//!   `(platform, sender, thread)` in a `BotSlot`.
//! - **Channel Turn Deadline Buffer**: leaves 25s of headroom (minimum 5s) before hard timeouts.
//! - **External-First Disconnect**: calls `adapter.disconnect_external` before deleting local
//!   `supervisor_channel_bindings` rows (ignoring 404).

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use sqlx::SqlitePool;

use super::adapter::{is_external_not_found, ChannelAdapter, InboundMessage};
use crate::error::{HubError, Result};
use crate::harness::DEFAULT_TURN_TIMEOUT;
use crate::running_bot::BotSlot;
use crate::storage::WriteTx;
use crate::supervisor_chat::ops::{self, ChatCaller, ChatOp};
use crate::supervisor_chat::{SendTurnInput, SendTurnResult};
use crate::sync::MemoryStore;

/// Environment variable enabling opt-in inbound burst debouncing in milliseconds (`0` = off).
pub const DEBOUNCE_MS_ENV: &str = "FERRYX_HUB_DEBOUNCE_MS";

/// Headroom subtracted from a hard channel timeout so the supervisor can settle gracefully.
pub const CHANNEL_TURN_DEADLINE_BUFFER: Duration = Duration::from_secs(25);
/// Floor enforced on [`channel_turn_deadline`].
pub const CHANNEL_TURN_DEADLINE_MIN: Duration = Duration::from_secs(5);

const DEDUPE_CAPACITY: usize = 2_048;
const BURN_HINT_THROTTLE: Duration = Duration::from_secs(60);
const BURN_HINT_MESSAGE: &str = "That pairing code was invalidated because it was posted in a public channel. Please generate a new pairing code and send it in a direct message.";

#[derive(Debug, Default)]
struct DedupeCache {
    order: VecDeque<String>,
    seen: HashSet<String>,
}

impl DedupeCache {
    fn check_and_insert(&mut self, key: String) -> bool {
        if self.seen.contains(&key) {
            return false;
        }
        if self.order.len() >= DEDUPE_CAPACITY {
            if let Some(evicted) = self.order.pop_front() {
                self.seen.remove(&evicted);
            }
        }
        self.seen.insert(key.clone());
        self.order.push_back(key);
        true
    }

    #[cfg(test)]
    fn contains(&self, key: &str) -> bool {
        self.seen.contains(key)
    }
}

type BurnHintKey = (String, String, Option<String>);

static INBOUND_DEDUPE: BotSlot<DedupeCache> = BotSlot::new();
static BURN_HINT_THROTTLE_MAP: BotSlot<HashMap<BurnHintKey, Instant>> = BotSlot::new();

/// Reads `FERRYX_HUB_DEBOUNCE_MS` through `crate::hub_env::var`; defaults to `0` (disabled).
pub fn debounce_window_ms() -> u64 {
    debounce_window_ms_from(crate::hub_env::var(DEBOUNCE_MS_ENV).ok().as_deref())
}

pub fn debounce_window_ms_from(raw: Option<&str>) -> u64 {
    raw.and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

/// Computes the soft channel turn deadline from a hard timeout (`hard - 25s`, clamped to >= 5s).
pub fn channel_turn_deadline(hard_timeout: Duration) -> Duration {
    hard_timeout
        .saturating_sub(CHANNEL_TURN_DEADLINE_BUFFER)
        .max(CHANNEL_TURN_DEADLINE_MIN)
}

/// Resolves a leading `@<botname>` mention using longest-prefix matching.
///
/// Candidate names are sorted descending by character length so `"sous chef"` wins over `"sous"`.
/// Matching is case-insensitive and uses Unicode-safe char-boundary slicing (never slicing the
/// input with byte offsets computed from a lowercased copy), requiring a non-alphanumeric /
/// non-underscore boundary after the bot name.
pub fn resolve_target_bot<'a>(text: &str, bot_names: &'a [String]) -> Option<(&'a str, String)> {
    let trimmed = text.trim_start();
    let after_at = trimmed.strip_prefix('@')?;

    let mut candidates: Vec<&'a str> = bot_names
        .iter()
        .map(String::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .collect();
    candidates.sort_by(|left, right| {
        right
            .chars()
            .count()
            .cmp(&left.chars().count())
            .then_with(|| left.cmp(right))
    });

    for candidate in candidates {
        if let Some(end_byte) = match_prefix_case_insensitive(after_at, candidate) {
            let rest = &after_at[end_byte..];
            if let Some(next) = rest.chars().next() {
                if next.is_alphanumeric() || next == '_' {
                    continue;
                }
            }
            let cleaned = strip_mention_separator(rest);
            return Some((candidate, cleaned.to_owned()));
        }
    }
    None
}

fn match_prefix_case_insensitive(haystack: &str, needle: &str) -> Option<usize> {
    let mut hay_chars = haystack.char_indices();
    let mut end_byte = 0_usize;
    for needle_ch in needle.chars() {
        let (byte_idx, hay_ch) = hay_chars.next()?;
        if !hay_ch.to_lowercase().eq(needle_ch.to_lowercase()) {
            return None;
        }
        end_byte = byte_idx + hay_ch.len_utf8();
    }
    Some(end_byte)
}

fn strip_mention_separator(rest: &str) -> &str {
    let stripped = match rest.chars().next() {
        Some(':' | ',') => {
            let after_punct = &rest[1..];
            if after_punct.is_empty() || after_punct.starts_with(char::is_whitespace) {
                after_punct
            } else {
                rest
            }
        }
        _ => rest,
    };
    stripped.trim_start()
}

struct BurnOutcome {
    burned: usize,
    hint: Option<String>,
}

/// Immediately invalidates any unconsumed pairing code leaked in a public channel message.
///
/// Returns an owner-facing hint message throttled to at most once per 60 seconds per
/// `(platform, sender, thread)` in a [`BotSlot`]. Private/DM messages (`!is_public_channel`)
/// are never burned.
pub async fn check_burn_on_sight(
    pool: &SqlitePool,
    platform: &str,
    channel: &str,
    sender: &str,
    thread: Option<&str>,
    text: &str,
    is_public_channel: bool,
) -> Result<Option<String>> {
    Ok(check_burn_on_sight_at(
        pool,
        platform,
        channel,
        sender,
        thread,
        text,
        is_public_channel,
        Instant::now(),
    )
    .await?
    .hint)
}

#[allow(clippy::too_many_arguments)]
async fn check_burn_on_sight_at(
    pool: &SqlitePool,
    platform: &str,
    channel: &str,
    sender: &str,
    thread: Option<&str>,
    text: &str,
    is_public_channel: bool,
    now: Instant,
) -> Result<BurnOutcome> {
    if !is_public_channel || text.trim().is_empty() {
        return Ok(BurnOutcome {
            burned: 0,
            hint: None,
        });
    }
    let active_codes: Vec<(String, String)> =
        sqlx::query_as("SELECT code, expires_at FROM pairing_codes WHERE consumed_at IS NULL")
            .fetch_all(pool)
            .await?;
    if active_codes.is_empty() {
        return Ok(BurnOutcome {
            burned: 0,
            hint: None,
        });
    }

    let utc_now = chrono::Utc::now();
    let matched: Vec<String> = active_codes
        .into_iter()
        .filter(|(code, expires_at)| {
            let not_expired = chrono::DateTime::parse_from_rfc3339(expires_at)
                .ok()
                .is_none_or(|at| at.with_timezone(&chrono::Utc) > utc_now);
            not_expired && contains_bounded_code(text, code)
        })
        .map(|(code, _)| code)
        .collect();

    if matched.is_empty() {
        return Ok(BurnOutcome {
            burned: 0,
            hint: None,
        });
    }

    let mut tx = pool.begin_write().await?;
    let mut burned = 0_usize;
    for code in &matched {
        let deleted =
            sqlx::query("DELETE FROM pairing_codes WHERE code = ? AND consumed_at IS NULL")
                .bind(code)
                .execute(&mut *tx)
                .await?;
        burned += usize::try_from(deleted.rows_affected()).unwrap_or(0);
    }
    tx.commit().await?;

    if burned == 0 {
        return Ok(BurnOutcome {
            burned: 0,
            hint: None,
        });
    }

    tracing::warn!(
        platform,
        channel,
        sender,
        burned,
        "burned unconsumed pairing code leaked in public channel"
    );

    let key = (
        platform.to_owned(),
        sender.to_owned(),
        thread.map(str::to_owned),
    );
    let emit_hint = BURN_HINT_THROTTLE_MAP.with(|entries| {
        entries.retain(|_, last| now.saturating_duration_since(*last) < BURN_HINT_THROTTLE);
        if entries
            .get(&key)
            .is_some_and(|last| now.saturating_duration_since(*last) < BURN_HINT_THROTTLE)
        {
            false
        } else {
            entries.insert(key, now);
            true
        }
    });

    Ok(BurnOutcome {
        burned,
        hint: emit_hint.then(|| BURN_HINT_MESSAGE.to_owned()),
    })
}

fn contains_bounded_code(text: &str, code: &str) -> bool {
    if code.is_empty() {
        return false;
    }
    for (start, _) in text.match_indices(code) {
        let end = start + code.len();
        let before_ok = text[..start]
            .chars()
            .next_back()
            .is_none_or(|ch| !ch.is_alphanumeric());
        let after_ok = text[end..]
            .chars()
            .next()
            .is_none_or(|ch| !ch.is_alphanumeric());
        if before_ok && after_ok {
            return true;
        }
    }
    false
}

/// External-First channel binding disconnect: tears down the external channel state via
/// `adapter.disconnect_external` first (ignoring 404 / not-found errors) before removing the
/// local `supervisor_channel_bindings` row. Any non-404 external error aborts before local DB
/// mutation.
pub async fn disconnect_channel_binding(
    adapter: &dyn ChannelAdapter,
    pool: &SqlitePool,
    binding_id: &str,
) -> Result<bool> {
    match adapter.disconnect_external(binding_id).await {
        Ok(()) => {}
        Err(error) if is_external_not_found(&error) => {
            tracing::info!(
                channel = adapter.channel_id(),
                binding_id,
                %error,
                "external channel resource already absent (404); cleaning up local binding"
            );
        }
        Err(error) => return Err(error),
    }

    let mut tx = pool.begin_write().await?;
    sqlx::query(
        "UPDATE supervisor_requests SET channel_binding_id = NULL WHERE channel_binding_id = ?",
    )
    .bind(binding_id)
    .execute(&mut *tx)
    .await?;
    let deleted = sqlx::query("DELETE FROM supervisor_channel_bindings WHERE binding_id = ?")
        .bind(binding_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(deleted.rows_affected() > 0)
}

/// Result of running one raw transport frame through [`InboundPipeline::ingest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PipelineOutcome {
    /// Raw payload was ignored by `adapter.parse_inbound` (never inserted into dedupe).
    Ignored,
    /// Parsed message matched an already-seen dedupe key.
    Duplicate { key: String },
    /// Public-channel message leaked an unconsumed pairing code which was immediately burned.
    BurnedPairingCode { burned: usize, hint_sent: bool },
    /// Message passed parse, dedupe, burn-on-sight, and bot targeting checks.
    Accepted {
        message: InboundMessage,
        target_bot: Option<String>,
        text: String,
        deadline: Duration,
    },
}

/// Unified channel inbound pipeline combining Parse-Before-Dedupe, opt-in debounce, longest-prefix
/// `@botname` routing, Burn-on-Sight pairing code invalidation, deadline buffering, and turn
/// dispatch through `supervisor_chat::ops::run_op`.
#[derive(Debug, Clone)]
pub struct InboundPipeline {
    pool: SqlitePool,
    memory: MemoryStore,
    bot_names: Vec<String>,
    debounce_ms: Option<u64>,
    hard_timeout: Duration,
}

impl InboundPipeline {
    pub fn new(pool: SqlitePool, memory: MemoryStore) -> Self {
        Self {
            pool,
            memory,
            bot_names: Vec::new(),
            debounce_ms: None,
            hard_timeout: DEFAULT_TURN_TIMEOUT,
        }
    }

    pub fn with_bot_names(mut self, bot_names: Vec<String>) -> Self {
        self.bot_names = bot_names;
        self
    }

    pub fn with_debounce_ms(mut self, debounce_ms: u64) -> Self {
        self.debounce_ms = Some(debounce_ms);
        self
    }

    pub fn with_hard_timeout(mut self, hard_timeout: Duration) -> Self {
        self.hard_timeout = hard_timeout;
        self
    }

    /// Active debounce delay in milliseconds (`0` by default = disabled).
    pub fn effective_debounce_ms(&self) -> u64 {
        self.debounce_ms.unwrap_or_else(debounce_window_ms)
    }

    /// Soft turn deadline derived from `hard_timeout`.
    pub fn turn_deadline(&self) -> Duration {
        channel_turn_deadline(self.hard_timeout)
    }

    /// Runs Parse-Before-Dedupe, Burn-on-Sight, longest-prefix `@botname` resolution, and opt-in
    /// debounce on one raw transport payload.
    pub async fn ingest(
        &self,
        adapter: &dyn ChannelAdapter,
        raw: &Value,
    ) -> Result<PipelineOutcome> {
        // 1. Parse-Before-Dedupe: never touch the dedupe LRU before parsing succeeds.
        let Some(message) = adapter.parse_inbound(raw).await? else {
            return Ok(PipelineOutcome::Ignored);
        };

        // 2. Dedupe after parse using BotSlot LRU.
        if let Some(key) = message.dedupe_key() {
            let fresh = INBOUND_DEDUPE.with(|cache| cache.check_and_insert(key.clone()));
            if !fresh {
                return Ok(PipelineOutcome::Duplicate { key });
            }
        }

        // 3. Burn-on-Sight pairing code guard.
        let burn = check_burn_on_sight_at(
            &self.pool,
            &message.platform,
            &message.channel_id,
            &message.sender_id,
            message.thread_id.as_deref(),
            &message.text,
            message.is_public_channel,
            Instant::now(),
        )
        .await?;
        if burn.burned > 0 {
            let mut hint_sent = false;
            if let Some(hint) = burn.hint {
                let redacted = crate::outbound_redact::redact(&hint);
                adapter.send_text(&message.reply_target(), &redacted).await?;
                hint_sent = true;
            }
            return Ok(PipelineOutcome::BurnedPairingCode {
                burned: burn.burned,
                hint_sent,
            });
        }

        // 4. Opt-in debounce (default 0 = no delay).
        let debounce_ms = self.effective_debounce_ms();
        if debounce_ms > 0 {
            tokio::time::sleep(Duration::from_millis(debounce_ms)).await;
        }

        // 5. Longest-prefix `@botname` resolution.
        let (target_bot, text) = match resolve_target_bot(&message.text, &self.bot_names) {
            Some((bot, remainder)) => (Some(bot.to_owned()), remainder),
            None => (None, message.text.clone()),
        };

        Ok(PipelineOutcome::Accepted {
            message,
            target_bot,
            text,
            deadline: self.turn_deadline(),
        })
    }

    /// Dispatches an accepted message as a `SendTurn` op with `channel_turn_deadline`, redacts
    /// the reply, and delivers it via `adapter.send_text`.
    pub async fn dispatch_turn(
        &self,
        adapter: &dyn ChannelAdapter,
        thread_id: &str,
        message: &InboundMessage,
        text: &str,
        caller: ChatCaller,
    ) -> Result<SendTurnResult> {
        let target = message.reply_target();
        if let Some(ts) = message.timestamp.as_deref() {
            crate::outbound_rate::note_owner_message(
                &message.platform,
                &message.channel_id,
                message.thread_id.as_deref(),
                ts,
            );
        }
        let _ = adapter.send_typing(&target).await;

        let deadline = self.turn_deadline();
        let input: SendTurnInput = serde_json::from_value(json!({
            "prompt": text,
            "requestId": message.dedupe_key(),
            "timeoutSecs": deadline.as_secs(),
            "recallMemories": true,
        }))
        .map_err(|error| HubError::message(format!("build sendTurn input: {error}")))?;

        let value = tokio::time::timeout(
            deadline,
            ops::run_op(
                &self.pool,
                &self.memory,
                ChatOp::SendTurn {
                    thread_id: thread_id.to_owned(),
                    input,
                },
                caller,
            ),
        )
        .await
        .map_err(|_| HubError::message("channel turn soft deadline elapsed"))?
        .map_err(|failure| HubError::message(format!("{}: {}", failure.code, failure.message)))?;

        let result: SendTurnResult = serde_json::from_value(value)
            .map_err(|error| HubError::message(format!("decode sendTurn result: {error}")))?;

        if let Some(reply) = result
            .assistant_turn
            .as_ref()
            .map(|turn| turn.content.trim())
            .filter(|reply| !reply.is_empty())
        {
            let redacted = crate::outbound_redact::redact(reply);
            adapter.send_text(&target, &redacted).await?;
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use serde_json::json;

    use super::*;
    use crate::chat::adapter::OutboundTarget;

    #[derive(Clone, Default)]
    struct MockAdapter {
        sent: Arc<Mutex<Vec<(OutboundTarget, String)>>>,
        disconnected: Arc<Mutex<Vec<String>>>,
        disconnect_error: Arc<Mutex<Option<String>>>,
    }

    #[async_trait]
    impl ChannelAdapter for MockAdapter {
        fn channel_id(&self) -> &'static str {
            "mock"
        }

        async fn parse_inbound(&self, raw: &Value) -> Result<Option<InboundMessage>> {
            if raw.get("ignore").and_then(Value::as_bool) == Some(true) {
                return Ok(None);
            }
            if raw.get("malformed").and_then(Value::as_bool) == Some(true) {
                return Err(HubError::message("malformed payload"));
            }
            Ok(Some(InboundMessage {
                platform: raw
                    .get("platform")
                    .and_then(Value::as_str)
                    .unwrap_or("mock")
                    .to_owned(),
                channel_id: raw
                    .get("channel")
                    .and_then(Value::as_str)
                    .unwrap_or("C1")
                    .to_owned(),
                thread_id: raw
                    .get("thread")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                sender_id: raw
                    .get("sender")
                    .and_then(Value::as_str)
                    .unwrap_or("U1")
                    .to_owned(),
                message_id: raw.get("id").and_then(Value::as_str).map(str::to_owned),
                text: raw
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                is_public_channel: raw
                    .get("public")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                timestamp: raw.get("ts").and_then(Value::as_str).map(str::to_owned),
            }))
        }

        async fn send_text(&self, target: &OutboundTarget, text: &str) -> Result<()> {
            self.sent
                .lock()
                .unwrap()
                .push((target.clone(), text.to_owned()));
            Ok(())
        }

        async fn send_typing(&self, _target: &OutboundTarget) -> Result<()> {
            Ok(())
        }

        async fn disconnect_external(&self, binding_id: &str) -> Result<()> {
            self.disconnected
                .lock()
                .unwrap()
                .push(binding_id.to_owned());
            if let Some(err) = self.disconnect_error.lock().unwrap().as_ref() {
                return Err(HubError::message(err.clone()));
            }
            Ok(())
        }
    }

    #[test]
    fn longest_prefix_bot_resolver_handles_unicode_case_and_word_boundaries() {
        let bots = vec![
            "sous".to_owned(),
            "sous chef".to_owned(),
            "카페".to_owned(),
            "카페 매니저".to_owned(),
            "İSTANBUL".to_owned(),
        ];

        // Longest prefix wins (`@sous chef` beats `@sous`).
        assert_eq!(
            resolve_target_bot("  @Sous Chef check the stove", &bots),
            Some(("sous chef", "check the stove".to_owned()))
        );
        assert_eq!(
            resolve_target_bot("@sous chef: check the stove", &bots),
            Some(("sous chef", "check the stove".to_owned()))
        );
        assert_eq!(
            resolve_target_bot("@sous check the stove", &bots),
            Some(("sous", "check the stove".to_owned()))
        );
        // Word boundary prevents partial identifier matches.
        assert_eq!(resolve_target_bot("@souschef check the stove", &bots), None);
        assert_eq!(resolve_target_bot("@sous_2 check", &bots), None);

        // Multi-byte Unicode (Korean) longest-prefix and char-boundary slicing.
        assert_eq!(
            resolve_target_bot("@카페 매니저 오늘 일정 알려줘", &bots),
            Some(("카페 매니저", "오늘 일정 알려줘".to_owned()))
        );
        assert_eq!(
            resolve_target_bot("@카페, 메뉴 보여줘", &bots),
            Some(("카페", "메뉴 보여줘".to_owned()))
        );
        assert_eq!(resolve_target_bot("@카페라떼 주문", &bots), None);

        // Case-expanding Unicode character ('İ') never panics on char-boundary slicing.
        assert_eq!(
            resolve_target_bot("@İSTANBUL status", &bots),
            Some(("İSTANBUL", "status".to_owned()))
        );
    }

    #[tokio::test]
    async fn burn_on_sight_invalidates_public_codes_and_throttles_hints() {
        let pool = crate::storage::memory().await.unwrap();
        let sender = format!("sender-{}", uuid::Uuid::new_v4());
        let thread = Some("thr-burn-1");

        crate::chat::discord::issue_pairing(&pool, "discord", "u-dm", "111222")
            .await
            .unwrap();
        crate::chat::discord::issue_pairing(&pool, "discord", "u-pub-1", "333444")
            .await
            .unwrap();
        crate::chat::discord::issue_pairing(&pool, "discord", "u-pub-2", "555666")
            .await
            .unwrap();
        crate::chat::discord::issue_pairing(&pool, "discord", "u-pub-3", "777888")
            .await
            .unwrap();

        // Private/DM message must NOT burn the code.
        let dm_hint = check_burn_on_sight(
            &pool,
            "discord",
            "DM-1",
            &sender,
            None,
            "my code is 111222",
            false,
        )
        .await
        .unwrap();
        assert!(dm_hint.is_none());
        assert_eq!(
            crate::chat::discord::consume_pairing(&pool, "111222")
                .await
                .unwrap()
                .as_deref(),
            Some("u-dm")
        );

        // First public leak burns the code AND returns a hint.
        let t0 = Instant::now();
        let first = check_burn_on_sight_at(
            &pool,
            "discord",
            "C-PUB",
            &sender,
            thread,
            "pairing code: 333444!",
            true,
            t0,
        )
        .await
        .unwrap();
        assert_eq!(first.burned, 1);
        assert!(first.hint.is_some());
        assert!(crate::chat::discord::consume_pairing(&pool, "333444")
            .await
            .unwrap()
            .is_none());

        // Second leak within 60s STILL burns the code, but suppresses the hint.
        let second = check_burn_on_sight_at(
            &pool,
            "discord",
            "C-PUB",
            &sender,
            thread,
            "oops another 555666",
            true,
            t0 + Duration::from_secs(15),
        )
        .await
        .unwrap();
        assert_eq!(second.burned, 1);
        assert!(second.hint.is_none(), "hint must be throttled within 60s");
        assert!(crate::chat::discord::consume_pairing(&pool, "555666")
            .await
            .unwrap()
            .is_none());

        // After 60s, the hint is emitted again.
        let third = check_burn_on_sight_at(
            &pool,
            "discord",
            "C-PUB",
            &sender,
            thread,
            "leaked 777888",
            true,
            t0 + Duration::from_secs(61),
        )
        .await
        .unwrap();
        assert_eq!(third.burned, 1);
        assert!(third.hint.is_some());
    }

    #[tokio::test]
    async fn parse_before_dedupe_does_not_poison_cache_on_ignored_or_failed_frames() {
        let pool = crate::storage::memory().await.unwrap();
        let memory = MemoryStore::in_memory().await.unwrap();
        let adapter = MockAdapter::default();
        let pipeline = InboundPipeline::new(pool, memory).with_bot_names(vec!["sous chef".into()]);
        assert_eq!(
            debounce_window_ms_from(None),
            0,
            "debounce defaults to disabled"
        );
        assert_eq!(debounce_window_ms_from(Some("250")), 250);

        let msg_id = format!("msg-{}", uuid::Uuid::new_v4());
        let expected_key = format!("mock:C1:{msg_id}");

        // Ignored frame with same id must NOT enter dedupe cache.
        let ignored = pipeline
            .ingest(&adapter, &json!({"id": msg_id, "ignore": true}))
            .await
            .unwrap();
        assert_eq!(ignored, PipelineOutcome::Ignored);
        assert!(INBOUND_DEDUPE.with(|cache| !cache.contains(&expected_key)));

        // Malformed frame error must NOT enter dedupe cache.
        assert!(pipeline
            .ingest(&adapter, &json!({"id": msg_id, "malformed": true}))
            .await
            .is_err());
        assert!(INBOUND_DEDUPE.with(|cache| !cache.contains(&expected_key)));

        // Valid frame is parsed, deduped, and accepted.
        let accepted = pipeline
            .ingest(
                &adapter,
                &json!({"id": msg_id, "text": "@sous chef hello world"}),
            )
            .await
            .unwrap();
        match accepted {
            PipelineOutcome::Accepted {
                target_bot, text, ..
            } => {
                assert_eq!(target_bot.as_deref(), Some("sous chef"));
                assert_eq!(text, "hello world");
            }
            other => panic!("expected Accepted, got {other:?}"),
        }

        // Replay of the same valid frame is deduplicated.
        let duplicate = pipeline
            .ingest(
                &adapter,
                &json!({"id": msg_id, "text": "@sous chef hello world"}),
            )
            .await
            .unwrap();
        assert_eq!(
            duplicate,
            PipelineOutcome::Duplicate { key: expected_key }
        );
    }

    #[test]
    fn channel_turn_deadline_applies_25s_buffer_with_5s_floor() {
        assert_eq!(
            channel_turn_deadline(Duration::from_secs(120)),
            Duration::from_secs(95)
        );
        assert_eq!(
            channel_turn_deadline(Duration::from_secs(30)),
            Duration::from_secs(5)
        );
        assert_eq!(
            channel_turn_deadline(Duration::from_secs(20)),
            Duration::from_secs(5)
        );
        assert_eq!(
            channel_turn_deadline(Duration::from_secs(0)),
            Duration::from_secs(5)
        );
    }

    #[tokio::test]
    async fn disconnect_channel_binding_calls_external_first_and_ignores_404() {
        let pool = crate::storage::memory().await.unwrap();
        let now = crate::storage::now_rfc3339();
        let binding_id = "11111111-1111-1111-1111-111111111111";
        let supervisor_id = "22222222-2222-2222-2222-222222222222";

        sqlx::query(
            "INSERT INTO supervisor_identity
                (supervisor_id, owner_principal, created_at)
             VALUES (?, 'owner-1', ?)",
        )
        .bind(supervisor_id)
        .bind(&now)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO supervisor_channel_bindings
                (binding_id, supervisor_id, provider, channel_id, owner_principal, created_at, updated_at)
             VALUES (?, ?, 'discord', 'C-1', 'owner-1', ?, ?)",
        )
        .bind(binding_id)
        .bind(supervisor_id)
        .bind(&now)
        .bind(&now)
        .execute(&pool)
        .await
        .unwrap();

        // Non-404 external error MUST preserve the local binding row.
        let adapter = MockAdapter::default();
        *adapter.disconnect_error.lock().unwrap() = Some("500 upstream down".into());
        assert!(disconnect_channel_binding(&adapter, &pool, binding_id)
            .await
            .is_err());
        let still_there: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM supervisor_channel_bindings WHERE binding_id = ?",
        )
        .bind(binding_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(still_there, 1);

        // 404 external error IS ignored and local binding row is deleted.
        *adapter.disconnect_error.lock().unwrap() = Some("HTTP 404 Not Found".into());
        assert!(disconnect_channel_binding(&adapter, &pool, binding_id)
            .await
            .unwrap());
        let remaining: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM supervisor_channel_bindings WHERE binding_id = ?",
        )
        .bind(binding_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(remaining, 0);
        assert_eq!(
            adapter.disconnected.lock().unwrap().as_slice(),
            &[binding_id.to_owned(), binding_id.to_owned()]
        );
    }
}
