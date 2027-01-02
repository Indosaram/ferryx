//! Discord gateway dispatch parsing. The live connection is compiled only with `hub-discord`.
//! The bot token is the first one set of `DISCORD_BOT_TOKEN` and `DISCORD_TOKEN`, each also by
//! its `_FILE` form or the bot's secrets file ([`crate::chat_gate::names_of`]).
use std::sync::Arc;

use serde_json::Value;
use sqlx::SqlitePool;

use super::adapter::{
    split_text, Abilities, Attachment, Capabilities, ChannelAdapter, ChannelHealth, Delivery,
    DeliveryError, HealthProbe, LengthUnit, ListenContext, Listener, Received, ScopeOwner, Secret,
};
use super::approval::ApprovalClick;
use super::intake::{intake, keep, Incoming, Intake};
use super::reply::PostedMessage;
use super::router::Inbound;
use super::session::SessionKey;
use super::slack::SlackSend;
use crate::agent_control::AgentControl;
use crate::config::{normalize_channel_home, secret_from_env, HubConfig};
use crate::error::{HubError, Result};
use crate::supervisor::scope::ConversationScope;
use crate::supervisor::ChannelProvider;

pub const PLATFORM: &str = "discord";

/// Its keys in the hub config file.
const OWNER_KEY: &str = "ownerDiscordId";
const HOME_KEY: &str = "discordHomeChannel";

/// This messenger as a source of work.
pub const PROVIDER: ChannelProvider = ChannelProvider::messenger(PLATFORM);
pub const INTENT_GUILDS: u64 = 1;
pub const INTENT_GUILD_VOICE_STATES: u64 = 1 << 7;
pub const INTENT_GUILD_MESSAGES: u64 = 1 << 9;
pub const INTENT_DIRECT_MESSAGES: u64 = 1 << 12;
pub const INTENT_MESSAGE_CONTENT: u64 = 1 << 15;
pub const PAIRING_TTL_SECONDS: i64 = 3600;
pub const PAIRING_RATE_LIMIT_SECONDS: i64 = 600;
pub const PAIRING_MAX_ATTEMPTS: i64 = 5;
pub const PAIRING_LOCKOUT_SECONDS: i64 = 900;

const ADAPTER: DiscordAdapter = DiscordAdapter;

#[cfg(feature = "hub-discord")]
const API: &str = "https://discord.com/api/v10";

// The REST base and token a test task talks to instead of Discord.
#[cfg(any(test, feature = "test-support"))]
tokio::task_local! {
    static DISCORD_API_TEST: (String, String);
}

/// Runs `future` with the REST API pointed at a stand-in (base URL, token).
#[cfg(all(any(test, feature = "test-support"), feature = "hub-discord"))]
pub async fn with_test_api<F: std::future::Future>(
    base: String,
    token: String,
    future: F,
) -> F::Output {
    DISCORD_API_TEST.scope((base, token), future).await
}

#[cfg(feature = "hub-discord")]
fn api_base() -> String {
    #[cfg(any(test, feature = "test-support"))]
    if let Ok((base, _)) = DISCORD_API_TEST.try_with(Clone::clone) {
        return base;
    }
    API.to_owned()
}

/// `GUILDS | GUILD_MESSAGES | DIRECT_MESSAGES | MESSAGE_CONTENT`, plus voice when asked.

pub fn gateway_intents(voice_receive: bool) -> u64 {
    let base =
        INTENT_GUILDS | INTENT_GUILD_MESSAGES | INTENT_DIRECT_MESSAGES | INTENT_MESSAGE_CONTENT;
    if voice_receive {
        base | INTENT_GUILD_VOICE_STATES
    } else {
        base
    }
}

pub fn voice_receive_from_env() -> bool {
    matches!(
        crate::hub_env::var("DISCORD_VOICE_RECEIVE")
            .ok()
            .map(|value| value.trim().to_ascii_lowercase())
            .as_deref(),
        Some("1" | "true" | "yes" | "on")
    )
}

pub fn heartbeat_millis(frame: &serde_json::Value) -> Option<u64> {
    if frame.get("op").and_then(serde_json::Value::as_i64) != Some(10) {
        return None;
    }
    frame
        .pointer("/d/heartbeat_interval")
        .and_then(serde_json::Value::as_u64)
}

pub fn heartbeat_frame(seq: Option<i64>) -> serde_json::Value {
    serde_json::json!({"op": 1, "d": seq})
}

pub fn identify_body(token: &str, intents: u64) -> serde_json::Value {
    serde_json::json!({
        "op": 2,
        "d": {
            "token": token,
            "intents": intents,
            "properties": {"os": "linux", "browser": "ferryx-hub", "device": "ferryx-hub"}
        }
    })
}

/// 2s, doubling, capped at 60s. Attempt 0 waits 2s.
pub fn reconnect_backoff(attempt: u32) -> std::time::Duration {
    let shift = attempt.min(5);
    std::time::Duration::from_secs((2u64 << shift).min(60))
}

/// Discord's channel message limit: 5 posts per 5 seconds.
pub struct ChannelRate {
    limit: usize,
    window: std::time::Duration,
    hits: std::collections::HashMap<String, std::collections::VecDeque<std::time::Instant>>,
}

impl ChannelRate {
    pub fn discord_messages() -> Self {
        Self {
            limit: 5,
            window: std::time::Duration::from_secs(5),
            hits: std::collections::HashMap::new(),
        }
    }

    pub fn reserve(&mut self, key: &str, now: std::time::Instant) -> std::time::Duration {
        let hits = self.hits.entry(key.to_owned()).or_default();
        let mut at = now;
        loop {
            let in_window = hits
                .iter()
                .filter(|hit| **hit <= at && at.saturating_duration_since(**hit) < self.window)
                .count();
            if in_window < self.limit {
                hits.push_back(at);
                return at.saturating_duration_since(now);
            }
            let oldest = hits
                .iter()
                .copied()
                .filter(|hit| *hit <= at)
                .min()
                .unwrap_or(at);
            let next = oldest + self.window;
            at = if next > at { next } else { at + self.window };
        }
    }
}

pub fn should_auto_create_thread(
    auto_thread_enabled: bool,
    is_guild_text: bool,
    is_explicit_mention: bool,
    is_free_channel: bool,
    is_reply: bool,
) -> bool {
    auto_thread_enabled && is_guild_text && is_explicit_mention && !is_free_channel && !is_reply
}

pub fn derive_auto_thread_name(content: &str, bot_user_id: &str) -> String {
    let mention = format!("<@{bot_user_id}>");
    let stripped = content.replace(&mention, " ");
    let collapsed = stripped.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = collapsed.trim();
    if trimmed.is_empty() {
        "Conversation".to_owned()
    } else if trimmed.chars().count() > 80 {
        let capped: String = trimmed.chars().take(77).collect();
        format!("{capped}...")
    } else {
        trimmed.to_owned()
    }
}

pub fn thread_start_body(name: &str) -> serde_json::Value {
    serde_json::json!({"name": name, "auto_archive_duration": 1440})
}

/// Discord runs only when `FERRYX_HUB_DISCORD` is explicitly truthy. A token alone (for
/// example one imported from an old omo plist) never connects the gateway.
pub fn enabled() -> bool {
    enabled_from(crate::hub_env::var("FERRYX_HUB_DISCORD").ok().as_deref())
}

pub fn enabled_from(raw: Option<&str>) -> bool {
    matches!(
        raw.map(|value| value.trim().to_ascii_lowercase())
            .as_deref(),
        Some("1" | "true" | "yes" | "on")
    )
}

/// The token the gateway would use, only when Discord is explicitly enabled.
pub fn active_bot_token() -> Option<String> {
    enabled().then(bot_token).flatten()
}

pub fn bot_token() -> Option<String> {
    #[cfg(any(test, feature = "test-support"))]
    if let Ok((_, token)) = DISCORD_API_TEST.try_with(Clone::clone) {
        return Some(token);
    }
    secret_from_env("DISCORD_BOT_TOKEN")
}

pub fn should_auto_thread(enabled: bool, in_thread: bool) -> bool {
    enabled && !in_thread
}

pub fn auto_thread_name(text: &str) -> String {
    let name: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let name: String = name.chars().take(80).collect();
    if name.is_empty() {
        "thread".into()
    } else {
        name
    }
}

pub fn approval_components(options: &[(&str, &str)]) -> serde_json::Value {
    serde_json::json!({
        "type": 1,
        "components": options.iter().map(|(label, custom_id)| serde_json::json!({
            "type": 2,
            "style": 1,
            "label": label,
            "custom_id": custom_id
        })).collect::<Vec<_>>()
    })
}

pub async fn issue_pairing(
    pool: &sqlx::SqlitePool,
    platform: &str,
    user_id: &str,
    code: &str,
) -> crate::error::Result<()> {
    let now = chrono::Utc::now();
    let locked: Option<String> = sqlx::query_scalar(
        "SELECT locked_until FROM pairing_codes WHERE platform = ? AND user_id = ? AND locked_until IS NOT NULL ORDER BY locked_until DESC LIMIT 1",
    )
    .bind(platform)
    .bind(user_id)
    .fetch_optional(pool)
    .await?;
    if locked
        .is_some_and(|until| chrono::DateTime::parse_from_rfc3339(&until).is_ok_and(|at| at > now))
    {
        return Err(HubError::message("pairing locked"));
    }
    let existing: Option<(String, String)> = sqlx::query_as(
        "SELECT expires_at, created_at FROM pairing_codes
         WHERE platform = ? AND user_id = ? AND consumed_at IS NULL
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(platform)
    .bind(user_id)
    .fetch_optional(pool)
    .await?;
    if let Some((expires_at, created_at)) = existing {
        let expires = chrono::DateTime::parse_from_rfc3339(&expires_at).ok();
        let created = chrono::DateTime::parse_from_rfc3339(&created_at).ok();
        let still_valid = expires.is_some_and(|at| at > now);
        let recent = created.is_some_and(|at| {
            now.signed_duration_since(at.with_timezone(&chrono::Utc))
                < chrono::TimeDelta::seconds(PAIRING_RATE_LIMIT_SECONDS)
        });
        if still_valid && recent {
            return Ok(());
        }
    }
    let expires = (now + chrono::TimeDelta::seconds(PAIRING_TTL_SECONDS)).to_rfc3339();
    sqlx::query(
        "INSERT OR REPLACE INTO pairing_codes(code, platform, user_id, created_at, expires_at) VALUES(?,?,?,?,?)",
    )
    .bind(code)
    .bind(platform)
    .bind(user_id)
    .bind(now.to_rfc3339())
    .bind(expires)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn consume_pairing(
    pool: &sqlx::SqlitePool,
    code: &str,
) -> crate::error::Result<Option<String>> {
    let row: Option<(String, String, i64, Option<String>)> = sqlx::query_as(
        "SELECT user_id, expires_at, attempts, locked_until FROM pairing_codes WHERE code = ? AND consumed_at IS NULL",
    )
    .bind(code)
    .fetch_optional(pool)
    .await?;
    let Some((user, expires_at, _attempts, locked_until)) = row else {
        return Ok(None);
    };
    let now = chrono::Utc::now();
    if locked_until
        .as_deref()
        .is_some_and(|until| chrono::DateTime::parse_from_rfc3339(until).is_ok_and(|at| at > now))
    {
        return Ok(None);
    }
    let expires = chrono::DateTime::parse_from_rfc3339(&expires_at).ok();
    if expires.is_none_or(|at| at <= now) {
        return Ok(None);
    }
    sqlx::query("UPDATE pairing_codes SET consumed_at = ? WHERE code = ?")
        .bind(crate::storage::now_rfc3339())
        .bind(code)
        .execute(pool)
        .await?;
    Ok(Some(user))
}

/// Counts one failed guess against this code only. An unknown code does not burn another row.
/// Five failures lock the code for 900 seconds.
pub async fn note_pairing_failure(pool: &sqlx::SqlitePool, code: &str) -> crate::error::Result<()> {
    let row: Option<(i64,)> =
        sqlx::query_as("SELECT attempts FROM pairing_codes WHERE code = ? AND consumed_at IS NULL")
            .bind(code)
            .fetch_optional(pool)
            .await?;
    let Some((attempts,)) = row else {
        return Ok(());
    };
    let attempts = attempts.saturating_add(1);
    let locked_until = (attempts >= PAIRING_MAX_ATTEMPTS).then(|| {
        (chrono::Utc::now() + chrono::TimeDelta::seconds(PAIRING_LOCKOUT_SECONDS)).to_rfc3339()
    });
    sqlx::query("UPDATE pairing_codes SET attempts = ?, locked_until = COALESCE(?, locked_until) WHERE code = ?")
        .bind(attempts)
        .bind(locked_until)
        .bind(code)
        .execute(pool)
        .await?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq)]
pub enum DiscordDispatch {
    Inbound(Inbound),
    Approval(ApprovalClick),
    Command { name: String, data: Value },
    Ignore,
}

pub fn handle_dispatch(frame: &Value) -> Result<DiscordDispatch> {
    if frame.get("op").and_then(Value::as_i64) != Some(0) {
        return Ok(DiscordDispatch::Ignore);
    }
    let kind = frame.get("t").and_then(Value::as_str).unwrap_or("");
    let data = frame.get("d").cloned().unwrap_or(Value::Null);
    match kind {
        "MESSAGE_CREATE" => Ok(message_create(&data)
            .map(DiscordDispatch::Inbound)
            .unwrap_or(DiscordDispatch::Ignore)),
        "INTERACTION_CREATE" if data.get("type").and_then(Value::as_i64) == Some(2) => {
            let name = crate::discord_surface::command_name(&data)
                .unwrap_or("")
                .to_owned();
            Ok(DiscordDispatch::Command { name, data })
        }
        "INTERACTION_CREATE" => Ok(interaction(&data)?
            .map(DiscordDispatch::Approval)
            .unwrap_or(DiscordDispatch::Ignore)),
        _ => Ok(DiscordDispatch::Ignore),
    }
}

fn message_create(data: &Value) -> Option<Inbound> {
    if data.pointer("/author/bot").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let mut text = data
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let snapshots = data
        .get("message_snapshots")
        .cloned()
        .unwrap_or(Value::Null);
    let (forwarded, _files) = crate::discord_surface::extract_forwarded_snapshots(&snapshots);
    if !forwarded.is_empty() {
        text = if text.trim().is_empty() {
            forwarded
        } else {
            format!("{text}\n{forwarded}")
        };
    }
    if text.trim().is_empty() {
        return None;
    }
    if crate::discord_surface::is_forum_message(data) {
        let title = crate::discord_surface::derive_forum_post_title(&text);
        text = format!("[{title}]\n{text}");
    }
    Some(Inbound {
        platform: PLATFORM.into(),
        guild_id: data
            .get("guild_id")
            .and_then(Value::as_str)
            .map(str::to_owned),
        channel_id: data.get("channel_id").and_then(Value::as_str)?.to_owned(),
        thread_id: None,
        user_id: data
            .pointer("/author/id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        text,
        parent_chat_id: None,
        reply_to_message_id: data
            .pointer("/message_reference/message_id")
            .and_then(Value::as_str)
            .map(str::to_owned),
        event_id: data.get("id").and_then(Value::as_str).map(str::to_owned),
    })
}

fn interaction(data: &Value) -> Result<Option<ApprovalClick>> {
    let custom_id = data
        .pointer("/data/custom_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    Ok(super::approval::parse_approval_value(custom_id))
}

/// REST body for a channel message. The caller posts it with the bot token.
pub fn channel_message_body(text: &str) -> Value {
    serde_json::json!({ "content": crate::outbound_redact::redact(text) })
}

/// An inbound message is fenced and sent. An approval click becomes one Answer.
///
/// A reply from the owner to one notice message is that pane's answer instead of a turn
/// ([`super::notice_reply::deliver_watch_reply`]), which is what Discord's
/// `message_reference` names.
pub async fn apply_dispatch(
    pool: &sqlx::SqlitePool,
    frame: &Value,
    meta_session_id: &str,
    owner_id: &str,
    profiles: &super::router::ProfileRouter,
    control: &dyn crate::agent_control::AgentControl,
) -> Result<DiscordDispatch> {
    super::discord_supervisor::observe_ready(frame);
    if frame.get("t").and_then(Value::as_str) == Some("READY") {
        // A new gateway session redelivers nothing: read what arrived while there was none.
        for missed in missed_frames(pool, messages_after).await {
            if let Err(error) =
                apply_frame(pool, &missed, meta_session_id, owner_id, profiles, control).await
            {
                tracing::warn!(%error, "a missed discord message was not applied");
            }
        }
    }
    apply_frame(pool, frame, meta_session_id, owner_id, profiles, control).await
}

/// `hub_meta` key prefix of a channel's last finished message.
const CURSOR_PREFIX: &str = "discord_cursor:";

/// Records `inbound` as finished: a catch-up reads from after it.
async fn advance_cursor(pool: &sqlx::SqlitePool, inbound: &super::router::Inbound) {
    let Some(id) = inbound.event_id.as_deref() else {
        return;
    };
    let saved = sqlx::query(
        "INSERT INTO hub_meta(key, value) VALUES(?, ?)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value
         WHERE CAST(json_extract(hub_meta.value, '$.id') AS INTEGER)
             < CAST(json_extract(excluded.value, '$.id') AS INTEGER)",
    )
    .bind(format!("{CURSOR_PREFIX}{}", inbound.channel_id))
    .bind(serde_json::json!({ "id": id, "guild": inbound.guild_id }).to_string())
    .execute(pool)
    .await;
    if let Err(error) = saved {
        tracing::warn!(%error, "the discord channel cursor was not stored");
    }
}

/// The messages newer than each bound channel's last finished one, as gateway frames, oldest
/// first. `fetch` reads one page after a message id. A REST message names no guild, so the
/// cursor's is put back: without it a channel message would read as a DM.
async fn missed_frames<F, Fut>(pool: &sqlx::SqlitePool, fetch: F) -> Vec<Value>
where
    F: Fn(String, String) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<Value>>>,
{
    let cursors: Vec<(String, String)> = sqlx::query_as(
        "SELECT DISTINCT b.channel_id, m.value FROM supervisor_channel_bindings b
         JOIN hub_meta m ON m.key = ? || b.channel_id
         WHERE b.provider = 'discord'",
    )
    .bind(CURSOR_PREFIX)
    .fetch_all(pool)
    .await
    .unwrap_or_else(|error| {
        tracing::warn!(%error, "discord channel cursors were not read");
        Vec::new()
    });
    let snowflake = |message: &Value| {
        message
            .get("id")
            .and_then(Value::as_str)
            .and_then(|id| id.parse::<u64>().ok())
            .unwrap_or(0)
    };
    let mut frames = Vec::new();
    for (channel, cursor) in cursors {
        let cursor: Value = serde_json::from_str(&cursor).unwrap_or(Value::Null);
        let Some(mut after) = cursor.get("id").and_then(Value::as_str).map(str::to_owned) else {
            continue;
        };
        loop {
            let mut page = match fetch(channel.clone(), after.clone()).await {
                Ok(page) => page,
                Err(error) => {
                    tracing::warn!(%error, %channel, "missed discord messages were not read");
                    break;
                }
            };
            page.sort_by_key(snowflake);
            let full = page.len() >= CATCH_UP_PAGE;
            let newest = page.last().map(snowflake).unwrap_or(0);
            for mut message in page {
                if let Some(guild) = cursor.get("guild").filter(|guild| guild.is_string()) {
                    message["guild_id"] = guild.clone();
                }
                frames.push(serde_json::json!({"op": 0, "t": "MESSAGE_CREATE", "d": message}));
            }
            if !full || newest <= after.parse().unwrap_or(u64::MAX) {
                break;
            }
            after = newest.to_string();
        }
    }
    frames
}

const CATCH_UP_PAGE: usize = 100;

/// One page of `channel`'s messages after `after`; empty without a bot token.
async fn messages_after(channel: String, after: String) -> Result<Vec<Value>> {
    #[cfg(feature = "hub-discord")]
    {
        let Some(token) = bot_token() else {
            return Ok(Vec::new());
        };
        let url = format!(
            "https://discord.com/api/v10/channels/{channel}/messages?after={after}&limit={CATCH_UP_PAGE}"
        );
        super::slack::refuse_live_endpoint(&url)?;
        let response = super::slack::http_client(&url)
            .get(&url)
            .timeout(std::time::Duration::from_secs(15))
            .header("Authorization", format!("Bot {token}"))
            .send()
            .await
            .map_err(|error| HubError::message(error.to_string()))?;
        if !response.status().is_success() {
            let status = response.status().as_u16();
            let body = response.text().await.unwrap_or_default();
            return Err(refusal("message history", status, &body));
        }
        response
            .json()
            .await
            .map_err(|error| HubError::message(error.to_string()))
    }
    #[cfg(not(feature = "hub-discord"))]
    {
        let _ = (channel, after);
        Ok(Vec::new())
    }
}

/// The name of the channel `channel` (`GET /channels/{id}`); `None` without a bot token, when
/// Discord refuses, or for a channel without a name.
pub async fn channel_name(channel: &str) -> Option<String> {
    #[cfg(feature = "hub-discord")]
    {
        let token = bot_token()?;
        let url = format!("{}/channels/{channel}", api_base());
        super::slack::refuse_live_endpoint(&url).ok()?;
        let response = reqwest::Client::new()
            .get(&url)
            .header("Authorization", format!("Bot {token}"))
            .timeout(std::time::Duration::from_secs(15))
            .send()
            .await
            .inspect_err(
                |error| tracing::warn!(%error, channel, "the discord channel's name was not read"),
            )
            .ok()?;
        if !response.status().is_success() {
            tracing::warn!(
                status = response.status().as_u16(),
                channel,
                "the discord channel's name was not read"
            );
            return None;
        }
        let body: Value = response.json().await.ok()?;
        body.get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
    }
    #[cfg(not(feature = "hub-discord"))]
    {
        let _ = channel;
        None
    }
}

async fn apply_frame(
    pool: &sqlx::SqlitePool,
    frame: &Value,
    meta_session_id: &str,
    owner_id: &str,
    profiles: &super::router::ProfileRouter,
    control: &dyn crate::agent_control::AgentControl,
) -> Result<DiscordDispatch> {
    let parsed = handle_dispatch(frame)?;
    match &parsed {
        DiscordDispatch::Inbound(inbound) => {
            let facts = super::discord_supervisor::MessageFacts::of(frame);
            if let Some(message_id) = inbound.event_id.as_deref() {
                let message = incoming(inbound, message_id, facts.forwarded);
                match intake(pool, Some(control), &ADAPTER, owner_id, &message).await {
                    Intake::Duplicate => return Ok(parsed),
                    Intake::NoticeReply => {
                        advance_cursor(pool, inbound).await;
                        return Ok(parsed);
                    }
                    // Another author's message keeps the routing below.
                    Intake::Ignored | Intake::Turn { .. } => {}
                }
            }
            // The owner's message is the supervisor's: his DM, a bound channel or thread, a
            // mention of the bot, or (answered with where it went) a message a profile addresses
            // to a lane pane. Everything else, and every other author, keeps the routing below.
            if !owner_id.trim().is_empty() && inbound.user_id == owner_id {
                let message = super::discord_supervisor::OwnerMessage {
                    inbound,
                    facts,
                    profiles,
                    meta_session_id,
                    control,
                    files: ADAPTER
                        .receive(frame)
                        .pop()
                        .map(|received| received.attachments)
                        .unwrap_or_default(),
                };
                let handled = super::discord_supervisor::handle(pool, message).await;
                if handled != super::discord_supervisor::Handled::Legacy {
                    keep_taken(pool, inbound).await;
                    return Ok(parsed);
                }
            }
            super::router::route_inbound(inbound, profiles, meta_session_id, control).await?;
            if let Err(error) =
                super::router::remember_inbound_origin(pool, inbound, profiles, meta_session_id)
                    .await
            {
                tracing::warn!(%error, "discord chat origin was not stored");
            }
            keep_taken(pool, inbound).await;
        }
        DiscordDispatch::Approval(click) => {
            let data = frame.get("d").unwrap_or(&Value::Null);
            match approval_click_from(data, owner_id) {
                ClickFrom::Stranger => {
                    tracing::warn!(
                        "ignoring a discord approval click from someone other than the owner"
                    );
                    return Ok(DiscordDispatch::Ignore);
                }
                // An approval is answered only in the app or the owner's DM: the channel is told
                // so and the approval stays open.
                ClickFrom::SharedChannel => {
                    if let Some(channel) = crate::discord_surface::interaction_channel(data) {
                        let session =
                            SessionKey::new(PLATFORM, None::<String>, channel, None::<String>, "");
                        super::intake::answer(
                            pool,
                            &session,
                            &crate::chat::notice::answer_in_app_or_dm(),
                        )
                        .await;
                    }
                    return Ok(DiscordDispatch::Ignore);
                }
                ClickFrom::OwnerDm => {
                    let op = super::approval::answer_op(
                        click,
                        &format!("discord-approval-{}", click.prompt_id),
                    );
                    control.execute(None, op).await?;
                }
            }
        }
        DiscordDispatch::Command { name, data } => {
            let owner = owner_id.trim();
            let caller = crate::discord_surface::interaction_user(data);
            if owner.is_empty() || caller.is_none_or(|id| id.to_string() != owner) {
                tracing::warn!(
                    command = %name,
                    caller = ?caller,
                    "ignoring discord command from non-owner"
                );
                return Ok(DiscordDispatch::Ignore);
            }
            let text = answer_command(pool, data, control).await?;
            if !text.is_empty() {
                sqlx::query(
                    "INSERT INTO chat_outbox(session_key, platform, text, created_at) VALUES(?, 'discord', ?, ?)",
                )
                .bind(meta_session_id)
                .bind(crate::outbound_redact::redact(&text))
                .bind(crate::storage::now_rfc3339())
                .execute(pool)
                .await?;
            }
        }
        DiscordDispatch::Ignore => {}
    }
    Ok(parsed)
}

/// Who an approval click came from, and so what it may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClickFrom {
    OwnerDm,
    SharedChannel,
    Stranger,
}

/// The owner's click in his DM answers; his click in a guild channel is refused there; anyone
/// else's click does nothing.
fn approval_click_from(data: &Value, owner_id: &str) -> ClickFrom {
    let owner = owner_id.trim();
    let caller = crate::discord_surface::interaction_user(data);
    if owner.is_empty() || caller.is_none_or(|id| id.to_string() != owner) {
        ClickFrom::Stranger
    } else if crate::discord_surface::interaction_guild(data).is_some() {
        ClickFrom::SharedChannel
    } else {
        ClickFrom::OwnerDm
    }
}

/// A parsed message in the neutral inbound form.
fn incoming(inbound: &Inbound, message_id: &str, forwarded: bool) -> Incoming {
    Incoming {
        chat: inbound.channel_id.clone(),
        message_id: message_id.to_owned(),
        sender: inbound.user_id.clone(),
        sender_is_bot: false,
        private: inbound.guild_id.is_none(),
        text: inbound.text.clone(),
        reply_to: inbound.reply_to_message_id.clone(),
        forwarded_from: forwarded.then(|| "a Discord forward".to_owned()),
    }
}

/// The handled message is kept: a redelivery does not run it again.
async fn keep_taken(pool: &sqlx::SqlitePool, inbound: &super::router::Inbound) {
    if let Some(message_id) = inbound.event_id.as_deref() {
        keep(pool, "discord", &inbound.channel_id, message_id).await;
        advance_cursor(pool, inbound).await;
    }
}

fn command_values(data: &Value) -> Vec<&str> {
    data.pointer("/data/options/0/options")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.get("value").and_then(Value::as_str))
                .collect()
        })
        .unwrap_or_default()
}

async fn answer_voice(data: &Value) -> Result<String> {
    #[cfg(feature = "hub-discord")]
    {
        if crate::discord_surface::voice_subcommand(data) == Some("join") {
            let owned = data.clone();
            crate::running_bot::spawn(async move {
                let text = crate::discord_voice::answer(&owned)
                    .await
                    .unwrap_or_else(|error| error);
                if let Some(channel) = crate::discord_surface::interaction_channel(&owned) {
                    let _ = deliver(&channel, &text).await;
                }
            });
            Ok(String::new())
        } else {
            crate::discord_voice::answer(data)
                .await
                .map_err(HubError::message)
        }
    }
    #[cfg(not(feature = "hub-discord"))]
    {
        let _ = data;
        Ok("Discord voice is compiled with hub-discord.".into())
    }
}

async fn answer_command(
    pool: &sqlx::SqlitePool,
    data: &Value,
    control: &dyn crate::agent_control::AgentControl,
) -> Result<String> {
    let name = crate::discord_surface::command_name(data).unwrap_or("");
    match name {
        "sessions" => answer_sessions(pool, data, control).await,
        "status" => {
            let sessions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sessions")
                .fetch_one(pool)
                .await?;
            let memories: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM supervisor_memory")
                .fetch_one(pool)
                .await?;
            let ledger: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM action_proposals")
                .fetch_one(pool)
                .await?;
            Ok(format!(
                "Active sessions: {sessions}\nMemory entries: {memories}\nUptime: {}s\nLedger entries: {ledger}",
                crate::chat::slash::uptime_secs()
            ))
        }
        "skill" | "skills" => {
            let names = crate::tool_exec::list_skills(crate::tool_exec::skills_root(
                &serde_json::json!({}),
            ));
            let total = names.len();
            Ok(format!(
                "📚 *Available OMO Skills* ({total} total):\n`{}`",
                names.join("`, `")
            ))
        }
        "voice" => answer_voice(data).await,
        "pair" => {
            let code = data
                .pointer("/data/options/0/value")
                .and_then(Value::as_str)
                .unwrap_or("");
            match consume_pairing(pool, code).await? {
                Some(user_id) => Ok(format!("Paired {user_id}")),
                None => {
                    note_pairing_failure(pool, code).await?;
                    Ok("Invalid pairing code.".into())
                }
            }
        }
        other => Ok(format!("/{other} is registered")),
    }
}

async fn answer_sessions(
    pool: &sqlx::SqlitePool,
    data: &Value,
    control: &dyn crate::agent_control::AgentControl,
) -> Result<String> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT session_key, channel_id FROM sessions ORDER BY updated_at DESC LIMIT 20",
    )
    .fetch_all(pool)
    .await?;
    let sub = data
        .pointer("/data/options/0/name")
        .and_then(Value::as_str)
        .unwrap_or("overview");
    let values = command_values(data);
    let target = values.first().copied();
    match sub {
        "overview" => Ok(crate::discord_surface::session_overview(&rows)),
        "read" => {
            let Some(target) = target else {
                return Ok("Usage: sessions read <target>".into());
            };
            let messages: Vec<(String, String)> = sqlx::query_as(
                "SELECT role, content FROM messages WHERE session_key = ? ORDER BY created_at DESC LIMIT 5",
            )
            .bind(target)
            .fetch_all(pool)
            .await?;
            if messages.is_empty() {
                return Ok(format!("No messages for `{target}`."));
            }
            Ok(messages
                .into_iter()
                .rev()
                .map(|(role, content)| format!("*{role}:* {content}"))
                .collect::<Vec<_>>()
                .join("\n"))
        }
        "send" => {
            let Some(target) = target else {
                return Ok("Usage: sessions send <target>".into());
            };
            let text = values.get(1).copied().unwrap_or("");
            control
                .execute(
                    None,
                    crate::agent_control::AgentOp::Send {
                        session_id: target.to_owned(),
                        text: text.to_owned(),
                        request_id: "discord-sessions-send".into(),
                        receipt: false,
                    },
                )
                .await?;
            Ok(format!("Sent: {text}"))
        }
        "stop" => {
            let Some(target) = target else {
                return Ok("Usage: sessions stop <target>".into());
            };
            control
                .execute(
                    None,
                    crate::agent_control::AgentOp::Stop {
                        session_id: target.to_owned(),
                        request_id: "discord-sessions-stop".into(),
                    },
                )
                .await?;
            Ok("Stopped that session.".into())
        }
        "answer" => {
            let Some(target) = target else {
                return Ok("Usage: sessions answer <target>".into());
            };
            let text = values.get(1).copied().unwrap_or("");
            let read = control
                .execute(
                    None,
                    crate::agent_control::AgentOp::Read {
                        session_id: target.to_owned(),
                    },
                )
                .await
                .ok();
            let prompt_id = read
                .as_ref()
                .and_then(|value| value.pointer("/session/pending/id"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if prompt_id.is_empty() {
                return Ok("No live prompt on that session.".into());
            }
            let revision = read
                .as_ref()
                .and_then(|value| value.pointer("/session/screen/revision"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            control
                .execute(
                    None,
                    crate::agent_control::AgentOp::Answer {
                        session_id: target.to_owned(),
                        prompt_id,
                        screen_revision: revision,
                        answer: Value::String(text.to_owned()),
                        request_id: "discord-sessions-answer".into(),
                    },
                )
                .await?;
            Ok(format!("Answered: {text}"))
        }
        "watch" => {
            let Some(target) = target else {
                return Ok("Usage: sessions watch <target>".into());
            };
            sqlx::query(
                "INSERT OR IGNORE INTO session_watches(target, added_at, reason) VALUES(?,?, 'discord')",
            )
            .bind(target)
            .bind(crate::storage::now_rfc3339())
            .execute(pool)
            .await?;
            Ok(format!("Watching `{target}`."))
        }
        "unwatch" => {
            let Some(target) = target else {
                return Ok("Usage: sessions unwatch <target>".into());
            };
            sqlx::query("DELETE FROM session_watches WHERE target = ?")
                .bind(target)
                .execute(pool)
                .await?;
            Ok(format!("Stopped watching `{target}`."))
        }
        other => Ok(crate::discord_surface::session_command_text(
            other, &rows, target,
        )),
    }
}

/// The typed error of a Discord call answered with `status` and `body`.
#[cfg(any(test, feature = "hub-discord"))]
fn refusal(what: &'static str, status: u16, body: &str) -> HubError {
    let code = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|body| body.get("code").and_then(Value::as_u64))
        .unwrap_or(0);
    HubError::DiscordRefused {
        what,
        status,
        code,
        detail: body.chars().take(300).collect(),
    }
}

/// Posts `text` into the session's channel in as many messages as Discord's limit needs, the
/// first as a reply to `reply_to` when given. Returns the first message.
/// Without a token nothing is sent.
#[cfg(feature = "hub-discord")]
async fn post_message(
    session: &super::session::SessionKey,
    text: &str,
    reply_to: Option<&str>,
) -> Result<Option<super::reply::PostedMessage>> {
    // Only the lease holder posts; a standby reports nothing sent and the caller keeps it queued.
    if !crate::holder::is_holder_now() {
        return Ok(None);
    }
    let Some(token) = bot_token() else {
        return Ok(None);
    };
    let client = super::slack::http_client(&api_base());
    // The owner DM is addressed by user id, as Slack DMs are: Discord needs the DM channel that
    // user opens with this bot, so it is resolved once and reused.
    let channel = if session.channel_id == session.user_id && !session.user_id.is_empty() {
        // Nothing is posted before the channel is known.
        dm_channel(client, &token, &session.user_id)
            .await
            .map_err(|error| HubError::Unsent(error.to_string()))?
    } else {
        session.channel_id.clone()
    };
    let mut first = None;
    for (index, part) in ADAPTER.split(text, false).iter().enumerate() {
        let reply_to = reply_to.filter(|_| index == 0);
        let posted = post_one(client, &token, &channel, part, reply_to).await?;
        first.get_or_insert(posted);
    }
    Ok(first)
}

#[cfg(feature = "hub-discord")]
async fn post_one(
    client: &reqwest::Client,
    token: &str,
    channel: &str,
    text: &str,
    reply_to: Option<&str>,
) -> Result<super::reply::PostedMessage> {
    let delay = message_rate()
        .lock()
        .await
        .reserve(channel, std::time::Instant::now());
    if !delay.is_zero() {
        tokio::time::sleep(delay).await;
    }
    let (content, images) =
        crate::table_image::transform_markdown_tables(&crate::outbound_redact::redact(text));
    let url = format!("{}/channels/{channel}/messages", api_base());
    super::slack::refuse_live_endpoint(&url)?;
    let mut body = serde_json::json!({ "content": content });
    if let Some(id) = reply_to {
        body["message_reference"] = serde_json::json!({
            "message_id": id,
            "fail_if_not_exists": false,
        });
    }
    let response = if images.is_empty() {
        client
            .post(&url)
            .header("Authorization", format!("Bot {token}"))
            .json(&body)
            .send()
            .await
            .map_err(post_error)?
    } else {
        let attachments: Vec<_> = images
            .iter()
            .enumerate()
            .map(|(index, image)| serde_json::json!({"id": index, "filename": image.filename}))
            .collect();
        body["attachments"] = Value::Array(attachments);
        let payload = body;
        let mut form = reqwest::multipart::Form::new().text("payload_json", payload.to_string());
        for (index, image) in images.into_iter().enumerate() {
            let part = reqwest::multipart::Part::bytes(image.image_bytes)
                .file_name(image.filename)
                .mime_str("image/png")
                .map_err(|error| HubError::message(error.to_string()))?;
            form = form.part(format!("files[{index}]"), part);
        }
        client
            .post(&url)
            .header("Authorization", format!("Bot {token}"))
            .multipart(form)
            .send()
            .await
            .map_err(post_error)?
    };
    if !response.status().is_success() {
        let status = response.status().as_u16();
        let body = response.text().await.unwrap_or_default();
        return Err(refusal("channel message", status, &body));
    }
    let posted: Value = response
        .json()
        .await
        .map_err(|error| HubError::message(error.to_string()))?;
    let id = posted
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty())
        .map(str::to_owned);
    super::posts::record(super::posts::Post {
        platform: PLATFORM,
        channel,
        thread: None,
        message: id.as_deref(),
        text,
    })
    .await;
    Ok(super::reply::PostedMessage {
        channel: channel.to_owned(),
        ts: id,
    })
}

/// A message request that got no answer; only one that never connected certainly posted nothing.
#[cfg(feature = "hub-discord")]
fn post_error(error: reqwest::Error) -> HubError {
    if error.is_connect() || error.is_builder() {
        HubError::Unsent(error.to_string())
    } else {
        HubError::message(error.to_string())
    }
}

/// The direct-message channel between the bot and `user_id`. Discord creates it on first ask and
/// returns the same one afterwards.
#[cfg(feature = "hub-discord")]
async fn dm_channel(client: &reqwest::Client, token: &str, user_id: &str) -> Result<String> {
    let url = format!("{}/users/@me/channels", api_base());
    super::slack::refuse_live_endpoint(&url)?;
    let response = client
        .post(&url)
        .header("Authorization", format!("Bot {token}"))
        .json(&serde_json::json!({ "recipient_id": user_id }))
        .send()
        .await
        .map_err(|error| HubError::message(error.to_string()))?;
    if !response.status().is_success() {
        let status = response.status().as_u16();
        let body = response.text().await.unwrap_or_default();
        return Err(refusal("DM channel", status, &body));
    }
    let opened: Value = response
        .json()
        .await
        .map_err(|error| HubError::message(error.to_string()))?;
    opened
        .get("id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| HubError::message(format!("discord returned no DM channel for {user_id}")))
}

/// Discord as a [`ChannelAdapter`].
pub struct DiscordAdapter;

#[async_trait::async_trait]
impl ChannelAdapter for DiscordAdapter {
    fn provider(&self) -> ChannelProvider {
        PROVIDER
    }

    async fn resume(&self, pool: &SqlitePool, _: Arc<dyn AgentControl>, data: Value) {
        use super::discord_supervisor::{resume, DiscordTurn};
        match serde_json::from_value::<DiscordTurn>(data) {
            Ok(turn) => resume(pool, &turn.inbound, turn.facts, &turn.files).await,
            Err(error) => tracing::error!(%error, "a stored Discord turn is unreadable"),
        }
    }

    fn bound_session(&self, channel: &str, thread: Option<String>, _: &str) -> SessionKey {
        SessionKey::new(PLATFORM, Some(channel), channel, thread, "")
    }

    /// A Discord thread is a channel of its own.
    fn notice_session(&self, channel: &str, _: Option<String>) -> SessionKey {
        SessionKey::new(PLATFORM, None::<String>, channel, None::<String>, "")
    }

    fn available(&self) -> bool {
        cfg!(feature = "hub-discord")
    }

    fn abilities(&self) -> Abilities {
        Abilities {
            buttons: false,
            max_text: 2000,
            unit: LengthUnit::Chars,
        }
    }

    /// A text whose tables, once drawn as images, leave it within the limit stays whole, so no
    /// table is cut in two.
    fn split(&self, text: &str, _card: bool) -> Vec<String> {
        let abilities = self.abilities();
        let (content, images) = crate::table_image::transform_markdown_tables(text);
        if !images.is_empty() && content.chars().count() <= abilities.max_text {
            return vec![text.to_owned()];
        }
        split_text(text, abilities.max_text, abilities.unit)
    }

    async fn health(&self, _probe: &HealthProbe<'_>) -> ChannelHealth {
        #[cfg(feature = "hub-discord")]
        let configured =
            enabled() && crate::config::configured_secret("DISCORD_BOT_TOKEN").is_some();
        #[cfg(not(feature = "hub-discord"))]
        let configured = false;
        ChannelHealth {
            configured,
            ..ChannelHealth::default()
        }
    }

    fn scope_owner(&self, scope: &ConversationScope) -> Option<ScopeOwner> {
        crate::chat::discord_supervisor::channel_of_scope(scope).map(|_| ScopeOwner::Chat)
    }

    fn attaches_tables(&self) -> bool {
        true
    }

    fn configured_owner<'a>(&self, config: &'a HubConfig) -> Option<&'a str> {
        config.setting(OWNER_KEY)
    }

    fn label(&self) -> (&'static str, &'static str) {
        ("디스코드", "Discord")
    }

    fn secrets(&self) -> &'static [Secret] {
        &[Secret {
            names: &["DISCORD_BOT_TOKEN", "DISCORD_TOKEN"],
            file: "discord-bot-token",
            prefix: "",
        }]
    }

    fn apply_env(&self, config: &mut HubConfig, lookup: &dyn Fn(&str) -> Option<String>) {
        if let Some(id) = lookup("FERRYX_HUB_DISCORD_OWNER") {
            config.set_setting(OWNER_KEY, Some(id));
        }
        if let Some(channel) = lookup("DISCORD_HOME_CHANNEL") {
            config.set_setting(HOME_KEY, normalize_channel_home(&channel));
        }
    }

    fn owner_variable(&self) -> &'static str {
        "FERRYX_HUB_DISCORD_OWNER"
    }

    fn owner_hint(&self) -> String {
        "set FERRYX_HUB_DISCORD_OWNER (or ownerDiscordId in the hub config file) to the owner's Discord user id".to_owned()
    }

    fn has_home_channel(&self) -> bool {
        true
    }

    fn home_channel(&self, config: &HubConfig) -> Option<String> {
        config.setting(HOME_KEY).map(str::to_owned)
    }

    fn takes_bare_targets(&self) -> bool {
        true
    }

    fn capabilities(&self) -> Capabilities {
        let built = self.available();
        Capabilities {
            edit: built,
            upload: built,
            download: built,
            typing: built,
        }
    }

    /// The gateway, only when Discord is explicitly enabled and has a token.
    async fn connect(&self, context: &ListenContext) -> Option<Listener> {
        #[cfg(feature = "hub-discord")]
        {
            gateway(context)
        }
        #[cfg(not(feature = "hub-discord"))]
        {
            let _ = context;
            None
        }
    }

    /// A gateway `MESSAGE_CREATE` frame.
    fn receive(&self, event: &Value) -> Vec<Received> {
        let Ok(DiscordDispatch::Inbound(inbound)) = handle_dispatch(event) else {
            return Vec::new();
        };
        let Some(message_id) = inbound.event_id.as_deref() else {
            return Vec::new();
        };
        let forwarded = super::discord_supervisor::MessageFacts::of(event).forwarded;
        let attachments = event
            .pointer("/d/attachments")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|file| {
                let field = |key: &str| file.get(key).and_then(Value::as_str);
                Some(Attachment {
                    id: field("id")?.to_owned(),
                    name: field("filename").unwrap_or("file").to_owned(),
                    url: field("url").map(str::to_owned),
                })
            })
            .collect();
        vec![Received {
            message: incoming(&inbound, message_id, forwarded),
            thread: inbound.thread_id.clone(),
            attachments,
        }]
    }

    async fn deliver(&self, chat: &str, _thread: Option<&str>, text: &str) -> Result<bool> {
        #[cfg(feature = "hub-discord")]
        {
            deliver(chat, text).await
        }
        #[cfg(not(feature = "hub-discord"))]
        {
            let _ = (chat, text);
            Ok(false)
        }
    }

    async fn edit(&self, chat: &str, message_id: &str, text: &str) -> Delivery<bool> {
        #[cfg(feature = "hub-discord")]
        {
            let Some(token) = bot_token().filter(|_| crate::holder::is_holder_now()) else {
                return Ok(false);
            };
            let url = format!("{}/channels/{chat}/messages/{message_id}", api_base());
            super::slack::refuse_live_endpoint(&url)?;
            let request = super::slack::http_client(&url)
                .patch(&url)
                .json(&channel_message_body(text));
            rest(request, &token, "message edit").await?;
            Ok(true)
        }
        #[cfg(not(feature = "hub-discord"))]
        {
            let _ = (chat, message_id, text);
            Err(DeliveryError::Unsupported("edit a message"))
        }
    }

    async fn upload(
        &self,
        chat: &str,
        _thread: Option<&str>,
        name: &str,
        bytes: Vec<u8>,
    ) -> Delivery<bool> {
        #[cfg(feature = "hub-discord")]
        {
            let Some(token) = bot_token().filter(|_| crate::holder::is_holder_now()) else {
                return Ok(false);
            };
            let url = format!("{}/channels/{chat}/messages", api_base());
            super::slack::refuse_live_endpoint(&url)?;
            let form = reqwest::multipart::Form::new().part(
                "files[0]",
                reqwest::multipart::Part::bytes(bytes).file_name(name.to_owned()),
            );
            let request = super::slack::http_client(&url).post(&url).multipart(form);
            rest(request, &token, "file upload").await?;
            super::posts::record(super::posts::Post {
                platform: PLATFORM,
                channel: chat,
                thread: None,
                message: None,
                text: "",
            })
            .await;
            Ok(true)
        }
        #[cfg(not(feature = "hub-discord"))]
        {
            let _ = (chat, name, bytes);
            Err(DeliveryError::Unsupported("send a file"))
        }
    }

    /// A CDN link is signed by Discord, so it is read without the bot token.
    async fn download(&self, attachment: &Attachment) -> Delivery<Vec<u8>> {
        #[cfg(feature = "hub-discord")]
        {
            let cdn = |url: &str| {
                url.starts_with("https://cdn.discordapp.com/")
                    || url.starts_with("https://media.discordapp.net/")
                    || (cfg!(any(test, feature = "test-support")) && url.starts_with(&api_base()))
            };
            let url = attachment
                .url
                .as_deref()
                .filter(|url| cdn(url))
                .ok_or_else(|| {
                    DeliveryError::Permanent(HubError::message("the file has no Discord CDN URL"))
                })?;
            let failed = |error: reqwest::Error| HubError::message(error.without_url().to_string());
            let response = super::slack::http_client(url)
                .get(url)
                .timeout(std::time::Duration::from_secs(60))
                .send()
                .await
                .map_err(failed)?;
            if !response.status().is_success() {
                return Err(DeliveryError::Retryable(HubError::message(format!(
                    "discord file download failed: {}",
                    response.status()
                ))));
            }
            Ok(response.bytes().await.map_err(failed)?.to_vec())
        }
        #[cfg(not(feature = "hub-discord"))]
        {
            let _ = attachment;
            Err(DeliveryError::Unsupported("read a file"))
        }
    }

    async fn typing(&self, chat: &str) -> Delivery<bool> {
        #[cfg(feature = "hub-discord")]
        {
            let Some(token) = bot_token().filter(|_| crate::holder::is_holder_now()) else {
                return Ok(false);
            };
            let url = format!("{}/channels/{chat}/typing", api_base());
            super::slack::refuse_live_endpoint(&url)?;
            let request = super::slack::http_client(&url)
                .post(&url)
                .header("Content-Length", "0");
            rest(request, &token, "typing").await?;
            Ok(true)
        }
        #[cfg(not(feature = "hub-discord"))]
        {
            let _ = chat;
            Err(DeliveryError::Unsupported("show typing"))
        }
    }

    async fn send(&self, session: &SessionKey, text: &str) -> Result<Option<PostedMessage>> {
        #[cfg(feature = "hub-discord")]
        {
            post_message(session, text, None).await
        }
        #[cfg(not(feature = "hub-discord"))]
        {
            let _ = (session, text);
            Ok(None)
        }
    }

    /// Discord has no outbound buttons here. A failed post stays retryable.
    async fn send_part(
        &self,
        session: &SessionKey,
        part: &str,
        _buttons: Option<Value>,
    ) -> SlackSend {
        match self.send(session, part).await {
            Ok(Some(posted)) => SlackSend::Posted(posted),
            Ok(None) => SlackSend::NotSent,
            Err(error) => SlackSend::Rejected(error),
        }
    }

    async fn reply(&self, channel: &str, message_id: &str, text: &str) -> Result<()> {
        #[cfg(feature = "hub-discord")]
        {
            // A reply goes to the channel the notice was posted in; the empty user id keeps the
            // DM lookup out of the way.
            let session = SessionKey::new(PLATFORM, None::<String>, channel, None::<String>, "");
            post_message(&session, text, Some(message_id)).await?;
        }
        #[cfg(not(feature = "hub-discord"))]
        {
            let _ = (channel, message_id, text);
        }
        Ok(())
    }
}

/// One authorized REST call whose answer body is not read.
#[cfg(feature = "hub-discord")]
async fn rest(request: reqwest::RequestBuilder, token: &str, what: &'static str) -> Result<()> {
    let response = request
        .header("Authorization", format!("Bot {token}"))
        .timeout(std::time::Duration::from_secs(15))
        .send()
        .await
        .map_err(|error| HubError::message(error.to_string()))?;
    if !response.status().is_success() {
        let status = response.status().as_u16();
        let body = response.text().await.unwrap_or_default();
        return Err(refusal(what, status, &body));
    }
    Ok(())
}

/// The gateway connection for one hub generation.
#[cfg(feature = "hub-discord")]
fn gateway(context: &ListenContext) -> Option<Listener> {
    crate::config::configured_secret("DISCORD_BOT_TOKEN")?;
    if !enabled() {
        tracing::info!("discord is off (set FERRYX_HUB_DISCORD=1 to enable it)");
        return None;
    }
    let context = context.clone();
    Some(Listener {
        tokens: Box::new(|| vec![bot_token()]),
        run: Box::new(move || {
            let context = context.clone();
            Box::pin(async move {
                let ended = connect_gateway(move |frame| {
                    let context = context.clone();
                    async move {
                        let owner = context.config.setting(OWNER_KEY).unwrap_or_default().to_owned();
                        if let Ok(DiscordDispatch::Inbound(inbound)) = handle_dispatch(&frame) {
                            if let Err(error) =
                                crate::ports::ports().note_inbound(&context.pool, &inbound, &owner)
                                    .await
                            {
                                tracing::warn!(%error, "discord message was not recorded for the inbox");
                            }
                        }
                        if let Err(error) = apply_dispatch(
                            &context.pool,
                            &frame,
                            &context.meta_session_id,
                            &owner,
                            &context.profiles,
                            context.control.as_ref(),
                        )
                        .await
                        {
                            tracing::warn!(%error, "discord frame was not applied");
                        }
                    }
                })
                .await;
                if let Err(error) = ended {
                    tracing::warn!(%error, "discord gateway stopped");
                }
            })
        }),
        beside: Vec::new(),
        installed: None,
    })
}

/// Adds (or removes) the bot's `emoji` reaction on `message_id` in `channel`: the read receipt
/// of an owner message and its done mark. Best effort; nothing waits for it.
pub async fn react(channel: &str, message_id: &str, emoji: &str, add: bool) {
    #[cfg(feature = "hub-discord")]
    {
        if !crate::holder::is_holder_now() {
            return;
        }
        let Some(token) = bot_token() else {
            return;
        };
        let encoded: String = emoji.bytes().map(|byte| format!("%{byte:02X}")).collect();
        let url = format!(
            "https://discord.com/api/v10/channels/{channel}/messages/{message_id}/reactions/{encoded}/@me"
        );
        if let Err(error) = super::slack::refuse_live_endpoint(&url) {
            tracing::debug!(%error, "discord reaction was not sent");
            return;
        }
        let client = super::slack::http_client(&url);
        let request = if add {
            client.put(url)
        } else {
            client.delete(url)
        };
        match request
            .header("Authorization", format!("Bot {token}"))
            .header("Content-Length", "0")
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await
        {
            Ok(response) if response.status().is_success() => {}
            Ok(response) => {
                tracing::debug!(status = %response.status(), "discord reaction was refused")
            }
            Err(error) => tracing::debug!(error = %error.without_url(), "discord reaction failed"),
        }
    }
    #[cfg(not(feature = "hub-discord"))]
    {
        let _ = (channel, message_id, emoji, add);
    }
}

/// Posts one cron or lane delivery into a Discord channel.
#[cfg(feature = "hub-discord")]
pub async fn deliver(channel: &str, text: &str) -> Result<bool> {
    let session =
        super::session::SessionKey::new("discord", Some(channel), channel, None::<String>, "");
    Ok(ADAPTER.send(&session, text).await?.is_some())
}

#[cfg(feature = "hub-discord")]
fn message_rate() -> &'static tokio::sync::Mutex<ChannelRate> {
    static RATE: std::sync::OnceLock<tokio::sync::Mutex<ChannelRate>> = std::sync::OnceLock::new();
    RATE.get_or_init(|| tokio::sync::Mutex::new(ChannelRate::discord_messages()))
}

#[cfg(feature = "hub-discord")]
pub async fn connect_gateway<F, Fut>(on_frame: F) -> Result<()>
where
    F: FnMut(Value) -> Fut + Send,
    Fut: std::future::Future<Output = ()> + Send,
{
    let token = bot_token().ok_or_else(|| HubError::config("DISCORD_TOKEN is not set"))?;
    let (frames, received) = tokio::sync::mpsc::unbounded_channel();
    let receive = async {
        let mut attempt = 0u32;
        loop {
            match run_gateway_session(&token, &frames).await {
                Ok(()) => attempt = 0,
                Err(error) => tracing::warn!(%error, attempt, "discord gateway session ended"),
            }
            tokio::time::sleep(reconnect_backoff(attempt)).await;
            attempt = attempt.saturating_add(1);
        }
    };
    // Frames outlive the session they came in, but not this connection.
    tokio::select! {
        () = receive => {}
        () = handle_frames(received, on_frame) => {}
    }
    Ok(())
}

/// What a frame waits for before it is handled.
#[cfg(feature = "hub-discord")]
#[derive(Clone, PartialEq, Eq, Hash)]
enum Order {
    /// READY catches up on every channel from its cursor: it waits for all frames before it, and
    /// all frames after it wait for it.
    Alone,
    /// The messages of a channel, one at a time: its cursor only moves forward.
    Channel(String),
    /// A click or a command, which may be what a message is waiting for.
    Free,
}

#[cfg(feature = "hub-discord")]
fn order_of(frame: &Value) -> Order {
    match frame.get("t").and_then(Value::as_str) {
        Some("READY") => Order::Alone,
        Some("MESSAGE_CREATE") => Order::Channel(
            frame
                .pointer("/d/channel_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        ),
        _ => Order::Free,
    }
}

/// Handles frames beside the socket, so a slow one holds up only its own channel, never the
/// reading or another channel. Ends when `received` is closed and every frame was handled.
#[cfg(feature = "hub-discord")]
async fn handle_frames<F, Fut>(
    mut received: tokio::sync::mpsc::UnboundedReceiver<Value>,
    mut on_frame: F,
) where
    F: FnMut(Value) -> Fut + Send,
    Fut: std::future::Future<Output = ()> + Send,
{
    use futures_util::{stream::FuturesUnordered, StreamExt};
    let mut running = FuturesUnordered::new();
    let mut busy = std::collections::HashSet::new();
    let mut waiting = std::collections::VecDeque::new();
    let mut open = true;
    while open || !running.is_empty() {
        tokio::select! {
            frame = received.recv(), if open => match frame {
                Some(frame) => waiting.push_back((order_of(&frame), frame)),
                None => open = false,
            },
            Some(order) = running.next() => {
                busy.remove(&order);
            }
        }
        let mut passed = std::collections::HashSet::new();
        for (order, frame) in std::mem::take(&mut waiting) {
            let ready = match &order {
                _ if busy.contains(&Order::Alone) || passed.contains(&Order::Alone) => false,
                Order::Alone => running.is_empty() && passed.is_empty(),
                Order::Channel(_) => !busy.contains(&order) && !passed.contains(&order),
                Order::Free => true,
            };
            if !ready {
                passed.insert(order.clone());
                waiting.push_back((order, frame));
                continue;
            }
            busy.insert(order.clone());
            let handled = on_frame(frame);
            running.push(async move {
                handled.await;
                order
            });
        }
    }
}

/// Aborts its task when dropped: a gateway session's writer and heartbeat end with the session.
#[cfg(feature = "hub-discord")]
struct AbortOnDrop(tokio::task::AbortHandle);

#[cfg(feature = "hub-discord")]
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(feature = "hub-discord")]
async fn run_gateway_session(
    token: &str,
    frames: &tokio::sync::mpsc::UnboundedSender<Value>,
) -> Result<()> {
    let gateway_url = "https://discord.com/api/v10/gateway/bot";
    let client = super::slack::http_client(gateway_url);
    super::slack::refuse_live_endpoint(gateway_url)?;
    let gateway: Value = client
        .get(gateway_url)
        .header("Authorization", format!("Bot {token}"))
        .send()
        .await
        .map_err(|error| HubError::message(error.to_string()))?
        .json()
        .await
        .map_err(|error| HubError::message(error.to_string()))?;
    let url = gateway
        .get("url")
        .and_then(Value::as_str)
        .ok_or_else(|| HubError::message("discord gateway url missing"))?;
    let (socket, _) = tokio_tungstenite::connect_async(format!("{url}/?v=10&encoding=json"))
        .await
        .map_err(|error| HubError::message(error.to_string()))?;
    use futures_util::{SinkExt, StreamExt};
    let (mut write, mut read) = socket.split();
    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel::<String>(8);
    let _gateway = crate::discord_voice::attach(out_tx.clone());
    let writer = crate::running_bot::spawn(async move {
        while let Some(text) = out_rx.recv().await {
            if write
                .send(tokio_tungstenite::tungstenite::Message::Text(text.into()))
                .await
                .is_err()
            {
                break;
            }
        }
    });
    // An aborted session (the hub generation stood down) ends its writer and heartbeat too.
    let mut owned = vec![AbortOnDrop(writer.abort_handle())];
    let seq = std::sync::Arc::new(std::sync::atomic::AtomicI64::new(-1));
    let mut heartbeat: Option<tokio::task::JoinHandle<()>> = None;
    let mut identified = false;
    let watchdog = crate::discord_surface::receive_watchdog_threshold();
    loop {
        let next = read.next();
        tokio::pin!(next);
        let message = if watchdog == 0 {
            next.await
        } else {
            let limit = std::time::Duration::from_secs(watchdog.saturating_mul(3));
            tokio::select! {
                message = &mut next => message,
                () = tokio::time::sleep(limit) => {
                    return Err(HubError::message("discord receive watchdog restart"));
                }
            }
        };
        let Some(message) = message else {
            break;
        };
        let message = message.map_err(|error| HubError::message(error.to_string()))?;
        let tokio_tungstenite::tungstenite::Message::Text(text) = message else {
            continue;
        };
        let Ok(frame) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let op = frame.get("op").and_then(Value::as_i64);
        if op == Some(10) && !identified {
            let millis = heartbeat_millis(&frame).unwrap_or(41250);
            let beat_tx = out_tx.clone();
            let beat_seq = std::sync::Arc::clone(&seq);
            heartbeat = Some(crate::running_bot::spawn(async move {
                let mut ticker = tokio::time::interval(std::time::Duration::from_millis(millis));
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                ticker.tick().await;
                loop {
                    ticker.tick().await;
                    let current = beat_seq.load(std::sync::atomic::Ordering::Relaxed);
                    let body = heartbeat_frame((current >= 0).then_some(current));
                    if beat_tx.send(body.to_string()).await.is_err() {
                        break;
                    }
                }
            }));
            owned.extend(
                heartbeat
                    .as_ref()
                    .map(|task| AbortOnDrop(task.abort_handle())),
            );
            let identify = identify_body(token, gateway_intents(voice_receive_from_env()));
            out_tx
                .send(identify.to_string())
                .await
                .map_err(|error| HubError::message(error.to_string()))?;
            let register_token = token.to_owned();
            crate::running_bot::spawn(async move {
                if let Err(error) = register_global_commands(&register_token).await {
                    tracing::warn!(%error, "discord slash registration failed");
                }
            });
            identified = true;
            continue;
        }
        if op == Some(0) {
            if let Some(number) = frame.get("s").and_then(Value::as_i64) {
                seq.store(number, std::sync::atomic::Ordering::Relaxed);
            }
            if frame.get("t").and_then(Value::as_str) == Some("READY") {
                tracing::info!("discord gateway ready");
            }
            crate::discord_voice::observe(&frame);
            if frames.send(frame).is_err() {
                break;
            }
        }
    }
    drop(out_tx);
    if let Some(task) = heartbeat {
        task.abort();
    }
    let _ = writer.await;
    Err(HubError::message("discord gateway closed"))
}

#[cfg(feature = "hub-discord")]
async fn register_global_commands(token: &str) -> Result<()> {
    let me_url = "https://discord.com/api/v10/oauth2/applications/@me";
    let client = super::slack::http_client(me_url);
    super::slack::refuse_live_endpoint(me_url)?;
    let me: Value = client
        .get(me_url)
        .header("Authorization", format!("Bot {token}"))
        .send()
        .await
        .map_err(|error| HubError::message(error.to_string()))?
        .json()
        .await
        .map_err(|error| HubError::message(error.to_string()))?;
    let id = me
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| HubError::message("discord application id missing"))?;
    let response = client
        .put(format!(
            "https://discord.com/api/v10/applications/{id}/commands"
        ))
        .header("Authorization", format!("Bot {token}"))
        .json(&crate::discord_surface::application_commands())
        .send()
        .await
        .map_err(|error| HubError::message(error.to_string()))?;
    if !response.status().is_success() {
        let status = response.status();
        return Err(HubError::message(format!(
            "discord slash registration failed: {status}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_refused_post_is_permanent_only_when_sending_again_cannot_work() {
        use crate::error::PermanentRefusal::{Address, Content};
        for (status, body, expected) in [
            (
                403,
                r#"{"message":"Missing Access","code":50001}"#,
                Some(Address),
            ),
            (
                403,
                r#"{"message":"Missing Permissions","code":50013}"#,
                Some(Address),
            ),
            (
                404,
                r#"{"message":"Unknown Channel","code":10003}"#,
                Some(Address),
            ),
            (
                403,
                r#"{"message":"Cannot send messages to this user","code":50007}"#,
                Some(Address),
            ),
            (
                400,
                r#"{"message":"Invalid Form Body","code":50035}"#,
                Some(Content),
            ),
            (
                413,
                r#"{"message":"Request entity too large","code":40005}"#,
                Some(Content),
            ),
            (403, "", Some(Address)),
            (401, r#"{"message":"401: Unauthorized","code":0}"#, None),
            (
                429,
                r#"{"message":"You are being rate limited.","retry_after":1.5}"#,
                None,
            ),
            (500, "", None),
            (502, "<html>Bad Gateway</html>", None),
        ] {
            assert_eq!(
                refusal("channel message", status, body).permanent_refusal(),
                expected,
                "{status} {body}"
            );
        }
    }

    #[tokio::test]
    async fn a_new_session_reads_what_followed_the_last_finished_message() {
        let pool = crate::storage::memory().await.unwrap();
        let identity = crate::supervisor::ensure_identity(&pool, "discord:owner")
            .await
            .unwrap();
        let address = crate::supervisor::ChannelAddress {
            provider: crate::chat::discord::PROVIDER,
            workspace_id: String::new(),
            account_id: String::new(),
            channel_id: "900".into(),
            thread_id: String::new(),
            owner_principal: "discord:owner".into(),
        };
        crate::supervisor::bind_channel(&pool, &identity.supervisor_id, &address, None, None)
            .await
            .unwrap();
        let finished = |id: &str| super::super::router::Inbound {
            platform: PLATFORM.into(),
            guild_id: Some("g1".into()),
            channel_id: "900".into(),
            thread_id: None,
            user_id: "42".into(),
            text: "done".into(),
            parent_chat_id: None,
            reply_to_message_id: None,
            event_id: Some(id.into()),
        };
        advance_cursor(&pool, &finished("100")).await;
        // An older message finishing late never moves the cursor back.
        advance_cursor(&pool, &finished("99")).await;
        let frames = missed_frames(&pool, |channel, after| async move {
            assert_eq!((channel.as_str(), after.as_str()), ("900", "100"));
            Ok(vec![
                serde_json::json!({"id": "102", "channel_id": "900"}),
                serde_json::json!({"id": "101", "channel_id": "900"}),
            ])
        })
        .await;
        let read: Vec<(&str, &str)> = frames
            .iter()
            .map(|frame| {
                (
                    frame["d"]["id"].as_str().unwrap(),
                    frame["d"]["guild_id"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(read, [("101", "g1"), ("102", "g1")]);
    }

    #[test]
    fn a_message_and_an_approval_interaction_parse() {
        let message = json!({"op":0,"t":"MESSAGE_CREATE","d":{"channel_id":"9","content":"hi","author":{"id":"3","bot":false}}});
        match handle_dispatch(&message).unwrap() {
            DiscordDispatch::Inbound(inbound) => assert_eq!(inbound.text, "hi"),
            other => panic!("expected inbound, got {other:?}"),
        }
        let click = json!({
            "op": 0,
            "t": "INTERACTION_CREATE",
            "d": {
                "data": {"custom_id": "ferryx:approval:pane-1:prompt-9:rev-1:0:once"},
                "ferryx": {"sessionId": "pane-1", "screenRevision": "rev-1"}
            }
        });
        match handle_dispatch(&click).unwrap() {
            DiscordDispatch::Approval(click) => {
                assert_eq!(click.prompt_id, "prompt-9");
                assert_eq!(click.option_index, 0);
                assert_eq!(click.screen_revision, "rev-1");
            }
            other => panic!("expected approval, got {other:?}"),
        }
    }

    /// An approval is answered only by the owner in his DM: his click in a guild channel is
    /// refused there and a stranger's click does nothing.
    #[tokio::test]
    async fn an_approval_click_answers_only_for_the_owner_in_his_dm() {
        let pool = crate::storage::memory().await.unwrap();
        let control = crate::agent_control::RecordingControl::default();
        let profiles = crate::chat::router::ProfileRouter::new(vec![]);
        let click = |guild: Option<&str>, user: &str| {
            let mut data = json!({
                "type": 3,
                "channel_id": "777",
                "data": {"custom_id": "ferryx:approval:pane-1:prompt-9:rev-1:0:once"}
            });
            match guild {
                Some(guild) => {
                    data["guild_id"] = json!(guild);
                    data["member"] = json!({"user": {"id": user}});
                }
                None => data["user"] = json!({"id": user}),
            }
            json!({"op": 0, "t": "INTERACTION_CREATE", "d": data})
        };
        for frame in [click(Some("555"), "42"), click(None, "43")] {
            apply_frame(&pool, &frame, "meta", "42", &profiles, &control)
                .await
                .unwrap();
        }
        assert!(control.ops().is_empty(), "{:?}", control.ops());
        let told: Vec<(String,)> = sqlx::query_as("SELECT session_key FROM chat_outbox")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(told.len(), 1, "only the owner's channel click is answered");
        assert_eq!(
            SessionKey::from_storage_key(&told[0].0).unwrap().channel_id,
            "777"
        );
        apply_frame(&pool, &click(None, "42"), "meta", "42", &profiles, &control)
            .await
            .unwrap();
        assert!(matches!(
            control.ops().as_slice(),
            [(_, crate::agent_control::AgentOp::Answer { .. })]
        ));
    }

    #[tokio::test]
    async fn pairing_is_single_use_and_threads_are_named() {
        assert!(should_auto_thread(true, false));
        assert!(!should_auto_thread(true, true));
        assert_eq!(auto_thread_name("  hello   thread  "), "hello thread");
        let components = approval_components(&[("Yes", "ferryx:approval:1")]);
        assert_eq!(
            components["components"][0]["custom_id"],
            "ferryx:approval:1"
        );
        let pool = crate::storage::memory().await.unwrap();
        issue_pairing(&pool, "discord", "user-1", "123456")
            .await
            .unwrap();
        let forum = json!({"op":0,"t":"MESSAGE_CREATE","d":{
            "channel_id":"9","content":"hi","channel_type":15,
            "author":{"id":"3","bot":false},
            "message_snapshots":[{"content":"quoted","attachments":[{"filename":"shot.png"}]}]
        }});
        match handle_dispatch(&forum).unwrap() {
            DiscordDispatch::Inbound(inbound) => {
                assert!(inbound.text.contains("[Forwarded]"));
                assert!(inbound.text.contains("quoted"));
                assert!(inbound.text.starts_with('['));
            }
            other => panic!("expected inbound, got {other:?}"),
        }
        let command = json!({"op":0,"t":"INTERACTION_CREATE","d":{"type":2,"data":{"name":"sessions","options":[{"type":1,"name":"overview"}]}}});
        match handle_dispatch(&command).unwrap() {
            DiscordDispatch::Command { name, .. } => assert_eq!(name, "sessions"),
            other => panic!("expected command, got {other:?}"),
        }
        assert_eq!(
            consume_pairing(&pool, "123456").await.unwrap().as_deref(),
            Some("user-1")
        );
        assert!(consume_pairing(&pool, "123456").await.unwrap().is_none());
        issue_pairing(&pool, "discord", "user-2", "999999")
            .await
            .unwrap();
        for _ in 0..PAIRING_MAX_ATTEMPTS {
            note_pairing_failure(&pool, "999999").await.unwrap();
        }
        note_pairing_failure(&pool, "no-such-code").await.unwrap();
        assert!(consume_pairing(&pool, "999999").await.unwrap().is_none());
        let attempts: i64 =
            sqlx::query_scalar("SELECT attempts FROM pairing_codes WHERE code = '999999'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(attempts, PAIRING_MAX_ATTEMPTS);
        let locked = issue_pairing(&pool, "discord", "user-2", "888888")
            .await
            .unwrap_err()
            .to_string();
        assert!(locked.contains("pairing locked"));
    }

    #[test]
    fn intents_heartbeat_threads_and_the_channel_rate_match_discord() {
        assert_eq!(gateway_intents(false), 37377);
        assert_eq!(gateway_intents(true), 37377 + INTENT_GUILD_VOICE_STATES);
        let hello = json!({"op": 10, "d": {"heartbeat_interval": 41250}});
        assert_eq!(heartbeat_millis(&hello), Some(41250));
        assert_eq!(heartbeat_frame(Some(4))["op"], 1);
        assert_eq!(reconnect_backoff(0), std::time::Duration::from_secs(2));
        assert_eq!(reconnect_backoff(5), std::time::Duration::from_secs(60));
        assert!(should_auto_create_thread(true, true, true, false, false));
        assert!(!should_auto_create_thread(true, true, true, false, true));
        assert_eq!(
            derive_auto_thread_name("<@9> hello thread", "9"),
            "hello thread"
        );
        let profiles = super::super::router::ProfileRouter::from_json(
            r#"[{"name":"a","channel":"11","pane_session_id":"pane-a"},{"name":"b","channel":"22","pane_session_id":"pane-b"}]"#,
        );
        assert_eq!(
            profiles
                .match_route(None, 22, None)
                .unwrap()
                .pane_session_id
                .as_deref(),
            Some("pane-b")
        );
        let start = std::time::Instant::now();
        let mut rate = ChannelRate::discord_messages();
        for _ in 0..5 {
            assert!(rate.reserve("C", start).is_zero());
        }
        assert_eq!(rate.reserve("C", start), std::time::Duration::from_secs(5));
    }

    #[tokio::test]
    async fn apply_dispatch_rejects_non_owner_commands_and_allows_owner() {
        let pool = crate::storage::memory().await.unwrap();
        let profiles = super::super::router::ProfileRouter::default();
        let control = crate::agent_control::RecordingControl::default();
        issue_pairing(&pool, "discord", "pending-user", "654321")
            .await
            .unwrap();

        let guild_pair_from = |user_id: &str| {
            json!({
                "op": 0,
                "t": "INTERACTION_CREATE",
                "d": {
                    "type": 2,
                    "member": {"user": {"id": user_id}},
                    "data": {"name": "pair", "options": [{"name": "code", "value": "654321"}]}
                }
            })
        };

        // Non-owner command must be ignored with zero side effects.
        let rejected = apply_dispatch(
            &pool,
            &guild_pair_from("999"),
            "meta-1",
            "42",
            &profiles,
            &control,
        )
        .await
        .unwrap();
        assert_eq!(rejected, DiscordDispatch::Ignore);

        // Missing caller identity must also be rejected.
        let anonymous = json!({
            "op": 0,
            "t": "INTERACTION_CREATE",
            "d": {
                "type": 2,
                "data": {"name": "status"}
            }
        });
        assert_eq!(
            apply_dispatch(&pool, &anonymous, "meta-1", "42", &profiles, &control)
                .await
                .unwrap(),
            DiscordDispatch::Ignore
        );

        // Unconfigured (empty) owner_id must fail closed.
        assert_eq!(
            apply_dispatch(
                &pool,
                &guild_pair_from("42"),
                "meta-1",
                "",
                &profiles,
                &control
            )
            .await
            .unwrap(),
            DiscordDispatch::Ignore
        );

        let outbox_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM chat_outbox")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(outbox_before, 0);

        // Matching owner (guild member.user.id) executes `/pair` and consumes the code.
        let accepted = apply_dispatch(
            &pool,
            &guild_pair_from("42"),
            "meta-1",
            "42",
            &profiles,
            &control,
        )
        .await
        .unwrap();
        assert!(matches!(
            accepted,
            DiscordDispatch::Command { ref name, .. } if name == "pair"
        ));
        assert!(consume_pairing(&pool, "654321").await.unwrap().is_none());

        // Matching owner in DM (`user.id`) also succeeds.
        let dm_status = json!({
            "op": 0,
            "t": "INTERACTION_CREATE",
            "d": {
                "type": 2,
                "user": {"id": "42"},
                "data": {"name": "status"}
            }
        });
        let dm_accepted = apply_dispatch(&pool, &dm_status, "meta-1", "42", &profiles, &control)
            .await
            .unwrap();
        assert!(matches!(
            dm_accepted,
            DiscordDispatch::Command { ref name, .. } if name == "status"
        ));
        let outbox_after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM chat_outbox")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(outbox_after, 2);
    }

    #[cfg(feature = "hub-discord")]
    #[tokio::test]
    async fn a_slow_message_holds_up_only_its_own_channel() {
        let message = |channel: &str, id: &str| json!({"t": "MESSAGE_CREATE", "d": {"channel_id": channel, "id": id}});
        let (send, received) = tokio::sync::mpsc::unbounded_channel();
        for frame in [
            message("a", "a1"),
            message("a", "a2"),
            message("b", "b1"),
            json!({"t": "INTERACTION_CREATE", "d": {"id": "click"}}),
            json!({"t": "READY", "d": {"id": "ready"}}),
            message("b", "b2"),
        ] {
            send.send(frame).unwrap();
        }
        drop(send);
        let release = std::sync::Arc::new(tokio::sync::Notify::new());
        let (done, mut order) = tokio::sync::mpsc::unbounded_channel();
        let gate = std::sync::Arc::clone(&release);
        let handling = tokio::spawn(handle_frames(received, move |frame| {
            let (done, gate) = (done.clone(), std::sync::Arc::clone(&gate));
            async move {
                let id = frame["d"]["id"].as_str().unwrap().to_owned();
                if id == "a1" {
                    gate.notified().await;
                }
                done.send(id).unwrap();
            }
        }));
        let mut first = [order.recv().await.unwrap(), order.recv().await.unwrap()];
        first.sort();
        assert_eq!(first, ["b1", "click"]);
        release.notify_one();
        for id in ["a1", "a2", "ready", "b2"] {
            assert_eq!(order.recv().await.as_deref(), Some(id));
        }
        handling.await.unwrap();
    }
}
