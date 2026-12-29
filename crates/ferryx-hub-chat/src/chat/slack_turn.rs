//! Slack message → agent turn → threaded Slack reply. The owner's messages are the supervisor's;
//! everyone else's run here as restricted turns ([`crate::supervisor::restricted`]).
//!
//! Admission mirrors omo-gateway's `map_event`: only allowed users (`SLACK_ALLOWED_USERS` and
//! the configured hub owner; with neither, nobody); DMs always; in channels, an `app_mention`, any message in a
//! free-response channel (`SLACK_HOME_CHANNEL`, `SLACK_FREE_RESPONSE_CHANNELS`), or a reply in a
//! thread the bot already talks in. A top-level channel message roots its own thread.
//!
//! The session key is omo-gateway's. A session keeps the harness thread of its restricted turns
//! (`metadata.guest_thread` in `sessions`). One turn per session runs at a time.
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::{json, Value};
use sqlx::SqlitePool;

use super::intake::{intake, Incoming, Intake};
use super::session::{SessionKey, SessionState};
use super::turn_outcome::{self, TurnRequest};
use crate::error::Result;
use crate::running_bot::BotSlot;
use crate::supervisor::core_agent::{self, AgentCore};
use crate::supervisor::obligations::OwnerLanguage;
use crate::supervisor::restricted::{self, RestrictedTurn};
use ferryx_hub_proto::harness::Unattendee;

#[path = "slack_turn_thread_context.rs"]
pub mod thread_context;

pub const PLATFORM: &str = "slack";

#[derive(Debug, Clone)]
pub struct SlackTurnConfig {
    /// The owner: the configured one, else the first `SLACK_ALLOWED_USERS` entry. `None` when
    /// neither is set: people still talk and order work, but nobody approves or changes owner
    /// settings.
    pub owner: Option<String>,
    /// `SLACK_ALLOWED_USERS` and the owner.
    pub allowed_users: Vec<String>,
    pub free_channels: Vec<String>,
    /// omo's channel scoping: a non-empty allowlist restricts channels (not DMs); ignored
    /// channels always reject.
    pub allowed_channels: Vec<String>,
    pub ignored_channels: Vec<String>,
    /// `SLACK_THREAD_REQUIRE_MENTION`: a reply in a known thread needs a mention.
    pub thread_require_mention: bool,
    /// `SLACK_AUTO_THREAD` (default on): a top-level channel message roots its own thread.
    pub auto_thread: bool,
    /// `SLACK_ALLOW_BOTS`: none (default), mentions, all.
    pub allow_bots: AllowBots,
    /// `SLACK_ALLOW_ALL_USERS`: on by default, off with the flag unset and a
    /// `SLACK_ALLOWED_USERS` list ([`crate::config::SlackAdmission`]).
    pub allow_all_users: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AllowBots {
    #[default]
    None,
    Mentions,
    All,
}

impl AllowBots {
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
            Some("all") => Self::All,
            Some("mentions" | "mention") => Self::Mentions,
            _ => Self::None,
        }
    }
}

fn parse_flag(raw: Option<String>, default: bool) -> bool {
    crate::config::parse_flag(raw.as_deref()).unwrap_or(default)
}

fn split_list(raw: Option<String>) -> Vec<String> {
    raw.unwrap_or_default()
        .split([',', ' ', '\n'])
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .collect()
}

impl SlackTurnConfig {
    /// Reads hub config (which can load the hub env file) and creates the Slack workspace
    /// root: blocking file IO, so async callers run it on the blocking pool.
    pub fn from_env(owner: Option<&str>) -> Self {
        let var = |name: &str| crate::hub_env::var(name).ok();
        let admission = crate::config::slack_admission(owner);
        let mut free_channels = split_list(var("SLACK_HOME_CHANNEL"));
        for channel in split_list(var("SLACK_FREE_RESPONSE_CHANNELS")) {
            if !free_channels.contains(&channel) {
                free_channels.push(channel);
            }
        }
        Self {
            allowed_users: admission.named(),
            allow_all_users: admission.everyone,
            owner: admission.owner,
            free_channels,
            allowed_channels: split_list(var("SLACK_ALLOWED_CHANNELS")),
            ignored_channels: split_list(var("SLACK_IGNORED_CHANNELS")),
            thread_require_mention: parse_flag(var("SLACK_THREAD_REQUIRE_MENTION"), false),
            auto_thread: parse_flag(var("SLACK_AUTO_THREAD"), true),
            allow_bots: AllowBots::parse(var("SLACK_ALLOW_BOTS").as_deref()),
        }
    }

    /// The admission these settings came from.
    pub fn admission(&self) -> crate::config::SlackAdmission {
        crate::config::SlackAdmission {
            owner: self.owner.clone(),
            listed: self.allowed_users.clone(),
            everyone: self.allow_all_users,
        }
    }

    /// Whether `user` may talk to the bot and order work.
    pub fn admits(&self, user: &str) -> bool {
        self.admission().admits(user)
    }
}

static INSTALLED: BotSlot<Arc<SlackTurnConfig>> = BotSlot::new();

/// Turns Slack messages into agent turns until the hub generation that installs `config` ends
/// ([`clear_if`]) or a later one replaces it. A turn keeps the config it began with.
pub fn install(config: SlackTurnConfig) -> Arc<SlackTurnConfig> {
    let config = Arc::new(config);
    INSTALLED.set(Arc::clone(&config));
    config
}

/// Withdraws `mine`, unless a later generation already installed its own.
pub fn clear_if(mine: &Arc<SlackTurnConfig>) {
    INSTALLED.clear_if(|config| Arc::ptr_eq(config, mine));
}

pub fn installed() -> Option<Arc<SlackTurnConfig>> {
    INSTALLED.get()
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Admitted {
    pub key: SessionKey,
    pub channel: String,
    /// Thread the reply goes to. `None` only for a top-level DM message.
    pub reply_thread: Option<String>,
    pub message_ts: String,
    pub user: String,
    pub text: String,
    /// Files of the message and of what it forwards.
    pub files: Vec<super::slack_ingress::SlackFile>,
    /// The raw Slack event (for reply and channel context); `Null` for synthetic turns.
    pub event: Value,
    pub dm: bool,
    pub bot_user: String,
}

fn str_field<'a>(value: &'a Value, field: &str) -> Option<&'a str> {
    value.get(field).and_then(Value::as_str)
}

fn is_dm(event: &Value, channel: &str) -> bool {
    match str_field(event, "channel_type") {
        Some(kind) => kind == "im",
        None => channel.starts_with('D'),
    }
}

/// `thread_ts` when it differs from the message's own ts (a reply inside a thread).
pub fn reply_thread_ts(event: &Value) -> Option<&str> {
    let thread = str_field(event, "thread_ts")?;
    (Some(thread) != str_field(event, "ts")).then_some(thread)
}

pub fn bot_user_id(payload: &Value) -> Option<&str> {
    payload
        .pointer("/authorizations/0/user_id")
        .and_then(Value::as_str)
}

/// Pure admission of one `events_api` payload. `known_thread` says whether the bot already
/// has a session for the event's thread.
pub fn admit(
    config: &SlackTurnConfig,
    payload: &Value,
    bot_user: &str,
    known_thread: bool,
) -> Option<Admitted> {
    let event = payload.get("event")?;
    let kind = str_field(event, "type")?;
    match kind {
        "message" => {
            if !matches!(
                str_field(event, "subtype"),
                None | Some("file_share" | "thread_broadcast" | "bot_message")
            ) {
                return None;
            }
        }
        "app_mention" => {}
        _ => return None,
    }
    let text = str_field(event, "text").unwrap_or_default();
    let mention = format!("<@{bot_user}>");
    let mentioned = !bot_user.is_empty() && text.contains(&mention);
    let bot_id = str_field(event, "bot_id");
    if bot_id.is_some() || str_field(event, "subtype") == Some("bot_message") {
        match config.allow_bots {
            AllowBots::None => return None,
            AllowBots::Mentions if !mentioned => return None,
            AllowBots::Mentions | AllowBots::All => {}
        }
    }
    let user = str_field(event, "user").or(bot_id)?;
    if user == bot_user || !config.admits(user) {
        return None;
    }
    let channel = str_field(event, "channel")?;
    let ts = str_field(event, "ts")?;
    let dm = is_dm(event, channel);
    if config.ignored_channels.iter().any(|id| id == channel)
        || !(dm
            || config.allowed_channels.is_empty()
            || config.allowed_channels.iter().any(|id| id == channel))
    {
        return None;
    }
    let reply_thread = reply_thread_ts(event);
    let team = str_field(payload, "team_id")
        .or_else(|| str_field(event, "team"))
        .unwrap_or_default();
    let (key, thread) = if dm {
        (
            SessionKey::new(PLATFORM, None::<String>, channel, reply_thread, user),
            reply_thread.map(str::to_owned),
        )
    } else {
        if kind == "message" {
            // The same message also arrives as an app_mention; answer that one.
            if mentioned {
                return None;
            }
            let free = config.free_channels.iter().any(|id| id == channel);
            let implicit_thread = known_thread && !config.thread_require_mention;
            if !free && !implicit_thread {
                return None;
            }
        }
        let thread = reply_thread
            .or_else(|| config.auto_thread.then_some(ts))
            .map(str::to_owned);
        (
            SessionKey::new(PLATFORM, Some(team), channel, thread.clone(), ""),
            // Without auto-threading omo still answered a top-level message in a thread.
            Some(thread.unwrap_or_else(|| ts.to_owned())),
        )
    };
    let key = if bot_user.is_empty() {
        key
    } else {
        key.with_bot_id(bot_user)
    };
    let stripped = if bot_user.is_empty() {
        text.trim().to_owned()
    } else {
        text.replace(&mention, "").trim().to_owned()
    };
    let (content, files) = super::slack_ingress::content_and_files(event, &stripped);
    if content.is_empty() && files.is_empty() {
        return None;
    }
    Some(Admitted {
        key,
        channel: channel.to_owned(),
        reply_thread: thread,
        message_ts: ts.to_owned(),
        user: user.to_owned(),
        text: content,
        files,
        event: event.clone(),
        dm,
        bot_user: bot_user.to_owned(),
    })
}

/// Hub admission preserves legacy filtering except for an authenticated owner's mention gate.
/// Both live ingress and backfill resolve the same persisted owner identity before admission.
pub async fn admit_for_hub(
    pool: &SqlitePool,
    config: &SlackTurnConfig,
    payload: &Value,
) -> Option<Admitted> {
    let event = payload.get("event")?;
    let bot = bot_user_id(payload)
        .map(str::to_owned)
        .or_else(|| crate::hub_env::var("SLACK_BOT_USER_ID").ok())
        .unwrap_or_default();
    let known = known_thread(pool, payload).await;
    let user = str_field(event, "user").or_else(|| str_field(event, "bot_id"))?;
    let team = str_field(payload, "team_id")
        .or_else(|| str_field(event, "team"))
        .filter(|team| !team.is_empty());
    if super::slack_supervisor::owner_principal(pool, team, user)
        .await
        .is_some()
    {
        let mut owner_config = config.clone();
        owner_config
            .free_channels
            .push(str_field(event, "channel")?.to_owned());
        admit(&owner_config, payload, &bot, known)
    } else {
        admit(config, payload, &bot, known)
    }
}

/// Whether the bot already has a session for this channel thread.
pub async fn known_thread(pool: &SqlitePool, payload: &Value) -> bool {
    let Some(event) = payload.get("event") else {
        return false;
    };
    let Some(channel) = str_field(event, "channel") else {
        return false;
    };
    let Some(thread) = reply_thread_ts(event) else {
        // omo-gateway: a top-level message is known when the channel has a channel session.
        if is_dm(event, channel) {
            return false;
        }
        return sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM sessions WHERE platform = 'slack' AND channel_id = ? \
             AND (thread_id IS NULL OR thread_id = '')",
        )
        .bind(channel)
        .fetch_one(pool)
        .await
        .unwrap_or(0)
            > 0;
    };
    // omo-gateway: a thread rooted by the bot (a cron or lane report card) has no thread
    // session yet, but a reply under it is addressed to the bot.
    if rooted_by_bot(payload, event) {
        return true;
    }
    sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM sessions WHERE platform = 'slack' AND channel_id = ? AND thread_id = ?",
    )
    .bind(channel)
    .bind(thread)
    .fetch_one(pool)
    .await
    .unwrap_or(0)
        > 0
}

fn rooted_by_bot(payload: &Value, event: &Value) -> bool {
    let Some(bot) = bot_user_id(payload) else {
        return false;
    };
    reply_thread_ts(event).is_some() && str_field(event, "parent_user_id") == Some(bot)
}

async fn load_state(pool: &SqlitePool, key: &SessionKey) -> Option<SessionState> {
    let raw: Option<String> =
        sqlx::query_scalar("SELECT state_json FROM sessions WHERE session_key = ?")
            .bind(key.storage_key())
            .fetch_optional(pool)
            .await
            .ok()
            .flatten();
    raw.and_then(|raw| serde_json::from_str(&raw).ok())
}

/// System prompt a new Slack thread starts with: the one the newest Slack session of the same
/// bot carries (omo-gateway resolved it from the bot persona).
async fn inherited_system_prompt(pool: &SqlitePool, key: &SessionKey) -> Option<String> {
    let suffix = key
        .bot_id
        .as_deref()
        .map(|bot| format!("%|{}:{bot}", bot.len()))
        .unwrap_or_else(|| "%".into());
    sqlx::query_scalar::<_, String>(
        "SELECT json_extract(state_json, '$.system_prompt') FROM sessions
         WHERE platform = 'slack' AND session_key LIKE ? AND json_extract(state_json, '$.system_prompt') IS NOT NULL
         ORDER BY updated_at DESC LIMIT 1",
    )
    .bind(suffix)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()
}

/// omo-gateway writes `updated_at` as RFC 3339 with microseconds (`...+00:00`). SQLite's
/// `CURRENT_TIMESTAMP` (`2026-10-23 05:58:20`) sorts before every omo row, so recency
/// queries over the shared table went wrong.
pub fn omo_timestamp() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, false)
}

async fn save_state(pool: &SqlitePool, key: &SessionKey, state: &SessionState) -> Result<()> {
    let state_json = serde_json::to_string(state).unwrap_or_else(|_| "{}".into());
    sqlx::query(
        "INSERT INTO sessions (session_key, platform, guild_id, channel_id, thread_id, user_id, state_json, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(session_key) DO UPDATE SET state_json = excluded.state_json, updated_at = excluded.updated_at",
    )
    .bind(key.storage_key())
    .bind(&key.platform)
    .bind(&key.guild_id)
    .bind(&key.channel_id)
    .bind(&key.thread_id)
    .bind(&key.user_id)
    .bind(state_json)
    .bind(omo_timestamp())
    .execute(pool)
    .await?;
    Ok(())
}

/// omo-gateway's egress filters before rendering: report-claim markers, reasoning tags, then
/// agent scaffolding (banners, handoff block, `[SILENT]` tags).
pub fn outgoing_text(text: &str) -> String {
    let stripped = if super::claims::report_claims_enabled() {
        super::claims::strip_and_extract_claims(text).0
    } else {
        text.to_owned()
    };
    crate::outbound_redact::strip_scaffolding(&turn_outcome::filter_reasoning(&stripped))
}

/// Binding reply rules every Slack session turn carries: in the thread's developer
/// instructions when the thread starts, and once on the next turn of a thread that started
/// before they existed. `TURN_RULES_MARKER` is the machine-checkable sentinel.
pub const TURN_RULES_MARKER: &str = "[ferryx-turn-rules v1]";
const TURN_RULES: &str = "[ferryx-turn-rules v1] Binding rules for every reply in this conversation:
1. Approval: only an explicit approval word or sentence from the owner (e.g. 'approved', 'confirm it', 'go ahead with that'; '승인', '확정해' in Korean) approves something. The owner quoting your own caveat or plan, asking a question, or answering a bare 'ok'/'ㅇㅋ' right after you asked a question is NOT approval of a commitment to third parties: ask once, plainly, instead of recording it as confirmed. Never promise anything to third parties (rewards, deadlines, deliverables, public notices) without that explicit approval; a proposal stays labelled a proposal.
2. Done means verified: report an action as done only after you checked its outcome (the delivery is visible, the file exists, the page shows it). Until then say what you sent or started and that verification is pending; do not use done/complete/접수 완료 wording.
3. Slack format: reply to the owner in plain, natural prose in the owner's language (named on the owner-language line below). Never write handoff labels ('Ask:', 'wanted:', 'For you:', 'Now:', 'Next:') or routing preambles ('I read this as ...').";

/// The binding reply rules with the owner's language named.
fn turn_rules() -> String {
    format!(
        "{TURN_RULES}\n4. Owner language: {}. Every message the owner sees, including short progress notes, is in this language.",
        crate::locale::current().language_name()
    )
}

/// The developer instructions a session's thread starts with: its persona prompt plus the
/// binding reply rules.
fn with_turn_rules(system_prompt: Option<&str>) -> String {
    match system_prompt
        .map(str::trim)
        .filter(|prompt| !prompt.is_empty())
    {
        Some(prompt) if prompt.contains(TURN_RULES_MARKER) => prompt.to_owned(),
        Some(prompt) => format!("{prompt}\n\n{}", turn_rules()),
        None => turn_rules(),
    }
}

pub async fn react(channel: &str, ts: &str, name: &str, add: bool) {
    let method = if add {
        "reactions.add"
    } else {
        "reactions.remove"
    };
    if let Err(error) = super::slack::call_method(
        method,
        json!({"channel": channel, "timestamp": ts, "name": name}),
    )
    .await
    {
        tracing::debug!(%error, method, "slack status reaction failed");
    }
}

/// One omo turn for a session, from Slack or the dashboard.
#[derive(Debug, Clone)]
pub struct SessionTurn {
    pub key: SessionKey,
    /// Slack channel the replies go to; `None` for a dashboard-only (web) session.
    pub reply_channel: Option<String>,
    pub reply_thread: Option<String>,
    /// Slack message that gets the 👀/✅/❌ status reactions.
    pub status_ts: Option<String>,
    pub text: String,
}

/// What the commitment ledger did with a reply before it is gated.
#[derive(Debug, Clone, Copy, Default)]
pub struct Commitments {
    /// The reply delivered or abandoned an open promise.
    pub fulfils: bool,
    /// The reply opened a promise the ledger now follows up.
    pub opens: bool,
}

impl From<&crate::commitments::Tracked> for Commitments {
    fn from(tracked: &crate::commitments::Tracked) -> Self {
        Self {
            fulfils: !tracked.fulfilled.is_empty() || !tracked.abandoned.is_empty(),
            opens: tracked.recorded.is_some(),
        }
    }
}

/// Binds the ledger's verdict to the report the gate will judge: a delivered promise is a
/// result, and a reply that opens a promise is marked so that promise-only text stays internal.
pub fn apply_commitments(report: &mut crate::report_gate::Report, commitments: Commitments) {
    // A lane report keeps its event identity (inbox item, open-items state): fulfilling a promise
    // must not hide that the same event was already reported.
    if commitments.fulfils && report.source == "slack_turn" {
        report.source = "slack_turn".into();
        report.topic_key = format!("commitment-result:{}", report.id);
        report.salience = crate::report_gate::Salience::Result;
        // The commitment judge already found the promised result in this text.
        report.turn = None;
    } else if let Some(context) = report.turn.as_mut() {
        context.opens_commitment = commitments.opens;
    }
}

/// The one notice of a turn the hub truly cannot deliver: no resume lane could be queued, so
/// the message will not be answered unless the owner sends it again. States what happened and
/// what the owner should do, with no internal name in it. A `failure` that carries
/// [`turn_outcome::REFLECTION_BUSY`] also names that cause: the bot's memory reflection run held
/// the engine, which the owner can wait out instead of suspecting the message itself.
fn undeliverable_notice(failure: &str) -> String {
    if failure.contains(turn_outcome::REFLECTION_BUSY) {
        let reason = turn_outcome::owner_failure_reason(failure);
        let text = crate::locale::text(
            &format!("메시지를 엔진에 전달하지 못했고 자동 재시도도 걸지 못했어요 ({reason}). 잠시 뒤 다시 보내 주세요."),
            &format!("I couldn't hand the message to the engine or schedule an automatic retry ({reason}). Please send it again in a moment."),
        );
        return format!("\u{26a0}\u{fe0f} {text}");
    }
    format!("\u{26a0}\u{fe0f} {}", crate::locale::text(
        "메시지를 엔진에 전달하지 못했고 자동 재시도도 걸지 못했어요. 잠시 뒤 다시 보내 주세요.",
        "I couldn't hand the message to the engine or schedule an automatic retry. Please send it again in a moment.",
    ))
}

/// The one closing notice of an owner turn the hub resumed [`RESUME_LADDER_MINUTES`]`.len()`
/// times without an answer: how often it tried, and what the owner can do.
fn exhausted_notice(attempts: i64) -> String {
    format!("\u{26a0}\u{fe0f} {}", crate::locale::text(
        &format!("메시지에 답하지 못했어요. hub가 자동으로 {attempts}번 다시 시도했지만 모두 실패했어요. 잠시 뒤 다시 보내 주세요."),
        &format!("I couldn't answer the message. The hub retried it automatically {attempts} times and every attempt failed. Please send it again in a moment."),
    ))
}

/// The one notice of an owner turn whose attempt ended with an unknown outcome, shown on the
/// card that offers the retry the hub will not take by itself.
fn ambiguous_notice() -> String {
    format!("\u{26a0}\u{fe0f} {}", crate::locale::text(
        "응답이 끝까지 처리됐는지 확인하지 못했어요. 이미 일부 작업이 실행됐을 수 있어서 자동으로 다시 시도하지 않았어요. 다시 시도하려면 아래 버튼을 눌러 주세요.",
        "I couldn't confirm the answer finished. Some work may already have run, so the hub did not retry it by itself. Press the button below to retry.",
    ))
}

/// Settles a turn that failed after its in-turn retry: puts it on its owner turn's resume
/// ladder and tells the owner at most once before the ladder ends - one line when the first
/// resume is queued, one closing notice when the last one failed, or one retry card for an
/// outcome the hub will not replay.
async fn settle_failure(
    pool: &SqlitePool,
    turn: &SessionTurn,
    failure: &str,
    owner_turn: &str,
    result: &Result<turn_outcome::TurnOutcome>,
) {
    let storage_key = turn.key.storage_key();
    let thread = turn.reply_thread.as_deref();
    let notice = match schedule_resume_for(pool, turn, failure, owner_turn).await {
        Resume::Queued {
            attempt: 1,
            minutes,
        } => turn_outcome::owner_resume_text(failure, minutes),
        // Later rungs are the hub's own retries: the owner already has the one line.
        Resume::Queued { attempt, minutes } => {
            tracing::info!(session = %storage_key, attempt, minutes, "failed resume queued again");
            return;
        }
        Resume::Settled => return,
        Resume::Exhausted { attempts } => exhausted_notice(attempts),
        Resume::Ambiguous => {
            if let Some(channel) = turn.reply_channel.as_deref() {
                if let Err(error) = super::turn_approval::post_retry_card(
                    channel,
                    thread,
                    &ambiguous_notice(),
                    &storage_key,
                    owner_turn,
                )
                .await
                {
                    tracing::error!(%error, session = %storage_key, "retry card for an ambiguous turn was not posted");
                }
            }
            return;
        }
        Resume::NotQueued => {
            notify_unqueued(pool, turn, failure, owner_turn, result).await;
            return;
        }
    };
    if let Some(channel) = turn.reply_channel.as_deref() {
        say(pool, channel, thread, &notice).await;
    }
}

/// Where the answer to a Slack message goes: its channel, in its thread.
pub fn reply_session(channel: &str, thread: Option<&str>) -> SessionKey {
    SessionKey::new(PLATFORM, None::<String>, channel, thread, "owner")
}

/// Says one line in a Slack conversation through the delivery ledger, which retries it.
pub async fn say(pool: &SqlitePool, channel: &str, thread: Option<&str>, text: &str) {
    let session = reply_session(channel, thread);
    if let Err(error) = super::reply::queue_and_post(pool, &session, text).await {
        tracing::error!(%error, channel, "a Slack line was not queued");
    }
}

/// The notice of a failed turn outside the resume ladder: nothing will answer it unless the
/// owner sends it again.
async fn notify_unqueued(
    pool: &SqlitePool,
    turn: &SessionTurn,
    failure: &str,
    owner_turn: &str,
    result: &Result<turn_outcome::TurnOutcome>,
) {
    let storage_key = turn.key.storage_key();
    match notify_ack_failure_for(pool, turn, owner_turn, result).await {
        Some(AckNotice::Queued(outbox_id)) => {
            tracing::info!(session = %storage_key, outbox_id, "ack failure notice queued");
        }
        Some(AckNotice::Duplicate) => {
            tracing::info!(session = %storage_key, "ack failure notice already sent for this turn");
        }
        Some(AckNotice::Uncertain) => {
            tracing::error!(session = %storage_key, "ack failure notice state uncertain");
        }
        None => {
            // A prompt the engine never acknowledged says that plainly; any other failure keeps
            // its own reason, which is the only thing the owner can act on.
            let notice = if failure.contains(turn_outcome::TURN_START_ACK_TIMEOUT) {
                undeliverable_notice(failure)
            } else {
                turn_outcome::owner_failure_text(failure)
            };
            if let Some(channel) = turn.reply_channel.as_deref() {
                say(pool, channel, turn.reply_thread.as_deref(), &notice).await;
            } else {
                emit_result(pool, turn, &notice, Commitments::default(), true).await;
            }
        }
    }
}

/// What became of the one owner notice for an unacknowledged turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AckNotice {
    /// This caller claimed the notice and queued it as this `chat_outbox` row.
    Queued(i64),
    /// The notice for this owner turn was already claimed (retry, resume or restart).
    Duplicate,
    /// Claimed, but the outbox row could not be written: the owner may not have been told.
    Uncertain,
}

/// Tag carried in a resume lane event body (right after [`RESUME_MARKER`]) naming the owner
/// turn being resumed, so the resumed turn shares that turn's notice claim.
const OWNER_TURN_TAG: &str = "[owner_turn=";

/// Stable identity of the owner turn this turn answers, used for the one-notice claim:
/// the admitted Slack message ts, else the owner turn a hub resume carries in its text.
/// `status_ts` itself stays reaction targeting only. `None` for a dashboard turn, which has no
/// stable per-turn value; [`run_session_turn`] then mints a `dashboard:<uuid>` id once per turn.
fn owner_turn_id(turn: &SessionTurn) -> Option<String> {
    if let Some(ts) = &turn.status_ts {
        return Some(ts.clone());
    }
    let start = turn.text.find(OWNER_TURN_TAG)? + OWNER_TURN_TAG.len();
    let rest = &turn.text[start..];
    Some(rest[..rest.find(']')?].to_owned()).filter(|id| !id.is_empty())
}

#[cfg(any(test, feature = "test-support"))]
pub async fn notify_ack_failure(
    pool: &SqlitePool,
    turn: &SessionTurn,
    result: &Result<turn_outcome::TurnOutcome>,
) -> Option<AckNotice> {
    let owner_turn = owner_turn_id(turn)?;
    notify_ack_failure_for(pool, turn, &owner_turn, result).await
}

/// Queues exactly one notice per owner turn (`owner_turn` with the session key) whose final
/// result is the engine never acknowledging the prompt. `None` when the final result is not
/// that failure (a timeout the hub's retry recovered never reaches here as a failure) or the
/// turn has no Slack reply channel.
async fn notify_ack_failure_for(
    pool: &SqlitePool,
    turn: &SessionTurn,
    owner_turn: &str,
    result: &Result<turn_outcome::TurnOutcome>,
) -> Option<AckNotice> {
    let failure = turn_outcome::attempt_failure(result)?;
    if !failure.contains(turn_outcome::TURN_START_ACK_TIMEOUT) {
        return None;
    }
    let channel = turn.reply_channel.as_ref()?;
    // The owner turn identity survives retry, resume (via the lane event) and restart.
    let turn_seq = owner_turn;
    let session_key = turn.key.storage_key();
    let now = chrono::Utc::now().to_rfc3339();
    let claimed = sqlx::query(
        "INSERT INTO turn_failure_notices(session_key, turn_seq, kind, state, created_at)
         VALUES(?, ?, 'ack_timeout', 'claimed', ?) ON CONFLICT DO NOTHING",
    )
    .bind(&session_key)
    .bind(turn_seq)
    .bind(&now)
    .execute(pool)
    .await;
    match claimed {
        Ok(done) if done.rows_affected() == 0 => return Some(AckNotice::Duplicate),
        Ok(_) => {}
        Err(error) => {
            // A failed claim does not prove the notice is unclaimed: a store that refuses the
            // claim (a trigger rejecting the insert) refuses it for a turn that is already
            // recorded too, and a row written by an earlier attempt makes this a duplicate.
            match sqlx::query_scalar::<_, String>(
                "SELECT state FROM turn_failure_notices WHERE session_key = ? AND turn_seq = ? AND kind = 'ack_timeout'",
            )
            .bind(&session_key).bind(turn_seq)
            .fetch_optional(pool).await {
                Ok(Some(_)) => return Some(AckNotice::Duplicate),
                Ok(None) => {}
                Err(check) => tracing::error!(%check, session = %session_key, "ack failure notice claim state could not be read"),
            }
            tracing::error!(%error, session = %session_key, "ack failure notice could not be claimed; owner notice uncertain");
            // Durable trace: a best-effort 'uncertain' row in the same table, so the store
            // shows this owner turn's notice as unconfirmed (never 'queued') and a later
            // attempt for the turn does not claim it afresh.
            if let Err(error) = sqlx::query(
                "INSERT INTO turn_failure_notices(session_key, turn_seq, kind, state, created_at)
                 VALUES(?, ?, 'ack_timeout', 'uncertain', ?) ON CONFLICT DO NOTHING",
            )
            .bind(&session_key)
            .bind(turn_seq)
            .bind(&now)
            .execute(pool)
            .await
            {
                tracing::error!(%error, session = %session_key, "ack failure notice uncertainty not recorded either");
            }
            return Some(AckNotice::Uncertain);
        }
    }
    let reply_key = SessionKey::new(
        "slack",
        None::<String>,
        channel,
        turn.reply_thread.clone(),
        "owner",
    )
    .storage_key();
    let notice = undeliverable_notice(&failure);
    // Several owner turns failing together would each claim a notice: the same text already
    // queued to this conversation within the window is recorded as a duplicate, not posted again.
    // The check, the outbox row and the receipt commit in one write transaction, so two
    // concurrent failures cannot both see no prior notice and both queue one.
    let queued: Result<Option<i64>> = async {
        use crate::storage::WriteTx;
        let mut tx = pool.begin_write().await?;
        let id = if crate::report_gate::recent_identical_in(&mut tx, &reply_key, &notice, crate::report_gate::IDENTICAL_WINDOW).await? {
            None
        } else {
            Some(sqlx::query("INSERT INTO chat_outbox(session_key, platform, text, created_at) VALUES(?, 'slack', ?, ?)")
                .bind(&reply_key).bind(crate::outbound_redact::redact(&notice)).bind(&now)
                .execute(&mut *tx).await?
                .last_insert_rowid())
        };
        sqlx::query(
            "UPDATE turn_failure_notices SET state=?, outbox_id=?
             WHERE session_key=? AND turn_seq=? AND kind='ack_timeout'",
        )
        .bind(if id.is_some() { "queued" } else { "duplicate" }).bind(id).bind(&session_key).bind(turn_seq)
        .execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(id)
    }
    .await;
    match queued {
        Ok(Some(id)) => Some(AckNotice::Queued(id)),
        Ok(None) => Some(AckNotice::Duplicate),
        Err(error) => {
            tracing::error!(%error, session = %session_key, "ack failure notice was not queued; owner notice uncertain");
            if let Err(error) = sqlx::query(
                "UPDATE turn_failure_notices SET state='uncertain'
                 WHERE session_key=? AND turn_seq=? AND kind='ack_timeout'",
            )
            .bind(&session_key)
            .bind(turn_seq)
            .execute(pool)
            .await
            {
                // The row stays 'claimed' with no outbox id: still visibly unconfirmed.
                tracing::error!(%error, session = %session_key, "ack failure notice uncertainty not recorded");
            }
            Some(AckNotice::Uncertain)
        }
    }
}

async fn emit_result(
    pool: &SqlitePool,
    turn: &SessionTurn,
    text: &str,
    commitments: Commitments,
    final_answer: bool,
) -> bool {
    match &turn.reply_channel {
        Some(channel) => {
            let text = outgoing_text(text);
            if text.is_empty() || turn_outcome::is_explicit_silence(&text) {
                return false;
            }
            let mut report = match delivery_report(pool, turn, &text, final_answer).await {
                Ok(report) => report,
                Err(error) => {
                    tracing::warn!(%error, "turn report source could not be resolved");
                    return false;
                }
            };
            apply_commitments(&mut report, commitments);
            let session = SessionKey::new(
                "slack",
                None::<String>,
                channel,
                turn.reply_thread.clone(),
                "owner",
            );
            if let Err(error) = crate::report_gate::consolidate_turn_report(
                pool,
                &session.storage_key(),
                &mut report,
            )
            .await
            {
                tracing::warn!(%error, "turn report comparison unavailable; preserving new report");
            }
            let deferred = report
                .turn
                .as_ref()
                .is_some_and(|context| context.opens_commitment)
                && report.salience == crate::report_gate::Salience::Internal;
            match crate::owner_alert::notify_report(pool, &session.storage_key(), &report).await {
                Ok(posted) => deferred && !posted,
                Err(error) => {
                    tracing::warn!(%error, "turn report could not be delivered");
                    false
                }
            }
        }
        None => {
            if let Err(error) =
                super::transcript::record(pool, &turn.key.storage_key(), "assistant", text).await
            {
                tracing::warn!(%error, "dashboard reply was not stored");
            }
            false
        }
    }
}

pub async fn delivery_report(
    pool: &SqlitePool,
    turn: &SessionTurn,
    text: &str,
    final_answer: bool,
) -> crate::Result<crate::report_gate::Report> {
    let mut report = turn_report(turn, text);
    // Routing identity: only the final message answers the owner's message. Its importance is
    // judged later from the content, with the phase and the request as inputs.
    report.reply_to_owner &= final_answer;
    report.turn = Some(crate::report_gate::TurnContext {
        final_answer,
        request: turn.text.clone(),
        salience_judged: false,
        delivered_in_turn: false,
        opens_commitment: false,
    });
    if report.source == "inbox" {
        if let Some(item) = report.topic_key.strip_prefix("inbox:") {
            let source: Option<(String, Option<String>)> =
                sqlx::query_as("SELECT source,author FROM inbox_items WHERE id=?")
                    .bind(item)
                    .fetch_optional(pool)
                    .await?;
            if let Some((source, author)) = source {
                report.source = source;
                report.sender = author;
            } else {
                return Err(crate::HubError::message(
                    "urgent inbox report has no source item",
                ));
            }
        }
    }
    Ok(report)
}

pub fn turn_report(turn: &SessionTurn, text: &str) -> crate::report_gate::Report {
    use crate::report_gate::{Report, Salience};
    let id = uuid::Uuid::new_v4().to_string();
    let mut report = Report::new(
        id,
        "slack_turn",
        format!(
            "turn:{}:{}",
            turn.key.storage_key(),
            turn.status_ts.as_deref().unwrap_or(&turn.text)
        ),
        Salience::Result,
        text,
    );
    // The hub's resume of an owner turn is a lane event that answers the owner's own message.
    if !turn.text.starts_with("[LANE_EVENT]") || turn.text.contains(RESUME_MARKER) {
        // Any turn that is not a hub-started lane event is the owner's own message (Slack or the
        // dashboard), so its answer is a reply the owner is waiting for.
        report.reply_to_owner = true;
        return report;
    }
    // Event identity, not model phrasing, shares a topic with the original inbox alert.
    if let Some((_, event)) = turn.text.split_once("inbox_urgent: inbox:") {
        if let Some(item) = event.split_whitespace().next() {
            report.source = "inbox".into();
            report.topic_key = format!("inbox:{item}");
            report = report.with_state(&format!("open:{item}"));
        }
    } else if let Some((_, event)) = turn.text.split_once("- kibitzer: ") {
        // Every kibitzer wake reminds the owner of the same open items: one topic per lead, so a
        // reminder is compared with the last one delivered. The factual open-items state, when
        // the lane supplies it, decides an unchanged repeat without a judgment.
        report.source = "kibitzer".into();
        report.topic_key = format!("kibitzer:open-items:{}", turn.key.storage_key());
        if let Some((state, _)) = event
            .strip_prefix("[report_state=")
            .and_then(|rest| rest.split_once(']'))
        {
            report = report.with_state(state);
        }
    } else if turn.text.contains("action_loop:") {
        report.source = "action_loop".into();
        report.salience = Salience::Action;
    }
    report
}

async fn status(turn: &SessionTurn, name: &str, add: bool) {
    if let (Some(channel), Some(ts)) = (&turn.reply_channel, &turn.status_ts) {
        react(channel, ts, name, add).await;
    }
}

/// A running turn's status message, shared by its ticker and its interim relay.
type StatusDriver = Arc<tokio::sync::Mutex<Option<super::turn_status::StatusMessage>>>;

/// The reason a status message closes with when the owner stopped the turn.
pub const STOPPED_REASON: &str = "stopped by the owner";

/// omo's status message for the owner's long turns: posted and edited on its interval while
/// the turn runs, closed by [`TurnStatus::finish`]. Shared by the omo and supervisor turns.
pub struct TurnStatus {
    driver: StatusDriver,
    ticker: tokio::task::JoinHandle<()>,
}

impl TurnStatus {
    /// `None` unless the turn replies in Slack, status messages are on and the session is the
    /// owner's lead (owner DM or home channel).
    pub fn start(
        config: &SlackTurnConfig,
        key: &SessionKey,
        channel: Option<&str>,
        thread: Option<&str>,
        text: &str,
    ) -> Option<Self> {
        let channel = channel?;
        if !super::turn_status::enabled()
            || !owner_id(config).is_some_and(|owner| super::turn_status::is_owner_lead(key, owner))
        {
            return None;
        }
        let driver = Arc::new(tokio::sync::Mutex::new(Some(
            super::turn_status::StatusMessage::new(
                &key.storage_key(),
                channel,
                thread,
                text,
                chrono::Utc::now(),
                super::turn_status::interval(),
            ),
        )));
        let ticking = driver.clone();
        let ticker = super::slack::spawn_carrying_test_api(async move {
            loop {
                let due = match ticking.lock().await.as_ref() {
                    Some(message) => message.next_due(),
                    None => return,
                };
                let wait = (due - chrono::Utc::now()).to_std().unwrap_or_default();
                tokio::time::sleep(wait).await;
                if let Some(message) = ticking.lock().await.as_mut() {
                    message.tick(chrono::Utc::now()).await;
                }
            }
        });
        Some(Self { driver, ticker })
    }

    fn driver(&self) -> StatusDriver {
        self.driver.clone()
    }

    /// Stops the ticker and closes the message with the turn's outcome. Every outcome but a
    /// stop by the owner (`Err("stopped by the owner")`) is followed by the turn's own answer
    /// or notice, so the status message is deleted then.
    pub async fn finish(self, outcome: std::result::Result<(), String>) {
        let answered = !matches!(&outcome, Err(reason) if reason == STOPPED_REASON);
        self.finish_answered(outcome, answered).await;
    }

    /// [`Self::finish`] with `answered` saying whether the turn posts its own message.
    pub async fn finish_answered(self, outcome: std::result::Result<(), String>, answered: bool) {
        self.ticker.abort();
        let _ = self.ticker.await;
        if let Some(message) = self.driver.lock().await.take() {
            message.finish(chrono::Utc::now(), outcome, answered).await;
        }
    }
}

/// How long one restricted chat turn may run.
const GUEST_TURN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// What a restricted chat turn is told about its rights.
const GUEST_RULES: &str = "You are answering somebody who is not the owner. You can only read. When a tool call is refused, name the action you did not do and say that the owner has to ask for it himself, in the language of the message.";

/// Where a guest's turn works: the route's folder, else a folder under the hub-owned workspace
/// root (whose sessions the owner-memory seed skips). Blocking file IO.
fn guest_cwd(route: Option<String>, core_folder: String) -> std::io::Result<String> {
    if let Some(folder) = route {
        return Ok(folder);
    }
    // Tests keep to the fake core's folder.
    let root = if cfg!(any(test, feature = "test-support")) {
        None
    } else {
        crate::hub_env::workspace_root()
    };
    let folder = root
        .unwrap_or_else(|| std::path::PathBuf::from(core_folder))
        .join("guests");
    std::fs::create_dir_all(&folder)?;
    Ok(folder.to_string_lossy().into_owned())
}

/// The core a restricted turn runs on.
fn turn_core() -> Option<Arc<AgentCore>> {
    #[cfg(any(test, feature = "test-support"))]
    if let Ok(core) = TEST_CORE.try_with(Arc::clone) {
        return Some(core);
    }
    core_agent::installed()
}

#[cfg(any(test, feature = "test-support"))]
tokio::task_local! {
    /// Test hook: the core restricted turns in this scope use.
    pub static TEST_CORE: Arc<AgentCore>;
}

/// Answers the guest's `turn` with why it cannot run.
async fn refuse_turn(pool: &SqlitePool, turn: &SessionTurn, reason: &str) -> String {
    let notice = match OwnerLanguage::detect(&turn.text) {
        OwnerLanguage::Korean => format!("처리할 수 없어요: {reason}"),
        OwnerLanguage::English => format!("I can't take this: {reason}"),
    };
    emit_result(pool, turn, &notice, Commitments::default(), true).await;
    status(turn, "eyes", false).await;
    status(turn, "x", true).await;
    notice
}

/// Runs one message that is not the owner's as a restricted turn: the user message and the final
/// reply land in the session transcript, the reply goes to the session's Slack thread (or the
/// dashboard), and the harness thread is kept for the next turn. Returns the final reply.
pub async fn run_session_turn(
    config: &SlackTurnConfig,
    pool: &SqlitePool,
    turn: SessionTurn,
) -> Option<String> {
    let storage_key = turn.key.storage_key();
    let lock = super::owner_turn::session_lock(&storage_key);
    let _turn = lock.lock().await;
    if let Err(error) = super::transcript::record(pool, &storage_key, "user", &turn.text).await {
        tracing::warn!(%error, "session message was not stored");
    }
    status(&turn, "eyes", true).await;
    let stored = load_state(pool, &turn.key).await;
    // A session's first Slack turn comes from ingress, which quoted the thread root already.
    let root_quoted = stored.is_none();
    let mut state = stored.unwrap_or_default();
    if state.system_prompt.is_none() {
        state.system_prompt = inherited_system_prompt(pool, &turn.key).await;
    }
    let toolsets = state.enabled_toolsets.clone().unwrap_or_default();
    let Some(core) = turn_core() else {
        return Some(refuse_turn(pool, &turn, "the supervisor core is not running").await);
    };
    let plan = match restricted::plan(&core, Unattendee::Guest, &toolsets).await {
        Ok(plan) => plan,
        Err(error) => return Some(refuse_turn(pool, &turn, &error.to_string()).await),
    };
    let route = state
        .metadata
        .get("cwd")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let core_folder = core.cwd().to_owned();
    let cwd = match crate::running_bot::spawn_blocking(move || guest_cwd(route, core_folder)).await
    {
        Ok(Ok(cwd)) => cwd,
        Ok(Err(error)) => return Some(refuse_turn(pool, &turn, &error.to_string()).await),
        Err(error) => return Some(refuse_turn(pool, &turn, &error.to_string()).await),
    };
    let plan_key = plan.key();
    // Only a thread made under the same plan is continued: it keeps what it was created with.
    let kept = state
        .metadata
        .get("guest_thread")
        .filter(|kept| kept["plan"] == plan_key.as_str())
        .and_then(|kept| kept["thread"].as_str())
        .map(str::to_owned);
    let mut request = TurnRequest {
        thread_id: kept,
        // A new thread is told its instructions with the owner's clock at this turn's start:
        // relative dates ("today", "tomorrow 09:30") are the owner's.
        system_prompt: Some(format!(
            "{}\n{GUEST_RULES}\n{}",
            with_turn_rules(state.system_prompt.as_deref()),
            owner_clock_line(chrono::Utc::now())
        )),
        // Only a channel route's explicit model pins one; otherwise the core's.
        model: state.active_model.clone(),
        toolsets: state.enabled_toolsets.clone(),
        text: turn.text.clone(),
    };
    // A thread turn sees the thread root and the bot's own latest posts there, so a reply
    // to a card or an earlier answer is read against it.
    let bot = turn
        .key
        .bot_id
        .clone()
        .or_else(|| crate::hub_env::var("SLACK_BOT_USER_ID").ok());
    let thread = if turn.reply_channel.is_some() {
        thread_context::load(&thread_context::ThreadTurn {
            key: &turn.key,
            bot: bot.as_deref(),
            answering: turn.status_ts.as_deref(),
            root_quoted,
            fresh_engine: request.thread_id.is_none(),
            engine: "",
        })
        .await
    } else {
        None
    };
    if let Some(thread) = &thread {
        request.text = format!("{}\n{}", thread.block, request.text);
    }
    // omo: cron deliveries mirrored into this session ride on the next turn as context,
    // consumed only when that turn succeeds.
    let briefings = crate::mirror::peek_pending_cron_briefings(pool, &storage_key)
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "cron briefings were not loaded");
            None
        });
    if let Some(briefings) = &briefings {
        request.text = format!("{}\n{}", briefings.text, request.text);
    }
    // Owner answers given in other threads of this conversation since its last reply, so a
    // lead turn never asks again what the owner already decided elsewhere.
    if let Some(context) = thread_replies_context(pool, &turn.key, chrono::Utc::now()).await {
        request.text = format!("{context}\n{}", request.text);
    }
    let (progress, mut interim) = tokio::sync::mpsc::unbounded_channel::<String>();
    let relay_pool = pool.clone();
    let relay_turn = turn.clone();
    // omo's report claims: `[[measure ...]]` markers never reach the user; a Slack reply's
    // claims are re-measured and corrected in its thread.
    let claim_target = turn
        .reply_channel
        .clone()
        .map(|channel| super::report_claims::Target {
            session_key: storage_key.clone(),
            channel,
            thread: turn.reply_thread.clone(),
            cwd: state
                .metadata
                .get("cwd")
                .and_then(Value::as_str)
                .map(std::path::PathBuf::from)
                .or_else(|| crate::hub_env::var_os("HOME").map(std::path::PathBuf::from))
                .unwrap_or_default(),
        });
    let claim_delay = super::report_claims::delay();
    let relay_target = claim_target.clone();
    // omo's status message for the owner's long turns. Interim progress notes edit it instead
    // of becoming messages of their own.
    let status_message = TurnStatus::start(
        config,
        &turn.key,
        turn.reply_channel.as_deref(),
        turn.reply_thread.as_deref(),
        &turn.text,
    );
    let relay_status = status_message.as_ref().map(TurnStatus::driver);
    // The latest interim text that was folded into the status message, not posted.
    let held: Arc<Mutex<Option<String>>> = Arc::default();
    let relay_held = held.clone();
    let relay = super::slack::spawn_carrying_test_api(async move {
        while let Some(text) = interim.recv().await {
            let (text, claims) = if super::report_claims::enabled() {
                super::report_claims::strip_interim(&text)
            } else {
                (text, Vec::new())
            };
            if !text.trim().is_empty() {
                relay_interim(
                    &relay_pool,
                    &relay_turn,
                    relay_status.as_ref(),
                    &relay_held,
                    &text,
                )
                .await;
            }
            if let Some(target) = &relay_target {
                super::report_claims::record_and_schedule(&relay_pool, target, claims, claim_delay)
                    .await;
            }
        }
    });
    tracing::info!(session = %storage_key, resume = request.thread_id.is_some(), "restricted session turn started");
    let started = std::time::Instant::now();
    let channel = turn.reply_channel.clone().unwrap_or_default();
    let registration = super::turns::begin(&storage_key, &channel);
    let language = OwnerLanguage::detect(&turn.text);
    let restricted_turn = |request: &TurnRequest, progress| RestrictedTurn {
        instructions: request.system_prompt.clone(),
        prompt: request.text.clone(),
        cwd: cwd.clone(),
        thread: request.thread_id.clone(),
        model: request.model.clone(),
        deadline: GUEST_TURN_TIMEOUT,
        language,
        progress: Some(progress),
        session: Some(storage_key.clone()),
    };
    // Boxed: an unboxed copy of this future on each await level overflowed a 2 MiB worker
    // stack in debug builds.
    let run = Box::pin(async {
        // Owned here so the relay ends when the turn's last sender drops.
        let progress = progress;
        let result =
            restricted::run(&core, &plan, restricted_turn(&request, progress.clone())).await;
        // A failed attempt is retried once by the hub itself, so nobody has to resend; a
        // failure after side effects continues the thread the failed run worked in.
        let Some(error) = turn_outcome::attempt_failure(&result)
            .filter(|_| turn_outcome::retry_eligible(&result))
        else {
            return result;
        };
        let mut retry = turn_outcome::retry_request(&request, &result);
        if result.is_err() && !turn_outcome::replays_unchanged(&result) {
            if let Some((thread, _)) = super::turns::thread(&storage_key) {
                retry.thread_id = Some(thread);
            }
        }
        tracing::warn!(session = %storage_key, model = ?retry.model, %error, "retrying the failed turn once");
        restricted::run(&core, &plan, restricted_turn(&retry, progress)).await
    });
    let result = super::turns::scope(storage_key.clone(), run).await;
    drop(registration);
    let _ = relay.await;
    let held = held
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .take();
    let stopped =
        matches!(&result, Err(error) if error.to_string().contains(turn_outcome::STOPPED));
    let failure = turn_outcome::attempt_failure(&result);
    if let Some(status_message) = status_message {
        let outcome = match (&failure, stopped) {
            (_, true) => Err(crate::locale::text("중단됨", "stopped")),
            (Some(error), false) => Err(error.clone()),
            (None, false) => Ok(()),
        };
        // Every turn that was not stopped posts its answer or a notice below, so its status
        // message never stays behind as a bare status post.
        status_message.finish_answered(outcome, !stopped).await;
    }
    status(&turn, "eyes", false).await;
    if stopped {
        tracing::info!(session = %storage_key, "session turn stopped by the owner");
        return None;
    }
    if let Some(failure) = failure {
        tracing::warn!(session = %storage_key, error = %failure, "session turn failed after its retry");
        // One identity for this owner turn, shared by the resume event and the notice claim.
        let owner_turn =
            owner_turn_id(&turn).unwrap_or_else(|| format!("dashboard:{}", uuid::Uuid::new_v4()));
        settle_failure(pool, &turn, &failure, &owner_turn, &result).await;
        status(&turn, "x", true).await;
        return None;
    }
    let Ok(outcome) = result else {
        return None;
    };
    // A turn that was held never read the briefings; they wait for the next one.
    if let Some(briefings) = briefings.as_ref().filter(|_| outcome.held.is_none()) {
        if let Err(error) =
            crate::mirror::mark_cron_briefings_injected(pool, &briefings.message_ids).await
        {
            tracing::warn!(%error, "cron briefings were not marked injected");
        }
    }
    if let Some(thread) = &thread {
        thread.delivered();
    }
    if outcome.thread_id.is_empty() {
        state.metadata.remove("guest_thread");
    } else {
        state.metadata.insert(
            "guest_thread".into(),
            json!({"plan": plan_key, "thread": outcome.thread_id}),
        );
    }
    if let Some(why) = &outcome.held {
        if let Err(error) = crate::spend_guard::tell_chat_unanswered(pool, &turn.key, why).await {
            tracing::warn!(%error, "the owner is not told of an unanswered message");
        }
    }
    if let Err(error) = save_state(pool, &turn.key, &state).await {
        tracing::warn!(%error, "session state was not saved");
    }
    // `attempt_failure` found no failure, so the outcome has a reply or chose silence.
    let reply = turn_outcome::final_reply(&outcome).ok().flatten();
    // A turn whose last words were an interim note folded into the status message answers
    // with that note: it is the answer, and the status message is gone.
    let reply = final_or_held(
        reply,
        held,
        turn_outcome::is_explicit_silence(&outcome.text),
    );
    let mut pending = false;
    let (reply, claims) = match reply {
        Some(text) => {
            let (clean, claims) = super::report_claims::strip_reply(&text);
            (Some(clean).filter(|clean| !clean.trim().is_empty()), claims)
        }
        None => (None, Vec::new()),
    };
    if let Some(text) = &reply {
        let commitments = track_commitments(config, pool, &turn, text).await;
        pending = emit_result(pool, &turn, text, commitments, true).await;
        if turn.reply_channel.is_some() {
            if let Err(error) =
                super::transcript::record(pool, &storage_key, "assistant", text).await
            {
                tracing::warn!(%error, "session reply was not stored");
            }
        }
    }
    if let Some(target) = &claim_target {
        super::report_claims::record_and_schedule(pool, target, claims, claim_delay).await;
    }
    // A resume that finished (with its answer or by choosing silence) ends its owner turn's ladder.
    if turn.text.contains(RESUME_MARKER) {
        if let Some(owner_turn) = owner_turn_id(&turn) {
            settle_answered(pool, &storage_key, &owner_turn).await;
        }
    }
    // A withheld promise is not a finished request: its result is still owed.
    status(
        &turn,
        if pending {
            "hourglass_flowing_sand"
        } else {
            "white_check_mark"
        },
        true,
    )
    .await;
    tracing::info!(
        session = %storage_key,
        resumed = outcome.resumed,
        elapsed_ms = started.elapsed().as_millis() as u64,
        interim = outcome.messages_delivered,
        tool_calls = outcome.tool_calls,
        approvals_allowed = outcome.approvals_allowed,
        approvals_denied = outcome.approvals_denied,
        silent = reply.is_none(),
        "session turn replied"
    );
    reply
}

/// The final answer of a turn: its reply, else (unless it chose silence) the last interim
/// note that was folded into the status message instead of being posted.
fn final_or_held(reply: Option<String>, held: Option<String>, silent: bool) -> Option<String> {
    reply.or(if silent { None } else { held })
}

/// How an interim message of a turn reaches the owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InterimRoute {
    /// A question or decision for the owner: posted through the report gate as before.
    Post,
    /// Progress: folded into the turn's status message, never a message of its own.
    Coalesce,
    /// Prose in a language the owner does not read: working narration, never shown.
    Drop,
}

/// The routing of one interim text, given its judged salience (`None` when unjudged).
fn interim_route(text: &str, salience: Option<crate::report_gate::Salience>) -> InterimRoute {
    use crate::report_gate::Salience;
    if is_foreign_interim(text) {
        return InterimRoute::Drop;
    }
    match salience {
        // An approval or choice always reaches the owner. Any other "action" is posted only
        // when it is not working narration: an unavailable judge answers "action"
        // conservatively, and narration such as "확인하겠습니다." must still fold into the status.
        Some(Salience::Decision) => InterimRoute::Post,
        Some(Salience::Action) if !crate::report_gate::is_leak(text) => InterimRoute::Post,
        _ => InterimRoute::Coalesce,
    }
}

/// True when an interim text's prose is not in the owner's language. Code spans, links and
/// identifiers (`wishket.ts`, paths, ids) are not prose and do not count.
fn is_foreign_interim(text: &str) -> bool {
    static NOT_PROSE: OnceLock<regex::Regex> = OnceLock::new();
    let not_prose = NOT_PROSE.get_or_init(|| {
        regex::Regex::new(r"`[^`]*`|<[^>\s]*>|https?://\S+|\S*\w[/._:@#=]\w\S*")
            .expect("valid prose regex")
    });
    crate::locale::current().is_foreign_prose(&not_prose.replace_all(text, " "))
}

/// The session the report gate files a Slack turn's reports under.
fn gate_session(channel: &str, turn: &SessionTurn) -> String {
    SessionKey::new(
        "slack",
        None::<String>,
        channel,
        turn.reply_thread.clone(),
        "owner",
    )
    .storage_key()
}

/// One interim message of a running turn. Foreign-language narration is dropped; an owner
/// question or decision is posted through the same gate as final reports; everything else
/// updates the turn's status message and is remembered as the turn's latest progress. A
/// dashboard session keeps every interim message in its transcript.
async fn relay_interim(
    pool: &SqlitePool,
    turn: &SessionTurn,
    status: Option<&StatusDriver>,
    held: &Mutex<Option<String>>,
    text: &str,
) {
    let text = outgoing_text(text);
    if text.is_empty() || turn_outcome::is_explicit_silence(&text) {
        return;
    }
    let Some(channel) = &turn.reply_channel else {
        if let Err(error) =
            super::transcript::record(pool, &turn.key.storage_key(), "assistant", &text).await
        {
            tracing::warn!(%error, "dashboard reply was not stored");
        }
        return;
    };
    if is_foreign_interim(&text) {
        tracing::info!(session = %turn.key.storage_key(), "interim narration not in the owner's language was not posted");
        return;
    }
    let session = gate_session(channel, turn);
    let judged = match delivery_report(pool, turn, &text, false).await {
        Ok(mut report) => {
            match crate::report_gate::consolidate_turn_report(pool, &session, &mut report).await {
                Ok(()) => Some(report),
                Err(error) => {
                    tracing::warn!(%error, "interim message was not judged; kept as progress");
                    None
                }
            }
        }
        Err(error) => {
            tracing::warn!(%error, "interim report source could not be resolved");
            None
        }
    };
    match interim_route(&text, judged.as_ref().map(|report| report.salience)) {
        InterimRoute::Post => {
            let Some(report) = judged else { return };
            *held.lock().unwrap_or_else(|poison| poison.into_inner()) = None;
            if let Err(error) = crate::owner_alert::notify_report(pool, &session, &report).await {
                tracing::warn!(%error, "interim owner question could not be delivered");
            }
        }
        InterimRoute::Coalesce => {
            *held.lock().unwrap_or_else(|poison| poison.into_inner()) = Some(text.clone());
            if let Some(status) = status {
                if let Some(message) = status.lock().await.as_mut() {
                    message.note_progress(&text, chrono::Utc::now()).await;
                }
            }
        }
        InterimRoute::Drop => {}
    }
}

/// Release delays of the hub's resumes of one owner turn, in minutes: resume `n` (from 1) is
/// released `RESUME_LADDER_MINUTES[n - 1]` after the failure that queued it. A turn is resumed
/// at most this many times; the last resume failing too ends the ladder with one notice.
pub const RESUME_LADDER_MINUTES: [i64; 5] = [5, 15, 30, 60, 120];
/// First release of a turn that failed on the model usage limit with no reset time in its error.
pub const USAGE_LIMIT_FIRST_RESUME_MINUTES: i64 = 30;
/// The longest usage-limit reset read from an error that the ladder waits for.
const USAGE_RESET_CAP_HOURS: i64 = 24;
/// Sentinel of the hub's resume of a failed turn: a failing turn that carries it is the next
/// rung of its owner turn's resume ladder.
pub const RESUME_MARKER: &str = "[hub resume]";

/// A resume of a restricted turn. It is receipted on insert so the lane dispatcher never gives
/// it to the supervisor, which holds rights the guest does not have; [`release_guest_resumes`]
/// runs it.
const GUEST_RESUME_INSERT: &str = "INSERT INTO lane_events(lane_key, lead_session_key, kind, body, created_at, release_at, source_event_id, delivered_at, delivery_reason) VALUES(NULL,?,'owner_reply_failed',?,?,?,?,?,'guest_resume_pending')";

/// Starts every guest resume due at `now`, each claimed once.
async fn release_guest_resumes(
    config: &Arc<SlackTurnConfig>,
    pool: &SqlitePool,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Vec<tokio::task::JoinHandle<()>>> {
    if crate::supervisor::owner_commands::is_stopped(pool).await? {
        return Ok(Vec::new());
    }
    let due: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT id, lead_session_key, body FROM lane_events
         WHERE kind = 'owner_reply_failed' AND delivery_reason = 'guest_resume_pending'
           AND release_at <= ? ORDER BY id",
    )
    .bind(now.to_rfc3339())
    .fetch_all(pool)
    .await?;
    let mut started = Vec::new();
    for (id, session, text) in due {
        let claimed = sqlx::query(
            "UPDATE lane_events SET delivery_reason = 'guest_resume'
             WHERE id = ? AND delivery_reason = 'guest_resume_pending'",
        )
        .bind(id)
        .execute(pool)
        .await?
        .rows_affected();
        if claimed == 0 {
            continue;
        }
        let key = SessionKey::from_storage_key(&session)
            .map_err(|error| crate::HubError::message(error.to_string()))?;
        let turn = SessionTurn {
            reply_channel: Some(key.channel_id.clone()),
            reply_thread: key.thread_id.clone(),
            status_ts: None,
            text,
            key,
        };
        let (config, pool) = (Arc::clone(config), pool.clone());
        started.push(super::slack::spawn_carrying_test_api(async move {
            run_session_turn(&config, &pool, turn).await;
        }));
    }
    Ok(started)
}

/// Lane event body that resumes a failed turn in its own conversation.
fn resume_body(turn: &SessionTurn, failure: &str, owner_turn: &str) -> String {
    let error: String = failure.chars().take(120).collect();
    let message: String = turn.text.chars().take(300).collect();
    format!(
        "{RESUME_MARKER} {OWNER_TURN_TAG}{owner_turn}] The hub could not answer the message below even after one retry ({error}). Answer it now in this conversation, continuing any work already done. Message: {message}"
    )
}

/// What became of a failed owner turn on the hub's resume ladder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Resume {
    /// Queued as resume number `attempt` of the owner turn, released after `minutes`.
    Queued { attempt: i64, minutes: i64 },
    /// The last resume failed too: the ladder ended after `attempts` resumes.
    Exhausted { attempts: i64 },
    /// The attempt ended with an unknown, possibly side-effecting outcome: recorded, never
    /// replayed by the hub, and offered to the owner as a one-tap retry.
    Ambiguous,
    /// The owner turn's ladder already ended (answered, exhausted or waiting on the owner's
    /// retry): a late failure of it says nothing more.
    Settled,
    /// Outside the ladder: a dashboard turn, a declined-approvals stop, a supervised turn (the
    /// supervisor obligations loop answers it) or a store error.
    NotQueued,
}

impl Resume {
    #[cfg(test)]
    fn queued(self) -> bool {
        matches!(self, Self::Queued { .. })
    }
}

#[cfg(test)]
async fn schedule_resume(pool: &SqlitePool, turn: &SessionTurn, failure: &str) -> Resume {
    let owner_turn = owner_turn_id(turn).unwrap_or_else(|| "test".into());
    schedule_resume_for(pool, turn, failure, &owner_turn).await
}

/// Queues the hub's next resume of a turn that failed after its in-turn retry: an owner-urgent
/// lane event for the turn's session, released after the owner turn's next ladder delay, which
/// the lane dispatcher runs as a turn in the same conversation. `owner_turn` travels in the body
/// tag (what the resumed turn sees) and in `source_event_id` as `owner-turn:<id>` (queryable
/// without parsing the body); the ladder itself lives in `owner_turn_attempts`.
async fn schedule_resume_for(
    pool: &SqlitePool,
    turn: &SessionTurn,
    failure: &str,
    owner_turn: &str,
) -> Resume {
    schedule_resume_at(pool, turn, failure, owner_turn, chrono::Utc::now()).await
}

async fn schedule_resume_at(
    pool: &SqlitePool,
    turn: &SessionTurn,
    failure: &str,
    owner_turn: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Resume {
    // Declined approvals would only be put to the owner again: never retried.
    if turn.reply_channel.is_none() || failure.contains(turn_outcome::DENIAL_LIMIT) {
        return Resume::NotQueued;
    }
    let supervised = sqlx::query_scalar::<_, i64>(
        "SELECT 1 FROM owner_answer_obligations WHERE source_message_id = ? OR source_message_id LIKE ? LIMIT 1",
    )
    .bind(owner_turn)
    .bind(format!("%/{owner_turn}"))
    .fetch_optional(pool)
    .await
    .unwrap_or_default()
    .is_some();
    if supervised {
        return Resume::NotQueued;
    }
    // An ACK timeout is the one ambiguous outcome the hub recovers from by itself: the engine
    // emitted no frame of any kind for the whole window (no ACK, no turn start, no busy), so
    // the prompt most likely never began a run. It climbs the ladder exactly like a definite
    // failure. Every other ambiguous outcome may already have produced side effects, so it is
    // recorded and only the owner can retry it.
    let recorded = if turn_outcome::is_ambiguous_failure(failure)
        && !failure.contains(turn_outcome::TURN_START_ACK_TIMEOUT)
    {
        record_ambiguous(pool, turn, failure, owner_turn, now).await
    } else {
        queue_next_resume(pool, turn, failure, owner_turn, now).await
    };
    recorded.unwrap_or_else(|error| {
        tracing::error!(%error, "the failed turn could not be put on its resume ladder");
        Resume::NotQueued
    })
}

/// The next rung for an owner turn whose `done` resumes all failed: `None` once the ladder is spent.
fn resume_delay(
    done: i64,
    failure: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<chrono::Duration> {
    let rung = chrono::Duration::minutes(*RESUME_LADDER_MINUTES.get(usize::try_from(done).ok()?)?);
    if !turn_outcome::is_usage_limit(failure) {
        return Some(rung);
    }
    Some(usage_reset_wait(failure, now).unwrap_or(if done == 0 {
        chrono::Duration::minutes(USAGE_LIMIT_FIRST_RESUME_MINUTES)
    } else {
        rung
    }))
}

/// How long until the usage limit an error names resets, when it names one within
/// [`USAGE_RESET_CAP_HOURS`]; never less than a minute, so a resume cannot spin.
fn usage_reset_wait(failure: &str, now: chrono::DateTime<chrono::Utc>) -> Option<chrono::Duration> {
    // The reset reader knows the `retry-after: <secs>` header form; provider errors also say it
    // as prose.
    let text = failure
        .to_ascii_lowercase()
        .replace("retry after", "retry-after");
    let now_ms = now.timestamp_millis();
    let wait_ms =
        crate::supervisor::health::reset_at_from_text(&text, now_ms)?.checked_sub(now_ms)?;
    let wait = chrono::Duration::milliseconds(wait_ms);
    (wait > chrono::Duration::zero() && wait <= chrono::Duration::hours(USAGE_RESET_CAP_HOURS))
        .then(|| wait.max(chrono::Duration::minutes(1)))
}

async fn queue_next_resume(
    pool: &SqlitePool,
    turn: &SessionTurn,
    failure: &str,
    owner_turn: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Resume> {
    use crate::storage::WriteTx;
    let session_key = turn.key.storage_key();
    let note: String = failure.chars().take(500).collect();
    let mut tx = pool.begin_write().await?;
    let row: Option<(i64, String)> = sqlx::query_as(
        "SELECT attempt, state FROM owner_turn_attempts WHERE session_key = ? AND owner_turn = ?",
    )
    .bind(&session_key)
    .bind(owner_turn)
    .fetch_optional(&mut *tx)
    .await?;
    let done = match row {
        Some((attempt, state)) if state == "pending" => attempt,
        Some(_) => return Ok(Resume::Settled),
        // A resume queued before this ladder existed is at least its first rung.
        None => i64::from(turn.text.contains(RESUME_MARKER)),
    };
    let Some(wait) = resume_delay(done, failure, now) else {
        sqlx::query(
            "UPDATE owner_turn_attempts SET state = 'exhausted', failure = ?, next_at = NULL
             WHERE session_key = ? AND owner_turn = ? AND state = 'pending'",
        )
        .bind(&note)
        .bind(&session_key)
        .bind(owner_turn)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        return Ok(Resume::Exhausted { attempts: done });
    };
    let release = now + wait;
    sqlx::query(
        "INSERT INTO owner_turn_attempts(owner_turn, session_key, attempt, failure, next_at, state)
         VALUES(?, ?, ?, ?, ?, 'pending')
         ON CONFLICT(session_key, owner_turn) DO UPDATE SET
           attempt = excluded.attempt, failure = excluded.failure, next_at = excluded.next_at, state = 'pending'",
    )
    .bind(owner_turn)
    .bind(&session_key)
    .bind(done + 1)
    .bind(&note)
    .bind(release.to_rfc3339())
    .execute(&mut *tx)
    .await?;
    sqlx::query(GUEST_RESUME_INSERT)
        .bind(&session_key)
        .bind(resume_body(turn, failure, owner_turn))
        .bind(now.to_rfc3339())
        .bind(release.to_rfc3339())
        .bind(format!("owner-turn:{owner_turn}"))
        .bind(now.to_rfc3339())
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Resume::Queued {
        attempt: done + 1,
        minutes: ((wait.num_seconds() + 59) / 60).max(1),
    })
}

/// Records an owner turn whose attempt ended with an unknown outcome. The lane event is
/// receipted on insert: it is the operator's record and the body the owner's retry re-queues,
/// never an event a lead turn would act on, which would replay the turn without the owner.
async fn record_ambiguous(
    pool: &SqlitePool,
    turn: &SessionTurn,
    failure: &str,
    owner_turn: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Resume> {
    use crate::storage::WriteTx;
    let session_key = turn.key.storage_key();
    let note: String = failure.chars().take(500).collect();
    let mut tx = pool.begin_write().await?;
    sqlx::query(
        "INSERT OR IGNORE INTO lane_events(lane_key, lead_session_key, kind, body, created_at, release_at, source_event_id, subject_id, state_id, wake_policy, delivered_at, delivery_reason) VALUES(NULL,?,'owner_turn_ambiguous',?,?,?,?,?,?,'wake',?,'owner_retry_card')",
    )
    .bind(&session_key)
    .bind(resume_body(turn, failure, owner_turn))
    .bind(now.to_rfc3339())
    .bind(now.to_rfc3339())
    .bind(format!("owner-turn-ambiguous:{owner_turn}"))
    .bind(format!("owner_turn_ambiguous:{owner_turn}"))
    .bind(failure)
    .bind(now.to_rfc3339())
    .execute(&mut *tx)
    .await?;
    // Only a turn still on its ladder (or not on it yet) gets the one retry card.
    let claimed = sqlx::query(
        "INSERT INTO owner_turn_attempts(owner_turn, session_key, attempt, failure, next_at, state)
         VALUES(?, ?, 0, ?, NULL, 'ambiguous')
         ON CONFLICT(session_key, owner_turn) DO UPDATE SET state = 'ambiguous', failure = excluded.failure, next_at = NULL
         WHERE owner_turn_attempts.state = 'pending'",
    )
    .bind(owner_turn)
    .bind(&session_key)
    .bind(&note)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;
    tx.commit().await?;
    Ok(if claimed {
        Resume::Ambiguous
    } else {
        Resume::Settled
    })
}

/// The owner's one-tap retry of an owner turn that ended with an unknown outcome: queues its
/// resume now as the first rung of a fresh ladder. False when the turn is not (or no longer)
/// waiting on that retry, so a second press queues nothing.
pub async fn retry_ambiguous_turn(
    pool: &SqlitePool,
    session_key: &str,
    owner_turn: &str,
) -> Result<bool> {
    use crate::storage::WriteTx;
    let now = chrono::Utc::now();
    let mut tx = pool.begin_write().await?;
    let body: Option<String> = sqlx::query_scalar(
        "SELECT body FROM lane_events WHERE kind = 'owner_turn_ambiguous' AND lead_session_key = ? AND source_event_id = ?
         ORDER BY id DESC LIMIT 1",
    )
    .bind(session_key)
    .bind(format!("owner-turn-ambiguous:{owner_turn}"))
    .fetch_optional(&mut *tx)
    .await?;
    let Some(body) = body else {
        return Ok(false);
    };
    let claimed = sqlx::query(
        "UPDATE owner_turn_attempts SET state = 'pending', attempt = 1, next_at = ?
         WHERE session_key = ? AND owner_turn = ? AND state = 'ambiguous'",
    )
    .bind(now.to_rfc3339())
    .bind(session_key)
    .bind(owner_turn)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if claimed == 0 {
        return Ok(false);
    }
    sqlx::query(GUEST_RESUME_INSERT)
        .bind(session_key)
        .bind(body)
        .bind(now.to_rfc3339())
        .bind(now.to_rfc3339())
        .bind(format!("owner-turn:{owner_turn}"))
        .bind(now.to_rfc3339())
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(true)
}

/// Ends the ladder of an owner turn whose resume finished with an answer (or chose silence).
async fn settle_answered(pool: &SqlitePool, session_key: &str, owner_turn: &str) {
    if let Err(error) = sqlx::query(
        "UPDATE owner_turn_attempts SET state = 'answered', next_at = NULL
         WHERE session_key = ? AND owner_turn = ? AND state = 'pending'",
    )
    .bind(session_key)
    .bind(owner_turn)
    .execute(pool)
    .await
    {
        tracing::warn!(%error, session = %session_key, "resumed owner turn was not marked answered");
    }
}

/// The owner's current local date and time with zone, at the head of every turn prompt.
fn owner_clock_line(now: chrono::DateTime<chrono::Utc>) -> String {
    let locale = crate::locale::current();
    format!(
        "[Owner local time: {} ({}). Resolve today, tomorrow and other relative dates against this.]",
        locale.format(now, "%A %Y-%m-%d %H:%M"),
        locale.timezone
    )
}

/// How far back a top-level conversation looks for its threads' messages.
const THREAD_CONTEXT_HOURS: i64 = 24;
const THREAD_CONTEXT_LINES: usize = 12;
const THREAD_CONTEXT_CHARS: usize = 300;

/// The latest messages of the other threads of a top-level conversation (the owner DM or the
/// home channel) within the last day: the owner's answers to questions asked there, with the
/// bot's text they answer. Every lead turn carries them, so a decision made in a thread stays
/// visible to later lead turns. `None` for a thread session or when the owner said nothing
/// in a thread.
async fn thread_replies_context(
    pool: &SqlitePool,
    key: &SessionKey,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<String> {
    if key
        .thread_id
        .as_deref()
        .is_some_and(|thread| !thread.is_empty())
    {
        return None;
    }
    let storage_key = key.storage_key();
    let since = now - chrono::Duration::hours(THREAD_CONTEXT_HOURS);
    let rows: Vec<(String, String, String)> = match sqlx::query_as(
        "SELECT session_key, role, content FROM messages
         WHERE session_key <> ? AND role IN ('user', 'assistant')
           AND julianday(created_at) > julianday(?)
         ORDER BY sequence",
    )
    .bind(&storage_key)
    .bind(since.to_rfc3339())
    .fetch_all(pool)
    .await
    {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(%error, "thread replies were not loaded for the lead turn");
            return None;
        }
    };
    let lines: Vec<String> = rows
        .into_iter()
        .filter_map(|(session, role, content)| {
            let session = SessionKey::from_storage_key(&session).ok()?;
            let thread = session
                .thread_id
                .as_deref()
                .filter(|thread| !thread.is_empty())?;
            if session.platform != key.platform || session.channel_id != key.channel_id {
                return None;
            }
            thread_context_line(thread, &role, &content)
        })
        .collect();
    thread_context(&lines)
}

fn thread_context_line(thread: &str, role: &str, content: &str) -> Option<String> {
    let text: String = content.split_whitespace().collect::<Vec<_>>().join(" ");
    let text: String = text.chars().take(THREAD_CONTEXT_CHARS).collect();
    if text.is_empty() {
        return None;
    }
    let who = if role == "user" { "owner" } else { "bot" };
    Some(format!("- thread {thread} {who}: {text}"))
}

/// The prompt block for [`thread_replies_context`]: the newest lines, oldest first.
fn thread_context(lines: &[String]) -> Option<String> {
    if !lines.iter().any(|line| line.contains(" owner: ")) {
        return None;
    }
    let newest = &lines[lines.len().saturating_sub(THREAD_CONTEXT_LINES)..];
    Some(format!(
        "[Recent messages in this conversation's threads (last 24 hours). The owner's answers there are decisions already made: do not ask them again.]\n{}",
        newest.join("\n")
    ))
}

/// How often overdue owner commitments are swept (docs/design/hub-owner-reporting.md section 5).
const COMMITMENT_SWEEP_EVERY: std::time::Duration = std::time::Duration::from_secs(600);

/// The commitment thread of a Slack reply: `channel` or `channel:thread_ts`.
fn commitment_thread_ref(channel: &str, thread: Option<&str>) -> String {
    match thread.filter(|thread| !thread.is_empty()) {
        Some(thread) => format!("{channel}:{thread}"),
        None => channel.to_owned(),
    }
}

/// The Slack channel and thread a [`commitment_thread_ref`] names.
fn split_commitment_thread_ref(thread_ref: &str) -> (&str, Option<&str>) {
    match thread_ref.split_once(':') {
        Some((channel, thread)) => (channel, Some(thread)),
        None => (thread_ref, None),
    }
}

/// The commitment ledger on a bot reply in an owner conversation ([`crate::commitments::track`]):
/// the reply closes every open promise of this conversation it delivers, and a reply that
/// promises later work opens one.
async fn track_commitments(
    config: &SlackTurnConfig,
    pool: &SqlitePool,
    turn: &SessionTurn,
    text: &str,
) -> Commitments {
    let judge = crate::judge::Judge::from_config(crate::judge::typesafe_from_env());
    let Some(owner) = owner_id(config) else {
        return Commitments::default();
    };
    match track_reply_commitments(pool, &judge, owner, turn, text, chrono::Utc::now()).await {
        Ok(commitments) => commitments,
        Err(error) => {
            tracing::warn!(%error, "commitments were not tracked for this reply");
            Commitments::default()
        }
    }
}

/// The commitment ledger step of an owner-conversation reply, shared by the live turn and the
/// report replay so both gate the same verdict.
pub async fn track_reply_commitments(
    pool: &SqlitePool,
    judge: &crate::judge::Judge,
    owner: &str,
    turn: &SessionTurn,
    text: &str,
    at: chrono::DateTime<chrono::Utc>,
) -> crate::Result<Commitments> {
    let Some(channel) = turn.reply_channel.as_deref() else {
        return Ok(Commitments::default());
    };
    // A reply to a person's own message is owed wherever it was asked (`status_ts` names that
    // admitted message); unprompted turns are tracked only in the owner's lead conversations.
    if turn.status_ts.is_none() && !super::turn_status::is_owner_lead(&turn.key, owner) {
        return Ok(Commitments::default());
    }
    let thread_ref = commitment_thread_ref(channel, turn.reply_thread.as_deref());
    // The post path returns no ts: the answered owner message names the reply, else a fresh id.
    let message_ref = match &turn.status_ts {
        Some(ts) => format!("{channel}:{ts}:reply"),
        None => format!("{channel}:{}", uuid::Uuid::new_v4()),
    };
    let tracked =
        crate::commitments::track(pool, judge, channel, &thread_ref, &message_ref, text, at)
            .await?;
    Ok(Commitments::from(&tracked))
}

/// Report lessons injected into reports nobody objected to for a week count as helped.
async fn sweep_report_lessons(pool: &SqlitePool) {
    match crate::supervisor::lessons::sweep_report_outcomes(pool, chrono::Utc::now()).await {
        Ok(0) => {}
        Ok(settled) => tracing::info!(settled, "report lessons settled helped"),
        Err(error) => tracing::warn!(%error, "report lesson sweep failed"),
    }
}

/// Posts one follow-up reply per overdue commitment in its thread.
async fn sweep_commitments(pool: &SqlitePool) {
    match crate::commitments::sweep(pool, chrono::Utc::now()).await {
        Ok(follow_ups) => {
            for follow_up in follow_ups {
                let Some(outbox_id) = follow_up.outbox_id else {
                    continue;
                };
                let (channel, thread) = split_commitment_thread_ref(&follow_up.thread_ref);
                let session = SessionKey::new("slack", None::<String>, channel, thread, "owner");
                if let Err(error) = crate::owner_alert::post_queued(
                    pool,
                    outbox_id,
                    &session.storage_key(),
                    &follow_up.body_ko,
                )
                .await
                {
                    tracing::warn!(%error, "commitment follow-up remains in the delivery outbox");
                }
            }
        }
        Err(error) => tracing::warn!(%error, "commitment sweep failed"),
    }
}

/// omo's ingress enrichment and prompt rendering for a real Slack message (synthetic turns,
/// with a `Null` event, go through as typed).
pub async fn prepare_prompt(pool: &SqlitePool, admitted: &Admitted) -> String {
    prepare_prompt_in(pool, admitted, &super::slack_ingress::attachment_dir()).await
}

/// [`prepare_prompt`] that always quotes the thread root of a reply. A supervisor conversation
/// keeps no record of which roots it saw (its first turn may have failed before the engine
/// read it), so every reply carries the message it answers. Also returns the thread root that
/// enrichment fetched, if any.
async fn prepare_supervised_prompt(
    pool: &SqlitePool,
    admitted: &Admitted,
) -> (String, Option<Value>) {
    prepare_prompt_with(
        pool,
        admitted,
        &super::slack_ingress::attachment_dir(),
        true,
    )
    .await
}

/// [`prepare_prompt`] with attachments saved under `dir`.
pub async fn prepare_prompt_in(
    pool: &SqlitePool,
    admitted: &Admitted,
    dir: &std::path::Path,
) -> String {
    prepare_prompt_with(pool, admitted, dir, false).await.0
}

/// The rendered prompt and the thread root enrichment fetched for it.
async fn prepare_prompt_with(
    pool: &SqlitePool,
    admitted: &Admitted,
    dir: &std::path::Path,
    always_root: bool,
) -> (String, Option<Value>) {
    if admitted.event.is_null() {
        return (admitted.text.clone(), None);
    }
    let mut content = admitted.text.clone();
    let mut files = admitted.files.clone();
    let root_known = !always_root && load_state(pool, &admitted.key).await.is_some();
    let root = super::slack_ingress::enrich(
        &super::slack_ingress::Enrich {
            event: &admitted.event,
            channel: &admitted.channel,
            ts: &admitted.message_ts,
            dm: admitted.dm,
            bot_user: &admitted.bot_user,
            root_known,
        },
        &mut content,
        &mut files,
    )
    .await;
    super::slack_ingress::hydrate(
        dir,
        &admitted.channel,
        &admitted.message_ts,
        &mut content,
        &mut files,
    )
    .await;
    let prompt = super::slack_ingress::render_prompt(
        &content,
        &files,
        super::slack_ingress::ts_to_datetime(&admitted.message_ts),
    );
    (prompt, root)
}

/// Takes one admitted message through the shared intake ([`super::intake`]): a reply of the
/// hub owner to a notice goes to that pane; everyone else's messages, and the owner's files
/// without text, are only deduplicated. A message with a shared block is not a pane answer.
async fn take_delivery(
    control: Option<&dyn crate::agent_control::AgentControl>,
    config: &SlackTurnConfig,
    pool: &SqlitePool,
    admitted: &Admitted,
) -> Intake {
    let shared = !super::slack_ingress::forwarded(&admitted.event)
        .0
        .is_empty();
    let message = Incoming {
        chat: admitted.channel.clone(),
        message_id: admitted.message_ts.clone(),
        sender: admitted.user.clone(),
        // `allow_bots` already decided in `admit`; a bot is never the owner's user id.
        sender_is_bot: false,
        private: admitted.dm,
        text: admitted.text.clone(),
        reply_to: reply_thread_ts(&admitted.event).map(str::to_owned),
        forwarded_from: shared.then(|| "a Slack share".to_owned()),
    };
    let owner = owner_id(config).unwrap_or_default();
    match intake(
        pool,
        control,
        &super::slack_transport::SlackChannel,
        owner,
        &message,
    )
    .await
    {
        Intake::Ignored
            if !super::intake::take(pool, PLATFORM, &message.chat, &message.message_id).await =>
        {
            Intake::Duplicate
        }
        taken => taken,
    }
}

/// Runs one admitted message and posts the reply in its thread. Returns false when the message
/// was already taken (live and backfill both see it). Afterwards the Slack cursor moves past it,
/// as omo's `advance_cursor` did, so a restart's backfill skips it.
pub async fn handle(config: &SlackTurnConfig, pool: &SqlitePool, admitted: Admitted) -> bool {
    let control = crate::sessions::live::installed();
    let control = control
        .as_ref()
        .map(|control| control.as_ref() as &dyn crate::agent_control::AgentControl);
    let taken = take_delivery(control, config, pool, &admitted).await;
    if taken == Intake::Duplicate {
        return false;
    }
    // Cut off between storing its request and releasing it: the request runs again by itself.
    let source = format!("{}/{}", admitted.channel, admitted.message_ts);
    if super::owner_turn::already_owned(pool, crate::chat::slack::PROVIDER, &source).await {
        super::intake::keep(pool, PLATFORM, &admitted.channel, &admitted.message_ts).await;
        return false;
    }
    match serde_json::to_string(&admitted) {
        Ok(payload) => {
            super::intake::hold_pending(pool, &admitted.channel, &admitted.message_ts, &payload)
                .await;
        }
        Err(error) => tracing::warn!(%error, "an inbound slack message was not held for replay"),
    }
    let cursor = (
        admitted.bot_user.clone(),
        admitted.channel.clone(),
        admitted.key.thread_id.clone().unwrap_or_default(),
        admitted.message_ts.clone(),
    );
    owner_commitment_reply(config, pool, &admitted).await;
    // Owner alert feedback ("이거 그만 보내") is handled by the bot itself, before and instead
    // of an agent turn.
    if taken != Intake::NoticeReply && !owner_report_feedback(config, pool, &admitted).await {
        Box::pin(run_admitted_turn(config, pool, admitted)).await;
    }
    let (bot, channel, thread, ts) = cursor;
    super::intake::keep(pool, PLATFORM, &channel, &ts).await;
    if !bot.is_empty() {
        // A top-level message that roots its own thread is read back from channel history.
        let roots_own = !thread.is_empty() && thread == ts;
        for thread in std::iter::once(thread.as_str()).chain(roots_own.then_some("")) {
            if let Err(error) =
                super::slack_backfill::write_cursor(pool, &bot, &channel, thread, &ts).await
            {
                tracing::debug!(%error, channel, "failed to advance Slack cursor");
            }
        }
    }
    true
}

/// The agent turn of an admitted message. One of the owner's direct commands is carried out by
/// the hub itself; every other message goes to the supervisor's message route
/// ([`super::intake::to_supervisor`]): the owner's direct messages to the default session, every
/// admitted message in a shared channel (the owner's included) to that channel's session, and
/// another person's direct messages to theirs. The route posts the reply to the message's thread.
pub async fn run_admitted_turn(config: &SlackTurnConfig, pool: &SqlitePool, admitted: Admitted) {
    let owner = is_owner(config, pool, &admitted.user).await;
    if owner {
        if let Some(reply) = Box::pin(owner_command(pool, &admitted)).await {
            let thread = admitted.reply_thread.as_deref().or(Some(&admitted.message_ts));
            say(pool, &admitted.channel, thread, &reply).await;
            return;
        }
    }
    Box::pin(submit_admitted(pool, &admitted)).await;
}

/// The owner's message when it is a command the hub carries out itself (a thread hold, a stop,
/// a setting): its reply. `None` for every other message.
async fn owner_command(pool: &SqlitePool, admitted: &Admitted) -> Option<String> {
    let principal = sender_principal(pool, admitted).await;
    let runtime = super::owner_turn::engine().map(|engine| engine.runtime());
    let thread = reply_thread_ts(&admitted.event).map(|thread| (admitted.channel.as_str(), thread));
    let held = crate::supervisor::owner_commands::hold_questions(&admitted.text);
    let reply = super::owner_turn::hub_command(
        pool,
        runtime.as_deref(),
        thread,
        Some(&principal),
        &admitted.text,
    )
    .await;
    drop(held);
    if reply.is_some() {
        // A stopped turn may have given a question back while the command was on its way.
        Box::pin(crate::supervisor::obligations::show_reopened(pool)).await;
    }
    reply
}

/// The principal the supervisor knows `admitted`'s sender by: the owner's identity principal,
/// else `slack:<team>:<user>`.
async fn sender_principal(pool: &SqlitePool, admitted: &Admitted) -> String {
    let team = super::slack_supervisor::team_of(admitted);
    match super::slack_supervisor::owner_principal(pool, team.as_deref(), &admitted.user).await {
        Some(owner) => owner,
        None => format!("slack:{}:{}", team.unwrap_or_default(), admitted.user),
    }
}

/// The sender's name as the message carries it: Slack's profile on the event, else the user id.
fn sender_name(admitted: &Admitted) -> String {
    let profile = admitted.event.get("user_profile");
    ["display_name", "real_name", "name"]
        .iter()
        .find_map(|field| {
            profile
                .and_then(|profile| profile.get(*field))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
        })
        .map_or_else(|| admitted.user.clone(), |name| format!("{name} ({})", admitted.user))
}

/// What the session reads: which conversation and thread the message is in and who sent it,
/// then the message with its Slack context.
fn labelled(admitted: &Admitted, prepared: &str) -> String {
    let place = if admitted.dm {
        "slack direct message".to_owned()
    } else {
        let thread = admitted.reply_thread.as_deref().unwrap_or(&admitted.message_ts);
        format!("slack channel {} thread {thread}", admitted.channel)
    };
    format!("[{place} | from {}]\n{prepared}", sender_name(admitted))
}

/// Hands an admitted message to the supervisor's message route and acknowledges it. The same
/// delivery again (live and backfill both saw it, or Slack redelivered it) is the same message:
/// nothing runs twice. A refusal is told in the message's thread.
async fn submit_admitted(pool: &SqlitePool, admitted: &Admitted) {
    Box::pin(hand_over(pool, admitted, false)).await;
}

/// `/omo-steer`: `admitted` is typed into the running turn of its session when its sender has
/// at least that turn's rights; else it waits as an ordinary message.
pub async fn steer_admitted(pool: &SqlitePool, admitted: Admitted) {
    Box::pin(hand_over(pool, &admitted, true)).await;
}

/// The supervisor session a Slack conversation's messages go to, as the message route names it,
/// and the principal `user` is known by there. `None` while that session does not exist yet.
async fn conversation_session(
    route: &crate::supervisor::messages::Messages,
    pool: &SqlitePool,
    admitted: &Admitted,
) -> std::result::Result<(Option<String>, String), crate::supervisor::messages::MessageError> {
    let principal = sender_principal(pool, admitted).await;
    let team = super::slack_supervisor::team_of(admitted);
    let address = if !admitted.dm {
        super::intake::channel_address(PLATFORM, team.as_deref(), &admitted.channel)
    } else if super::slack_supervisor::owner_principal(pool, team.as_deref(), &admitted.user)
        .await
        .is_some()
    {
        return Ok((
            Some(crate::supervisor::pane_session::DEFAULT_SESSION.to_owned()),
            principal,
        ));
    } else {
        format!("person:{principal}")
    };
    let session = route.sessions().by_address(&address).await?;
    Ok((session.map(|row| row.session), principal))
}

/// `/omo-stop`: stops the running turn of the supervisor session `admitted`'s conversation
/// belongs to. Only the owner and the person whose turn runs may. Returns the stopped message's
/// request id, `None` when no turn runs.
pub async fn stop_conversation(
    pool: &SqlitePool,
    admitted: &Admitted,
) -> std::result::Result<Option<String>, crate::supervisor::messages::MessageError> {
    let route = super::intake::supervisor_route()?;
    let (session, principal) = conversation_session(&route, pool, admitted).await?;
    let Some(session) = session else {
        return Ok(None);
    };
    route
        .stop(
            &session,
            &crate::supervisor::messages::SenderIn::Person(principal),
        )
        .await
}

/// [`submit_admitted`], or with `steer` typed into the session's running turn.
async fn hand_over(pool: &SqlitePool, admitted: &Admitted, steer: bool) {
    let prepared = prepare_prompt(pool, admitted).await;
    let thread = if admitted.dm {
        admitted.reply_thread.clone()
    } else {
        Some(
            admitted
                .reply_thread
                .clone()
                .unwrap_or_else(|| admitted.message_ts.clone()),
        )
    };
    let channel = (!admitted.dm).then(|| {
        let team = super::slack_supervisor::team_of(admitted);
        super::intake::channel_address(PLATFORM, team.as_deref(), &admitted.channel)
    });
    let cwd = if admitted.dm {
        Ok(None)
    } else {
        super::intake::channel_folder(pool, crate::chat::slack::PROVIDER, &admitted.channel).await
    };
    let cwd = match cwd {
        Ok(cwd) => cwd,
        Err(error) => {
            tracing::warn!(%error, "the folder of a slack channel's session was not read");
            let refused = crate::supervisor::messages::MessageError::new(
                crate::supervisor::messages::MESSAGE_STORE,
                error.to_string(),
            );
            say(pool, &admitted.channel, thread.as_deref(), &super::intake::refusal_text(&refused)).await;
            return;
        }
    };
    let message = super::intake::ToSupervisor {
        surface: crate::chat::slack::PROVIDER,
        request_id: super::intake::message_request_id(
            PLATFORM,
            &admitted.channel,
            &admitted.message_ts,
        ),
        principal: sender_principal(pool, admitted).await,
        channel,
        reply: reply_session(&admitted.channel, thread.as_deref()),
        text: labelled(admitted, &prepared),
        cwd,
    };
    let submitted = if steer {
        super::intake::steer_supervisor(message).await
    } else {
        super::intake::to_supervisor(message).await
    };
    match submitted {
        Ok(accepted) => {
            if !accepted.repeated {
                // The bot now talks in this thread: unmentioned follow-ups are admitted.
                super::slack_supervisor::persist_session(pool, &admitted.key).await;
                react(&admitted.channel, &admitted.message_ts, "eyes", true).await;
            }
        }
        Err(error) => {
            tracing::warn!(code = %error.code, message = %error.message, "a slack message was not taken by the supervisor");
            say(
                pool,
                &admitted.channel,
                thread.as_deref(),
                &super::intake::refusal_text(&error),
            )
            .await;
        }
    }
}

/// Retires the supervisor sessions of Slack people and channels this bot no longer admits: a
/// person left out of the admission, a channel now ignored or outside the allowed channels. Their
/// turns end, their credentials and panes go, and a later message starts a new session. Returns
/// the retired sessions.
pub async fn retire_removed(
    sessions: &crate::supervisor::pane_session::PaneSessions,
    config: &SlackTurnConfig,
) -> std::result::Result<Vec<String>, crate::supervisor::pane_session::SessionError> {
    use crate::supervisor::pane_session::SessionState;
    let mut retired = Vec::new();
    for row in sessions.list().await? {
        if row.state == SessionState::Retired {
            continue;
        }
        let Some(address) = row.address.as_deref() else {
            continue;
        };
        if !slack_session_removed(config, row.kind, address) {
            continue;
        }
        sessions.retire(&row.session).await?;
        retired.push(row.session);
    }
    if !retired.is_empty() {
        tracing::info!(sessions = ?retired, "retired the supervisor sessions of removed slack people and channels");
    }
    Ok(retired)
}

/// Whether the session of `kind` serving `address` belongs to a Slack person or channel
/// `config` no longer admits.
fn slack_session_removed(
    config: &SlackTurnConfig,
    kind: crate::supervisor::pane_session::SessionKind,
    address: &str,
) -> bool {
    use crate::supervisor::pane_session::SessionKind;
    match kind {
        SessionKind::Person => address
            .strip_prefix("person:slack:")
            .and_then(|rest| rest.split_once(':'))
            .is_some_and(|(_team, user)| !config.admits(user)),
        SessionKind::Channel => match SessionKey::from_storage_key(address) {
            Ok(key) if key.platform == PLATFORM => {
                let channel = key.channel_id.as_str();
                config.ignored_channels.iter().any(|id| id == channel)
                    || !(config.allowed_channels.is_empty()
                        || config.allowed_channels.iter().any(|id| id == channel))
            }
            _ => false,
        },
        SessionKind::Owner => false,
    }
}

/// The hub owner: the configured one, never just whoever is listed first beside it.
fn owner_id(config: &SlackTurnConfig) -> Option<&str> {
    config.owner.as_deref()
}

/// Whether `user` is the owner, whose turns only the supervisor answers: the hub's Slack owner
/// ([`owner_id`]), or the Slack user of a supervisor owner principal.
pub async fn is_owner(config: &SlackTurnConfig, pool: &SqlitePool, user: &str) -> bool {
    owner_id(config) == Some(user)
        || super::slack_supervisor::owner_principal(pool, None, user)
            .await
            .is_some()
}

/// The owner's reply in a thread where the bot promised later work: a promise he calls off is
/// closed so the sweeper never chases it ([`crate::commitments::owner_reply`]).
async fn owner_commitment_reply(config: &SlackTurnConfig, pool: &SqlitePool, admitted: &Admitted) {
    let Some(owner) = owner_id(config) else {
        return;
    };
    // Every thread where the bot can owe the owner an answer is covered, matching where
    // [`track_reply_commitments`] records promises.
    if admitted.user != owner {
        return;
    }
    let Some(thread) = reply_thread_ts(&admitted.event) else {
        return;
    };
    let thread_ref = commitment_thread_ref(&admitted.channel, Some(thread));
    let judge = crate::judge::Judge::from_config(crate::judge::typesafe_from_env());
    match crate::commitments::owner_reply(pool, &judge, &thread_ref, &admitted.text).await {
        Ok(closed) if !closed.is_empty() => {
            tracing::info!(count = closed.len(), "owner called off commitments");
        }
        Ok(_) => {}
        Err(error) => tracing::warn!(%error, "owner reply was not checked against commitments"),
    }
}

/// Owner alert feedback (docs/design/hub-owner-reporting.md section 3, Capture): an owner
/// message in an owner conversation that the judge reads as "stop/keep sending this kind of
/// alert" stores the rule and gets the Korean confirmation in its thread. Returns whether the
/// message was feedback, in which case no agent turn runs. A failure leaves the message to
/// the normal turn.
async fn owner_report_feedback(
    config: &SlackTurnConfig,
    pool: &SqlitePool,
    admitted: &Admitted,
) -> bool {
    let Some(owner) = owner_id(config) else {
        return false;
    };
    if admitted.user != owner || !super::turn_status::is_owner_lead(&admitted.key, owner) {
        return false;
    }
    let thread = reply_thread_ts(&admitted.event);
    let judge = crate::judge::Judge::from_config(crate::judge::typesafe_from_env());
    let held = crate::supervisor::owner_commands::hold_questions(&admitted.text);
    match crate::report_feedback::handle_owner_message(
        pool,
        &judge,
        "slack",
        &admitted.channel,
        thread,
        &admitted.text,
    )
    .await
    {
        Ok(Some(reply)) => {
            // At the top level the reply opens a thread of its own, which hides no question.
            let reply = match thread {
                Some(_) => {
                    let text = &admitted.text;
                    super::slack_supervisor::keep_question(pool, admitted, text, reply).await
                }
                None => reply,
            };
            let thread = thread.unwrap_or(admitted.message_ts.as_str());
            say(pool, &admitted.channel, Some(thread), &reply).await;
            drop(held);
            // The reply to a stop may leave out a question that a stopped turn gave back.
            Box::pin(crate::supervisor::obligations::show_reopened(pool)).await;
            true
        }
        Ok(None) => false,
        Err(error) => {
            tracing::warn!(%error, "owner report feedback was not handled; running the normal turn");
            false
        }
    }
}

/// Whether an `events_api` payload is a `reaction_added` event.
fn is_reaction(payload: &Value) -> bool {
    payload
        .get("event")
        .is_some_and(|event| str_field(event, "type") == Some("reaction_added"))
}

/// The owner's `:no_bell:` reaction on a delivered alert mutes that kind of alert and confirms
/// in the alert's thread. Other users' reactions and other reactions do nothing.
async fn owner_reaction(config: &SlackTurnConfig, pool: &SqlitePool, payload: &Value) {
    let Some(event) = payload.get("event") else {
        return;
    };
    let (Some(user), Some(reaction), Some(item)) = (
        str_field(event, "user"),
        str_field(event, "reaction"),
        event.get("item"),
    ) else {
        return;
    };
    let (Some(channel), Some(ts)) = (str_field(item, "channel"), str_field(item, "ts")) else {
        return;
    };
    if owner_id(config) != Some(user) {
        return;
    }
    let judge = crate::judge::Judge::from_config(crate::judge::typesafe_from_env());
    match crate::report_feedback::handle_reaction(pool, &judge, "slack", channel, ts, reaction)
        .await
    {
        Ok(Some(reply)) => say(pool, channel, Some(ts), &reply).await,
        Ok(None) => {}
        Err(error) => tracing::warn!(%error, "owner alert reaction was not applied"),
    }
}

/// The Slack side of the hub's delivery: every 5s it sweeps reply commitments and report
/// lessons, and posts the owner alerts queued in `chat_outbox` to their session's channel. Lane
/// events are not dispatched here: the supervisor engine (`supervisor::system_work::serve`)
/// runs them, and without an engine `system_work::serve_without_engine` relays them as received.
pub async fn serve_slack_delivery(pool: SqlitePool) {
    let mut ticks = tokio::time::interval(std::time::Duration::from_secs(5));
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_sweep: Option<std::time::Instant> = None;
    loop {
        ticks.tick().await;
        delivery_tick(&pool, &mut last_sweep).await;
        if let Some(config) = installed() {
            if let Err(error) = release_guest_resumes(&config, &pool, chrono::Utc::now()).await {
                tracing::warn!(%error, "guest resumes were not released");
            }
        }
    }
}

/// One tick of [`serve_slack_delivery`].
async fn delivery_tick(pool: &SqlitePool, last_sweep: &mut Option<std::time::Instant>) {
    if last_sweep.is_none_or(|at| at.elapsed() >= COMMITMENT_SWEEP_EVERY) {
        *last_sweep = Some(std::time::Instant::now());
        sweep_commitments(pool).await;
        sweep_report_lessons(pool).await;
    }
    if let Err(error) = super::reply::drain(
        pool,
        Some(PLATFORM),
        super::reply::OUTBOX_SETTLE,
        super::reply::OUTBOX_MAX_AGE,
    )
    .await
    {
        tracing::warn!(%error, "slack outbox was not drained");
    }
}

/// The dashboard's direct chat (omo `POST /api/sessions/{id}/chat` and the websocket
/// `message`): the owner's message runs as a turn of that session. A Slack session answers in
/// its Slack thread; a web session answers into the transcript the dashboard streams.
pub fn submit_dashboard_message(pool: &SqlitePool, key: SessionKey, text: String) -> bool {
    if installed().is_none() {
        return false;
    }
    let pool = pool.clone();
    super::slack::spawn_carrying_test_api(async move {
        run_dashboard_turn(&pool, key, text).await;
    });
    true
}

/// The owner's dashboard message as a supervisor turn: the supervisor is the owner's only
/// conversational brain, so the dashboard chat is never an omo session turn.
pub async fn run_dashboard_turn(pool: &SqlitePool, key: SessionKey, text: String) -> String {
    Box::pin(super::slack_supervisor::try_dashboard(pool, &key, &text)).await
}

/// Runs the owner's message `admitted` again: its earlier turn failed or was cut off.
pub async fn resume(pool: &SqlitePool, admitted: Admitted) {
    let Some(config) = installed() else {
        return;
    };
    Box::pin(run_admitted_turn(&config, pool, admitted)).await;
}

/// Entry from the Socket Mode frame handler. Returns false when this frame is not an event the
/// omo path takes (the caller keeps its usual handling).
pub async fn intercept(config: &Arc<SlackTurnConfig>, pool: &SqlitePool, frame: &Value) -> bool {
    if frame.get("type").and_then(Value::as_str) != Some("events_api") {
        return false;
    }
    let Some(payload) = frame.get("payload") else {
        return false;
    };
    if is_reaction(payload) {
        let (config, pool, payload) = (Arc::clone(config), pool.clone(), payload.clone());
        super::slack::spawn_carrying_test_api(async move {
            owner_reaction(&config, &pool, &payload).await;
        });
        return true;
    }
    let Some(admitted) = admit_for_hub(pool, config, payload).await else {
        return false;
    };
    crate::outbound_rate::note_owner_message(
        PLATFORM,
        &admitted.channel,
        admitted.reply_thread.as_deref(),
        &admitted.message_ts,
    );
    let (config, pool) = (Arc::clone(config), pool.clone());
    super::slack::spawn_carrying_test_api(async move {
        handle(&config, &pool, admitted).await;
    });
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn watch_admitted(text: &str) -> Admitted {
        Admitted {
            key: SessionKey::new("slack", Some("T1"), "D1", Some("100.1"), "UOWNER"),
            channel: "D1".into(),
            reply_thread: Some("100.1".into()),
            message_ts: "100.2".into(),
            user: "UOWNER".into(),
            text: text.into(),
            files: Vec::new(),
            event: json!({"channel": "D1", "ts": "100.2", "thread_ts": "100.1", "user": "UOWNER"}),
            dm: true,
            bot_user: "UBOT".into(),
        }
    }

    /// Queues one watch notice the way `post_notice` does, and returns its message ts stand-in.
    async fn post_watch_notice(
        pool: &sqlx::SqlitePool,
        channel: &str,
        ts: &str,
        target: &str,
        prompt_id: Option<&str>,
    ) {
        use crate::storage::WriteTx;
        let notice = crate::sessions::watch::Notice {
            dedupe_key: format!("q:{target}"),
            target: target.into(),
            kind: "question".into(),
            text: "❓ Proceed?".into(),
            approval: prompt_id.map(|prompt_id| crate::sessions::watch::ApprovalCard {
                session_id: target
                    .split_once(':')
                    .map(|(_, id)| id.to_owned())
                    .unwrap_or_default(),
                prompt_id: prompt_id.into(),
                screen_revision: "r9".into(),
                options: vec!["Proceed".into(), "Stop".into()],
            }),
        };
        let report = crate::report_gate::notice_report(&notice);
        let (_, id) = crate::report_gate::queue(pool, "owner", &report, false)
            .await
            .unwrap();
        let id = id.unwrap();
        let mut tx = pool.begin_write().await.unwrap();
        crate::report_feedback::bind_notice(&mut tx, "slack", &report, id, &notice)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        crate::report_feedback::posted_from_outbox(
            pool,
            id,
            &crate::chat::reply::PostedMessage {
                channel: channel.into(),
                ts: Some(ts.into()),
            },
        )
        .await
        .unwrap();
    }

    async fn answers_the_notice(
        control: &crate::agent_control::RecordingControl,
        pool: &sqlx::SqlitePool,
        admitted: &Admitted,
    ) -> bool {
        take_delivery(Some(control), &config(), pool, admitted).await == Intake::NoticeReply
    }

    #[tokio::test]
    async fn an_owner_reply_in_a_notice_thread_answers_that_pane() {
        let pool = crate::storage::memory().await.unwrap();
        post_watch_notice(&pool, "D1", "100.1", "local:pane", Some("prompt-1")).await;
        let control = crate::agent_control::RecordingControl::default();
        *control.result.lock().unwrap() = json!({
            "session": {"sessionId": "pane", "pending": {"id": "prompt-1"}, "screenRevision": "r9"}
        });
        let taken = answers_the_notice(&control, &pool, &watch_admitted("2")).await;
        assert!(taken);
        let ops = control.ops();
        assert_eq!(
            ops.len(),
            2,
            "a read then an answer, never a chat turn: {ops:?}"
        );
        match &ops[1].1 {
            crate::agent_control::AgentOp::Answer {
                session_id,
                prompt_id,
                answer,
                ..
            } => {
                assert_eq!(session_id, "pane");
                assert_eq!(prompt_id, "prompt-1");
                assert_eq!(answer, &json!({"optionIndex": 1}));
            }
            other => panic!("expected an answer, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_notice_reply_survives_the_prompt_going_away() {
        let pool = crate::storage::memory().await.unwrap();
        post_watch_notice(&pool, "D1", "100.1", "local:pane", Some("prompt-1")).await;
        // The agent answered its own prompt and moved on: no pending question is left.
        let control = crate::agent_control::RecordingControl::default();
        *control.result.lock().unwrap() = json!({"session": {"sessionId": "pane"}});
        let taken = answers_the_notice(&control, &pool, &watch_admitted("ship it")).await;
        assert!(taken);
        let ops = control.ops();
        assert!(
            matches!(&ops[1].1, crate::agent_control::AgentOp::Send { session_id, text, .. }
                if session_id == "pane" && text == "ship it"),
            "the owner's text still reaches its pane: {ops:?}"
        );
    }

    #[tokio::test]
    async fn a_reply_elsewhere_is_an_ordinary_turn() {
        let pool = crate::storage::memory().await.unwrap();
        post_watch_notice(&pool, "D1", "100.1", "local:pane", Some("prompt-1")).await;
        let control = crate::agent_control::RecordingControl::default();
        // Same channel, a thread that carried no notice.
        let mut elsewhere = watch_admitted("2");
        elsewhere.event = json!({"channel": "D1", "ts": "200.2", "thread_ts": "200.1"});
        elsewhere.channel = "D1".into();
        assert!(!answers_the_notice(&control, &pool, &elsewhere).await);
        // A stranger's reply in the notice thread is not the owner's answer.
        let mut stranger = watch_admitted("2");
        stranger.user = "UOTHER".into();
        assert!(!answers_the_notice(&control, &pool, &stranger).await);
        assert!(control.ops().is_empty());
    }

    #[tokio::test]
    async fn a_notice_that_named_no_session_says_so_instead_of_running_a_turn() {
        let pool = crate::storage::memory().await.unwrap();
        post_watch_notice(&pool, "D1", "100.1", "pane-no-machine", None).await;
        let control = crate::agent_control::RecordingControl::default();
        assert!(answers_the_notice(&control, &pool, &watch_admitted("2")).await);
        assert!(
            control.ops().is_empty(),
            "nothing is sent to a pane the notice never named"
        );
    }

    #[tokio::test]
    async fn an_ambiguous_turn_is_recorded_and_not_requeued_for_resume() {
        let pool = crate::storage::memory().await.unwrap();
        let turn = SessionTurn {
            key: SessionKey::new("slack", None::<String>, "D1", None::<String>, "U1"),
            reply_channel: Some("D1".into()),
            reply_thread: None,
            status_ts: Some("1.0".into()),
            text: "Deploy the release".into(),
        };
        let resumed = schedule_resume_for(
            &pool,
            &turn,
            turn_outcome::TRANSPORT_LOST_MID_TURN,
            "slack:D1:1.0",
        )
        .await;
        assert_eq!(resumed, Resume::Ambiguous);
        let requeued: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM lane_events WHERE kind='owner_reply_failed'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(requeued, 0);
        let recorded: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM lane_events WHERE kind='owner_turn_ambiguous'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(recorded, 1);
        // A definite failure is still queued for resume.
        assert!(schedule_resume_for(
            &pool,
            &turn,
            "mhc turn failed: model rejected",
            "slack:D1:2.0"
        )
        .await
        .queued());
    }

    #[tokio::test]
    async fn no_owner_reply_failed_event_for_a_supervised_message() {
        let pool = crate::storage::memory().await.unwrap();
        crate::supervisor::obligations::open_obligation(
            &pool,
            "slack",
            "D1",
            "slack:D1:supervised.1",
            Some("D1"),
            None,
        )
        .await
        .unwrap();
        let turn = SessionTurn {
            key: SessionKey::new("slack", None::<String>, "D1", None::<String>, "U1"),
            reply_channel: Some("D1".into()),
            reply_thread: None,
            status_ts: Some("supervised.1".into()),
            text: "Deploy the release".into(),
        };
        let resumed = schedule_resume_for(
            &pool,
            &turn,
            "mhc turn failed: model rejected",
            "slack:D1:supervised.1",
        )
        .await;
        assert_eq!(resumed, Resume::NotQueued);
        // A failed resume of the supervised message stays the supervisor's too: the ladder never
        // takes it, so the two never both answer one message.
        let resumed_again = SessionTurn {
            status_ts: None,
            text: format!("{RESUME_MARKER} {OWNER_TURN_TAG}slack:D1:supervised.1] Message: Deploy the release"),
            ..turn.clone()
        };
        assert_eq!(
            schedule_resume_for(
                &pool,
                &resumed_again,
                "mhc turn failed: model rejected",
                "slack:D1:supervised.1"
            )
            .await,
            Resume::NotQueued
        );
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM owner_turn_attempts")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rows, 0, "a supervised turn never gets a ladder row");
        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM lane_events WHERE kind='owner_reply_failed'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn direct_owner_answer_is_not_filtered_as_background_narration() {
        use crate::report_gate::{queue, Decision};
        let pool = crate::storage::memory().await.unwrap();
        let mut turn = SessionTurn {
            key: SessionKey::new("slack", None::<String>, "D1", None::<String>, "U1"),
            reply_channel: Some("D1".into()),
            reply_thread: None,
            status_ts: Some("1.0".into()),
            text: "Why did the build fail?".into(),
        };
        let text = "The build failed because the runner was offline.";
        let mut interim = delivery_report(
            &pool,
            &turn,
            &"중간 처리 내용을 확인하고 있습니다. ".repeat(30),
            false,
        )
        .await
        .unwrap();
        assert!(!interim.reply_to_owner);
        crate::report_gate::consolidate_turn_report(&pool, "owner", &mut interim)
            .await
            .unwrap();
        assert_eq!(
            queue(&pool, "owner", &interim, false).await.unwrap().0,
            Decision::Internal
        );
        let report = delivery_report(&pool, &turn, text, true).await.unwrap();
        assert_eq!(
            queue(&pool, "owner", &report, false).await.unwrap().0,
            Decision::Sent
        );
        assert_eq!(
            queue(&pool, "owner", &report, false).await.unwrap().0,
            Decision::Duplicate
        );
        let scope = crate::report_rules::scope_from_alert(
            "slack_turn",
            None,
            None,
            Some(&report.topic_key),
        );
        crate::report_rules::record(
            &pool,
            &scope,
            crate::report_rules::Effect::Mute,
            "stop",
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            queue(&pool, "owner", &report, false).await.unwrap().0,
            Decision::Muted
        );
        turn.status_ts = None;
        turn.text = "[LANE_EVENT] build finished".into();
        assert_eq!(
            queue(&pool, "owner", &turn_report(&turn, text), false)
                .await
                .unwrap()
                .0,
            Decision::Internal
        );
    }

    fn owner_turn() -> SessionTurn {
        SessionTurn {
            key: SessionKey::new("slack", None::<String>, "D1", None::<String>, "U1"),
            reply_channel: Some("D1".into()),
            reply_thread: None,
            status_ts: Some("1.0".into()),
            text: "배포가 왜 실패했는지 알려줘".into(),
        }
    }

    #[tokio::test]
    async fn a_final_that_only_opens_a_commitment_is_left_to_the_ledger() {
        use crate::report_gate::Decision;
        let pool = crate::storage::memory().await.unwrap();
        let judge = crate::judge::Judge::scripted(|purpose, _, _| match purpose {
            crate::judge::Purpose::Commitment => "promise".into(),
            _ => "none".into(),
        });
        let turn = owner_turn();
        let text = "로그를 모으는 중이에요. 결과가 나오면 바로 이어서 원인을 정리할게요.";
        let commitments = track_reply_commitments(
            &pool,
            &judge,
            &turn.key.user_id,
            &turn,
            text,
            chrono::Utc::now(),
        )
        .await
        .unwrap();
        assert!(commitments.opens);
        let mut report = delivery_report(&pool, &turn, text, true).await.unwrap();
        apply_commitments(&mut report, commitments);
        crate::report_gate::consolidate_turn_report(&pool, "owner", &mut report)
            .await
            .unwrap();
        assert_eq!(
            crate::report_gate::queue(&pool, "owner", &report, false)
                .await
                .unwrap()
                .0,
            Decision::Internal
        );
        let open: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM commitments WHERE state='open'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(open, 1);

        // An owner-facing answer that also promises more is still sent.
        let mut report = delivery_report(
            &pool,
            &turn,
            "인증서 만료가 원인이었습니다. 재배포 결과도 알려드릴게요.",
            true,
        )
        .await
        .unwrap();
        apply_commitments(
            &mut report,
            Commitments {
                fulfils: false,
                opens: true,
            },
        );
        crate::report_gate::consolidate_turn_report(&pool, "owner", &mut report)
            .await
            .unwrap();
        assert_eq!(
            crate::report_gate::queue(&pool, "owner", &report, false)
                .await
                .unwrap()
                .0,
            Decision::Sent
        );
    }

    /// The report `emit_result` hands to the gate: built, classified by code, then queued.
    async fn gated(
        pool: &SqlitePool,
        expected_salience: &'static str,
        text: &str,
        final_answer: bool,
    ) -> (crate::report_gate::Decision, Option<i64>) {
        let mut report = delivery_report(pool, &owner_turn(), text, final_answer)
            .await
            .unwrap();
        crate::report_gate::consolidate_turn_report(pool, "owner", &mut report)
            .await
            .unwrap();
        assert_eq!(report.salience.as_str(), expected_salience);
        crate::report_gate::queue(pool, "owner", &report, false)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_progress_only_final_is_suppressed_only_after_the_turn_was_received() {
        use crate::report_gate::Decision;
        let pool = crate::storage::memory().await.unwrap();
        let progress = "원인 분석을 계속 진행하고 있고, 정리되는 대로 다시 공유드리려고 합니다. 로그와 배포 기록을 차례로 살펴보는 중이며 관련 설정도 함께 비교하고 있습니다.";
        // An interim message carrying a failure/action is delivered immediately.
        let (decision, id) = gated(
            &pool,
            "action",
            "배포는 서명 인증서 만료로 실패했습니다.",
            false,
        )
        .await;
        assert_eq!(decision, Decision::Sent);
        // Admitted but not yet posted: the owner has received nothing, so the final reply is sent.
        assert_eq!(
            gated(&pool, "internal", progress, true).await.0,
            Decision::Sent
        );
        // Once the answer has a transport receipt, a final that adds only progress is suppressed
        // although it is final and replies to the owner.
        crate::chat::reply::mark_delivered(&pool, id.unwrap())
            .await
            .unwrap();
        let progress = "근거 자료를 더 모으는 작업을 이어서 진행하고 있고, 확인되는 대로 다시 공유드리려고 합니다. 추가 로그와 설정 비교도 함께 살펴보고 있습니다.";
        assert_eq!(
            gated(&pool, "internal", progress, true).await.0,
            Decision::Internal
        );

        // Without any delivered message in the turn, the owner still gets the real final reply.
        let pool = crate::storage::memory().await.unwrap();
        assert_eq!(
            gated(&pool, "internal", progress, true).await.0,
            Decision::Sent
        );
    }

    #[tokio::test]
    async fn an_action_bearing_interim_message_reaches_the_owner() {
        use crate::report_gate::Decision;
        let pool = crate::storage::memory().await.unwrap();
        let text = "배포를 계속하려면 Apple 개발자 계정에서 새 인증서를 승인해 주세요.";
        assert_eq!(gated(&pool, "action", text, false).await.0, Decision::Sent);
        // Tool wording trips the leak heuristic, but it never overrides the judged verdict.
        let tooled = "Bash(cargo test) 결과 서명 단계에서 막혔습니다. 키체인 접근을 허용해 주세요.";
        assert!(crate::report_gate::is_leak(tooled));
        let (decision, outbox) = gated(&pool, "action", tooled, false).await;
        assert_eq!(decision, Decision::Sent);
        assert!(crate::report_gate::prepare_delivery_at(
            &pool,
            outbox.unwrap(),
            chrono::Utc::now()
        )
        .await
        .unwrap()
        .is_some());
        // A pure-progress interim message is still kept internal by the same judgment.
        let progress = "인증서 상태를 확인하고 배포 로그를 다시 살펴보는 작업을 이어서 진행하고 있으며, 끝나면 정리해서 공유드리려고 합니다. 조금 더 시간이 걸릴 수 있습니다.";
        assert_eq!(
            gated(&pool, "internal", progress, false).await.0,
            Decision::Internal
        );
        // Judged tool chatter stays internal too.
        assert_eq!(
            gated(&pool, "internal", "Running Bash(cargo test) now", false)
                .await
                .0,
            Decision::Internal
        );
    }

    #[tokio::test]
    async fn the_requested_final_answer_is_sent_and_never_deferred_to_the_digest() {
        use crate::report_gate::{Decision, Salience};
        let pool = crate::storage::memory().await.unwrap();
        let text = "배포는 서명 인증서가 어제 만료되어 실패했습니다.";
        let mut report = delivery_report(&pool, &owner_turn(), text, true)
            .await
            .unwrap();
        crate::report_gate::consolidate_turn_report(&pool, "owner", &mut report)
            .await
            .unwrap();
        assert_eq!(report.salience, Salience::Result);
        assert_eq!(
            crate::report_gate::queue(&pool, "owner", &report, false)
                .await
                .unwrap()
                .0,
            Decision::Sent
        );
    }

    #[tokio::test]
    async fn deterministic_salience_classifies_turn_reports_without_a_judge() {
        use crate::report_gate::{Decision, Salience};
        let pool = crate::storage::memory().await.unwrap();
        for (text, final_answer, expected) in [
            (
                "배포를 계속하려면 새 인증서를 승인해 주세요.",
                false,
                Salience::Action,
            ),
            (
                "배포는 서명 인증서 만료로 실패했습니다.",
                true,
                Salience::Result,
            ),
        ] {
            let mut report = delivery_report(&pool, &owner_turn(), text, final_answer)
                .await
                .unwrap();
            crate::report_gate::consolidate_turn_report(&pool, "owner", &mut report)
                .await
                .unwrap();
            assert_eq!(report.salience, expected);
            assert_eq!(
                crate::report_gate::queue(&pool, "owner", &report, false)
                    .await
                    .unwrap()
                    .0,
                Decision::Sent
            );
        }
    }

    #[test]
    fn lane_reports_share_inbox_identity_and_do_not_leak_bot_work() {
        use crate::report_gate::{decide, Decision, Salience, TopicRow};
        let mut turn = SessionTurn {
            key: SessionKey::new("slack", None::<String>, "D1", None::<String>, "U1"),
            reply_channel: Some("D1".into()),
            reply_thread: None,
            status_ts: None,
            text: "[LANE_EVENT]\n- inbox_urgent: inbox:mail:1 due 2026-10-30".into(),
        };
        let report = turn_report(&turn, "인증을 갱신해 주세요.");
        assert_eq!(report.topic_key, "inbox:mail:1");
        let prior = TopicRow {
            topic_key: report.topic_key.clone(),
            last_state_hash: crate::report_gate::state_hash("open:mail:1"),
            last_sent_at: String::new(),
            salience: "action".into(),
        };
        assert_eq!(
            decide(&report, Some(&prior), None, false),
            Decision::Duplicate
        );
        turn.text = "[LANE_EVENT]\n- action_loop: [GitHub] CI failed".into();
        assert_eq!(
            turn_report(&turn, "검사가 실패했습니다.").source,
            "action_loop"
        );
        turn.text = "[LANE_EVENT]\n- action_loop: [카톡 · 봇 처리] 요청".into();
        assert_eq!(
            turn_report(&turn, "요청을 처리했습니다.").source,
            "action_loop"
        );
        turn.text = "결과를 알려줘".into();
        assert_eq!(
            turn_report(&turn, "검사를 마쳤습니다.").salience,
            Salience::Result
        );
        turn.text = "[LANE_EVENT]\n- kibitzer: [report_state=abc] {}".into();
        let first = turn_report(&turn, "서류를 제출해 주세요.");
        let prior = TopicRow {
            topic_key: first.topic_key,
            last_state_hash: first.state_hash,
            last_sent_at: String::new(),
            salience: "action".into(),
        };
        let reworded = turn_report(&turn, "신청 서류를 보내 주세요.");
        assert_eq!(
            decide(&reworded, Some(&prior), None, false),
            Decision::Duplicate
        );
        turn.text = "[LANE_EVENT]\n- kibitzer: [report_state=changed] {}".into();
        assert_eq!(
            decide(
                &turn_report(&turn, "새 신청을 확인해 주세요."),
                Some(&prior),
                None,
                false
            ),
            Decision::Sent
        );
        // A wake without the state marker still shares the lead's open-items topic, so its
        // repeat is compared with the last delivered reminder instead of passing as new.
        turn.text = "[LANE_EVENT]\n- kibitzer: {\"wake\":true}".into();
        let unmarked = turn_report(&turn, "서류를 제출해 주세요.");
        assert_eq!(
            (unmarked.source.as_str(), unmarked.topic_key.as_str()),
            ("kibitzer", prior.topic_key.as_str())
        );
    }

    fn config() -> SlackTurnConfig {
        SlackTurnConfig {
            owner: Some("UOWNER".into()),
            allowed_users: vec!["UOWNER".into()],
            free_channels: vec!["CHOME".into()],
            allowed_channels: Vec::new(),
            ignored_channels: Vec::new(),
            thread_require_mention: false,
            auto_thread: true,
            allow_bots: AllowBots::None,
            allow_all_users: false,
        }
    }

    fn payload(event: Value) -> Value {
        json!({"team_id": "T1", "authorizations": [{"user_id": "UBOT"}], "event": event})
    }

    #[test]
    fn admission_mirrors_omo_gateway() {
        let c = config();
        let home = payload(
            json!({"type":"message","user":"UOWNER","channel":"CHOME","ts":"1.1","text":"hi"}),
        );
        let a = admit(&c, &home, "UBOT", false).unwrap();
        assert_eq!(a.reply_thread.as_deref(), Some("1.1"));
        assert_eq!(a.key.storage_key(), "5:slack|2:T1|5:CHOME|3:1.1|0:|4:UBOT");
        // other users, bots, other channels without mention are ignored
        assert!(admit(
            &c,
            &payload(
                json!({"type":"message","user":"UX","channel":"CHOME","ts":"1.2","text":"hi"})
            ),
            "UBOT",
            false
        )
        .is_none());
        assert!(admit(&c, &payload(json!({"type":"message","bot_id":"B1","user":"UOWNER","channel":"CHOME","ts":"1.3","text":"hi"})), "UBOT", false).is_none());
        let other = payload(
            json!({"type":"message","user":"UOWNER","channel":"COTHER","ts":"1.4","thread_ts":"1.0","text":"hi"}),
        );
        assert!(admit(&c, &other, "UBOT", false).is_none());
        assert_eq!(
            admit(&c, &other, "UBOT", true)
                .unwrap()
                .reply_thread
                .as_deref(),
            Some("1.0")
        );
        // a mention arrives twice: the message copy is dropped, the app_mention is answered
        let mention =
            json!({"user":"UOWNER","channel":"COTHER","ts":"1.5","text":"<@UBOT> status?"});
        let mut as_message = mention.clone();
        as_message["type"] = json!("message");
        let mut as_mention = mention;
        as_mention["type"] = json!("app_mention");
        assert!(admit(&c, &payload(as_message), "UBOT", true).is_none());
        let a = admit(&c, &payload(as_mention), "UBOT", false).unwrap();
        assert_eq!(a.text, "status?");
        // a DM is answered at top level
        let dm = admit(&c, &payload(json!({"type":"message","channel_type":"im","user":"UOWNER","channel":"D1","ts":"1.6","text":"yo"})), "UBOT", false).unwrap();
        assert_eq!(dm.reply_thread, None);
        assert_eq!(dm.key.user_id, "UOWNER");
        // edits and joins are not turns
        assert!(admit(&c, &payload(json!({"type":"message","subtype":"message_changed","user":"UOWNER","channel":"CHOME","ts":"1.7","text":"x"})), "UBOT", false).is_none());
    }

    #[tokio::test]
    async fn an_unmentioned_owner_message_passes_admit() {
        // Given an allow-listed sender authenticated as the supervisor owner.
        let pool = crate::storage::memory().await.unwrap();
        crate::supervisor::ensure_identity(&pool, "slack:T1:UOWNER")
            .await
            .unwrap();
        let c = config();
        let event = payload(
            json!({"type":"message","user":"UOWNER","channel":"COTHER","ts":"8.1","text":"hi"}),
        );

        // When the owner speaks without a mention in a non-free channel.
        let admitted = admit_for_hub(&pool, &c, &event).await;

        // Then the owner reaches admission even without a known thread.
        assert!(admitted.is_some());
    }

    #[tokio::test]
    async fn owner_admission_preserves_channel_exclusions_and_sender_authentication() {
        // Given an owner identity and a non-free channel.
        let pool = crate::storage::memory().await.unwrap();
        crate::supervisor::ensure_identity(&pool, "slack:T1:UOWNER")
            .await
            .unwrap();
        let event = payload(
            json!({"type":"message","user":"UOWNER","channel":"COTHER","ts":"8.2","text":"hi"}),
        );
        let mut c = config();
        c.ignored_channels.push("COTHER".into());
        let mut scoped = config();
        scoped.allowed_channels.push("CHOME".into());
        let mut foreign = event.clone();
        foreign["event"]["user"] = json!("UOTHER");
        let mut wrong_team = event.clone();
        wrong_team["team_id"] = json!("TOTHER");

        // When each excluded or unauthenticated message is offered to hub admission.
        let results = [
            admit_for_hub(&pool, &c, &event).await,
            admit_for_hub(&pool, &scoped, &event).await,
            admit_for_hub(&pool, &config(), &foreign).await,
            admit_for_hub(&pool, &config(), &wrong_team).await,
        ];

        // Then none bypasses the existing channel or identity checks.
        assert!(results.iter().all(Option::is_none));
    }

    #[test]
    fn replies_render_like_omo_gateway() {
        let text = format!("{}\n{}", "a".repeat(3000), "b".repeat(3000));
        let parts = super::super::mrkdwn::render(&text);
        assert_eq!(parts.len(), 2);
        assert!(parts
            .iter()
            .all(|p| p.len() <= super::super::mrkdwn::MESSAGE_LIMIT));
        assert_eq!(
            super::super::mrkdwn::render("**done** see [docs](https://x.y)"),
            ["*done* see <https://x.y|docs>"]
        );
        assert_eq!(
            outgoing_text("<think>plan</think>Ok. [[measure [\"uptime\"] expect~\"up\"]]"),
            "Ok."
        );
    }

    #[test]
    fn every_thread_starts_with_the_turn_rules_and_a_leaked_handoff_is_dropped() {
        assert!(with_turn_rules(None).starts_with(TURN_RULES_MARKER));
        let persona = with_turn_rules(Some("You are wawabot."));
        assert!(persona.starts_with("You are wawabot."));
        assert_eq!(persona.matches(TURN_RULES_MARKER).count(), 1);
        assert_eq!(with_turn_rules(Some(&persona)), persona);
        assert_eq!(
            outgoing_text("Ask: x - wanted: y. For you: 사진 3장 보냈어요. Now: a. Next: b.\n\n확인은 아직이에요."),
            "사진 3장 보냈어요.\n\n확인은 아직이에요."
        );
        assert_eq!(outgoing_text("Ask me anything."), "Ask me anything.");
        assert_eq!(
            outgoing_text(
                "**Ask:** 저장 — **For you:** 15장 저장했어요. **Now:** 완료. **Next:** 없음."
            ),
            "15장 저장했어요."
        );
    }

    #[test]
    fn interim_narration_is_coalesced_and_foreign_narration_is_dropped() {
        use crate::report_gate::Salience;
        // Transcript 37, 41: English working narration never reaches a Korean owner.
        for text in [
            "I'll wait for the Wishket Google login attempt result.",
            "Now add `ensureLogin` to wishket.ts plus the price fix.",
        ] {
            assert_eq!(
                interim_route(text, Some(Salience::Action)),
                InterimRoute::Drop,
                "{text}"
            );
        }
        // Code and file names inside Korean prose do not make it foreign.
        assert!(!is_foreign_interim(
            "`wishket.ts`에 `ensureLogin`을 추가했습니다."
        ));
        // Transcript 50-60: progress notes update the status message, never post.
        for salience in [
            None,
            Some(Salience::Internal),
            Some(Salience::Fyi),
            Some(Salience::Result),
        ] {
            assert_eq!(
                interim_route("자료를 찾아보겠습니다.", salience),
                InterimRoute::Coalesce
            );
        }
        // A question or decision for the owner keeps its own message.
        assert_eq!(
            interim_route("어느 파일인지 알려 주세요.", Some(Salience::Action)),
            InterimRoute::Post
        );
        assert_eq!(
            interim_route("1번과 2번 중 골라 주세요.", Some(Salience::Decision)),
            InterimRoute::Post
        );
        crate::locale::with(crate::locale::OwnerLocale::english_utc(), || {
            assert_eq!(
                interim_route("로그인 결과를 기다리겠습니다.", None),
                InterimRoute::Drop
            );
            assert_eq!(
                interim_route("Which file do you mean?", Some(Salience::Action)),
                InterimRoute::Post
            );
        });
    }

    #[test]
    fn a_turn_whose_last_words_were_folded_into_the_status_answers_with_them() {
        assert_eq!(
            final_or_held(Some("답".into()), Some("진행".into()), false).as_deref(),
            Some("답")
        );
        assert_eq!(
            final_or_held(None, Some("결과입니다.".into()), false).as_deref(),
            Some("결과입니다.")
        );
        assert_eq!(final_or_held(None, Some("진행".into()), true), None);
    }

    #[test]
    fn every_turn_carries_the_owner_clock_and_language() {
        // 08:04 in Seoul is still the same day as a 09:30 deadline there.
        let at = chrono::DateTime::parse_from_rfc3339("2026-10-31T23:04:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let line = owner_clock_line(at);
        assert!(
            line.contains("Sunday 2026-11-01 08:04 KST (Asia/Seoul)"),
            "{line}"
        );
        assert!(with_turn_rules(None).contains("Owner language: Korean."));
        assert!(!TURN_RULES.contains("natural Korean"));
        crate::locale::with(crate::locale::OwnerLocale::english_utc(), || {
            assert!(
                owner_clock_line(at).contains("Saturday 2026-10-31 23:04 UTC"),
                "{}",
                owner_clock_line(at)
            );
            assert!(with_turn_rules(Some("persona")).contains("Owner language: English."));
        });
    }

    #[tokio::test]
    async fn a_lead_turn_sees_owner_answers_given_in_its_threads() {
        let pool = crate::storage::memory().await.unwrap();
        let lead = SessionKey::new("slack", None::<String>, "D1", None::<String>, "UOWNER");
        let thread = SessionKey::new("slack", None::<String>, "D1", Some("77.1"), "UOWNER");
        let other = SessionKey::new("slack", None::<String>, "D2", Some("5.1"), "UOWNER");
        let now = chrono::Utc::now();
        assert_eq!(thread_replies_context(&pool, &lead, now).await, None);
        super::super::transcript::record(
            &pool,
            &lead.storage_key(),
            "assistant",
            "어떻게 할지 정해 주세요. 1. 빼기 2. 두기",
        )
        .await
        .unwrap();
        super::super::transcript::record(&pool, &thread.storage_key(), "user", "1")
            .await
            .unwrap();
        super::super::transcript::record(
            &pool,
            &thread.storage_key(),
            "assistant",
            "이번 발행에서 뺐습니다.",
        )
        .await
        .unwrap();
        super::super::transcript::record(&pool, &other.storage_key(), "user", "다른 대화")
            .await
            .unwrap();
        let context = thread_replies_context(&pool, &lead, now).await.unwrap();
        assert!(
            context.contains("- thread 77.1 owner: 1\n- thread 77.1 bot: 이번 발행에서 뺐습니다."),
            "{context}"
        );
        assert!(!context.contains("다른 대화"), "{context}");
        // The context stays visible to later lead turns, not only the next one.
        super::super::transcript::record(
            &pool,
            &lead.storage_key(),
            "assistant",
            "크론은 정상입니다.",
        )
        .await
        .unwrap();
        assert!(thread_replies_context(&pool, &lead, now).await.is_some());
        // A thread session gets none, and a day later the answers have aged out.
        assert_eq!(thread_replies_context(&pool, &thread, now).await, None);
        assert_eq!(
            thread_replies_context(&pool, &lead, now + chrono::Duration::hours(25)).await,
            None
        );
    }

    #[tokio::test]
    async fn a_turn_that_failed_twice_is_resumed_by_the_hub() {
        let pool = crate::storage::memory().await.unwrap();
        let turn = owner_turn();
        assert_eq!(
            schedule_resume(&pool, &turn, "mhc turn failed: boom").await,
            Resume::Queued {
                attempt: 1,
                minutes: 5
            }
        );
        let (lead, kind, body, release): (String, String, String, String) =
            sqlx::query_as("SELECT lead_session_key, kind, body, release_at FROM lane_events")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(lead, turn.key.storage_key());
        assert_eq!(kind, "owner_reply_failed");
        assert!(
            body.starts_with(RESUME_MARKER) && body.ends_with("배포가 왜 실패했는지 알려줘"),
            "{body}"
        );
        let release = chrono::DateTime::parse_from_rfc3339(&release)
            .unwrap()
            .with_timezone(&chrono::Utc);
        assert!(
            release > chrono::Utc::now() + chrono::Duration::minutes(RESUME_LADDER_MINUTES[0] - 1)
        );
        // The resumed turn failing again climbs the ladder; a declined-approvals stop and a
        // dashboard turn are never resumed.
        let resumed = SessionTurn {
            text: format!("[LANE_EVENT]\n- owner_reply_failed: {body}"),
            ..owner_turn()
        };
        assert_eq!(
            schedule_resume(&pool, &resumed, "boom").await,
            Resume::Queued {
                attempt: 2,
                minutes: 15
            }
        );
        assert_eq!(
            schedule_resume(&pool, &turn, turn_outcome::DENIAL_LIMIT).await,
            Resume::NotQueued
        );
        let web = SessionTurn {
            reply_channel: None,
            ..owner_turn()
        };
        assert_eq!(
            schedule_resume(&pool, &web, "boom").await,
            Resume::NotQueued
        );
        let queued: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM lane_events")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(queued, 2);
    }

    #[test]
    fn with_admission_off_and_no_owner_nobody_is_admitted() {
        let mut c = config();
        c.allowed_users.clear();
        c.owner = None;
        let dm = payload(
            json!({"type":"message","channel_type":"im","user":"UOWNER","channel":"D1","ts":"1.6","text":"yo"}),
        );
        assert!(admit(&c, &dm, "UBOT", false).is_none());
    }

    #[test]
    fn sessions_of_removed_people_and_channels_are_found() {
        use crate::supervisor::pane_session::SessionKind;
        let mut c = config();
        c.allowed_users = vec!["UOWNER".into(), "UMEMBER".into()];
        c.ignored_channels = vec!["CGONE".into()];
        assert!(slack_session_removed(&c, SessionKind::Person, "person:slack:T1:USTRANGER"));
        assert!(!slack_session_removed(&c, SessionKind::Person, "person:slack:T1:UMEMBER"));
        // Another platform's person is not Slack's to judge.
        assert!(!slack_session_removed(&c, SessionKind::Person, "person:telegram:7"));
        let gone = super::super::intake::channel_address(PLATFORM, Some("T1"), "CGONE");
        let kept = super::super::intake::channel_address(PLATFORM, Some("T1"), "CHOME");
        assert!(slack_session_removed(&c, SessionKind::Channel, &gone));
        assert!(!slack_session_removed(&c, SessionKind::Channel, &kept));
        c.allowed_channels = vec!["COTHER".into()];
        assert!(slack_session_removed(&c, SessionKind::Channel, &kept));
        // Everyone admitted: nobody's direct messages are removed.
        c.allow_all_users = true;
        assert!(!slack_session_removed(&c, SessionKind::Person, "person:slack:T1:USTRANGER"));
        assert!(!slack_session_removed(&c, SessionKind::Owner, "anything"));
    }

    #[test]
    fn a_listed_person_ahead_of_the_owner_has_no_owner_rights() {
        let mut c = config();
        c.allowed_users = vec!["UFIRST".into(), "UOWNER".into()];
        assert_eq!(owner_id(&c), Some("UOWNER"));
        // Without a configured owner nobody has owner rights, and people still talk.
        c.owner = None;
        c.allow_all_users = true;
        assert_eq!(owner_id(&c), None);
        let dm = payload(
            json!({"type":"message","channel_type":"im","user":"USTRANGER","channel":"D9","ts":"1.7","text":"hi"}),
        );
        assert!(admit(&c, &dm, "UBOT", false).is_some());
    }

    fn ack_turn(ts: &str) -> SessionTurn {
        SessionTurn {
            key: SessionKey::new("slack", None::<String>, "D1", None::<String>, "U1"),
            reply_channel: Some("D1".into()),
            reply_thread: None,
            status_ts: Some(ts.into()),
            text: "deploy it".into(),
        }
    }

    fn ack_timeout() -> Result<turn_outcome::TurnOutcome> {
        Err(crate::HubError::message(
            turn_outcome::TURN_START_ACK_TIMEOUT,
        ))
    }

    async fn ack_notices(pool: &SqlitePool) -> Vec<(String, Option<i64>)> {
        sqlx::query_as("SELECT state, outbox_id FROM turn_failure_notices WHERE kind='ack_timeout'")
            .fetch_all(pool)
            .await
            .unwrap()
    }

    async fn outbox_count(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM chat_outbox")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn ack_timeout_recovered_by_the_retry_sends_no_notice() {
        let pool = crate::storage::memory().await.unwrap();
        // The hub's retry replaced the timed-out attempt with an answer: the final result is Ok.
        let recovered: Result<turn_outcome::TurnOutcome> = Ok(turn_outcome::TurnOutcome {
            thread_id: "t".into(),
            resumed: false,
            turn_id: "u".into(),
            held: None,
            text: "done".into(),
            approvals_allowed: 0,
            approvals_denied: 0,
            messages_delivered: 0,
            tool_calls: 0,
        });
        assert_eq!(
            notify_ack_failure(&pool, &ack_turn("1.0"), &recovered).await,
            None
        );
        assert!(ack_notices(&pool).await.is_empty());
        assert_eq!(outbox_count(&pool).await, 0);
    }

    #[tokio::test]
    async fn exhausted_ack_timeout_queues_exactly_one_receipted_notice() {
        let pool = crate::storage::memory().await.unwrap();
        let Some(AckNotice::Queued(id)) =
            notify_ack_failure(&pool, &ack_turn("1.0"), &ack_timeout()).await
        else {
            panic!("the exhausted ack timeout queued no notice");
        };
        assert_eq!(
            ack_notices(&pool).await,
            vec![("queued".to_owned(), Some(id))]
        );
        let text: String = sqlx::query_scalar("SELECT text FROM chat_outbox WHERE id=?")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            text,
            undeliverable_notice(turn_outcome::TURN_START_ACK_TIMEOUT)
        );
        assert_eq!(outbox_count(&pool).await, 1);
    }

    #[tokio::test]
    async fn a_reflection_busy_ack_notice_names_the_cause() {
        let pool = crate::storage::memory().await.unwrap();
        let (base, calls) = super::super::slack_web::mock::serve_scripted("UBOT", Vec::new()).await;
        let busy = format!(
            "{}: {}",
            turn_outcome::REFLECTION_BUSY,
            turn_outcome::TURN_START_ACK_TIMEOUT
        );
        let busy_result: Result<turn_outcome::TurnOutcome> =
            Err(crate::HubError::message(busy.clone()));
        // Supervised owner turns stay off the resume ladder, so their ACK timeout ends in the
        // one undeliverable notice.
        for ts in ["busy.1", "plain.1"] {
            crate::supervisor::obligations::open_obligation(
                &pool,
                "slack",
                "D1",
                ts,
                Some("D1"),
                None,
            )
            .await
            .unwrap();
        }
        super::super::slack::with_test_api(base, "xoxb-test".into(), async {
            let turn = ack_turn("busy.1");
            settle_failure(&pool, &turn, &busy, "busy.1", &busy_result).await;
            // The same owner turn failing again keeps its one notice.
            settle_failure(&pool, &turn, &busy, "busy.1", &busy_result).await;
            settle_failure(
                &pool,
                &ack_turn("plain.1"),
                turn_outcome::TURN_START_ACK_TIMEOUT,
                "plain.1",
                &ack_timeout(),
            )
            .await;
        })
        .await;
        let texts: Vec<String> = sqlx::query_scalar("SELECT text FROM chat_outbox ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
        eprintln!("QA: queued owner notices: {texts:#?}");
        assert_eq!(texts.len(), 2, "one notice per owner turn: {texts:?}");
        assert!(texts[0].contains("메모리 정리(reflection)"), "{}", texts[0]);
        assert_eq!(texts[0], undeliverable_notice(&busy));
        assert_eq!(
            texts[1],
            undeliverable_notice(turn_outcome::TURN_START_ACK_TIMEOUT)
        );
        assert!(!texts[1].contains("reflection"), "{}", texts[1]);
        assert_eq!(ack_notices(&pool).await.len(), 2);
        let posted = calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(method, _)| method == "chat.postMessage")
            .count();
        assert_eq!(posted, 0, "the notice goes through the outbox only");
        let english = crate::locale::with(crate::locale::OwnerLocale::english_utc(), || {
            undeliverable_notice(&busy)
        });
        eprintln!("QA: English owner notice: {english:?}");
        assert!(english.contains("memory reflection run"), "{english}");
        assert!(!english.contains("REFLECTION_BUSY"), "{english}");
    }

    #[tokio::test]
    async fn the_same_owner_turn_is_noticed_once() {
        let pool = crate::storage::memory().await.unwrap();
        let turn = ack_turn("1.0");
        assert!(matches!(
            notify_ack_failure(&pool, &turn, &ack_timeout()).await,
            Some(AckNotice::Queued(_))
        ));
        assert_eq!(
            notify_ack_failure(&pool, &turn, &ack_timeout()).await,
            Some(AckNotice::Duplicate)
        );
        assert_eq!(outbox_count(&pool).await, 1);
        // Another owner turn in another conversation gets its own notice.
        let elsewhere = SessionTurn {
            reply_channel: Some("D2".into()),
            ..ack_turn("2.0")
        };
        assert!(matches!(
            notify_ack_failure(&pool, &elsewhere, &ack_timeout()).await,
            Some(AckNotice::Queued(_))
        ));
        assert_eq!(outbox_count(&pool).await, 2);
    }

    #[tokio::test]
    async fn three_identical_notices_within_a_minute_queue_one_outbox_row() {
        let pool = crate::storage::memory().await.unwrap();
        // Three owner turns in one conversation fail to reach the engine together.
        assert!(matches!(
            notify_ack_failure(&pool, &ack_turn("1.0"), &ack_timeout()).await,
            Some(AckNotice::Queued(_))
        ));
        assert_eq!(
            notify_ack_failure(&pool, &ack_turn("2.0"), &ack_timeout()).await,
            Some(AckNotice::Duplicate)
        );
        assert_eq!(
            notify_ack_failure(&pool, &ack_turn("3.0"), &ack_timeout()).await,
            Some(AckNotice::Duplicate)
        );
        assert_eq!(outbox_count(&pool).await, 1);
        let states: Vec<String> = ack_notices(&pool)
            .await
            .into_iter()
            .map(|(state, _)| state)
            .collect();
        assert_eq!(
            states.iter().filter(|state| *state == "queued").count(),
            1,
            "{states:?}"
        );
        assert_eq!(
            states.iter().filter(|state| *state == "duplicate").count(),
            2,
            "{states:?}"
        );
    }

    #[tokio::test]
    async fn concurrent_ack_failures_in_one_conversation_queue_one_notice() {
        // A file store has several connections, so the two failures really race for the lock.
        let path =
            std::env::temp_dir().join(format!("ferryx-ack-race-{}.db", uuid::Uuid::new_v4()));
        let pool = crate::storage::connect(&path).await.unwrap();
        let (first, second) = (ack_turn("1.0"), ack_turn("2.0"));
        let (timeout_a, timeout_b) = (ack_timeout(), ack_timeout());
        let (a, b) = tokio::join!(
            notify_ack_failure(&pool, &first, &timeout_a),
            notify_ack_failure(&pool, &second, &timeout_b),
        );
        let outcomes = [a, b];
        assert_eq!(
            outcomes
                .iter()
                .filter(|o| matches!(o, Some(AckNotice::Queued(_))))
                .count(),
            1,
            "{outcomes:?}"
        );
        assert_eq!(
            outcomes
                .iter()
                .filter(|o| **o == Some(AckNotice::Duplicate))
                .count(),
            1,
            "{outcomes:?}"
        );
        assert_eq!(outbox_count(&pool).await, 1);
        crate::storage::close_fully(&pool).await;
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn an_unwritable_ack_notice_stays_uncertain_not_delivered() {
        let pool = crate::storage::memory().await.unwrap();
        sqlx::query("CREATE TRIGGER reject_outbox BEFORE INSERT ON chat_outbox BEGIN SELECT RAISE(ABORT, 'outbox down'); END")
            .execute(&pool).await.unwrap();
        assert_eq!(
            notify_ack_failure(&pool, &ack_turn("1.0"), &ack_timeout()).await,
            Some(AckNotice::Uncertain)
        );
        assert_eq!(
            ack_notices(&pool).await,
            vec![("uncertain".to_owned(), None)]
        );
        assert_eq!(outbox_count(&pool).await, 0);
        // A later attempt for the same turn does not paper over the uncertain state.
        assert_eq!(
            notify_ack_failure(&pool, &ack_turn("1.0"), &ack_timeout()).await,
            Some(AckNotice::Duplicate)
        );
        assert_eq!(
            ack_notices(&pool).await,
            vec![("uncertain".to_owned(), None)]
        );
    }

    #[tokio::test]
    async fn the_resumed_owner_turn_shares_the_one_ack_notice() {
        let pool = crate::storage::memory().await.unwrap();
        let turn = ack_turn("1.0");
        // An ACK timeout is the ambiguous outcome the hub re-delivers by itself: it is queued
        // on the resume lane exactly like a definite failure, so the owner is never warned
        // about a turn the hub is already repairing.
        assert!(
            schedule_resume(&pool, &turn, turn_outcome::TURN_START_ACK_TIMEOUT)
                .await
                .queued()
        );
        let (body, source, kind): (String, String, String) =
            sqlx::query_as("SELECT body, source_event_id, kind FROM lane_events")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(kind, "owner_reply_failed");
        assert_eq!(source, "owner-turn:1.0");
        // The resumed turn is the same owner turn: any notice it would raise is the same one.
        let resumed = SessionTurn {
            status_ts: None,
            text: format!("[LANE_EVENT]\n- owner_reply_failed: {body}"),
            ..turn.clone()
        };
        assert_eq!(owner_turn_id(&resumed).as_deref(), Some("1.0"));
        assert!(matches!(
            notify_ack_failure(&pool, &resumed, &ack_timeout()).await,
            Some(AckNotice::Queued(_))
        ));
        assert_eq!(
            notify_ack_failure(&pool, &resumed, &ack_timeout()).await,
            Some(AckNotice::Duplicate)
        );
        assert_eq!(outbox_count(&pool).await, 1);
        assert_eq!(ack_notices(&pool).await.len(), 1);
    }

    #[tokio::test]
    async fn a_reopened_store_still_holds_the_one_ack_notice() {
        let path =
            std::env::temp_dir().join(format!("ferryx-ack-notice-{}.db", uuid::Uuid::new_v4()));
        let pool = crate::storage::connect(&path).await.unwrap();
        let turn = ack_turn("1.0");
        assert!(
            schedule_resume(&pool, &turn, turn_outcome::TURN_START_ACK_TIMEOUT)
                .await
                .queued()
        );
        let body: String = sqlx::query_scalar("SELECT body FROM lane_events")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(matches!(
            notify_ack_failure(&pool, &turn, &ack_timeout()).await,
            Some(AckNotice::Queued(_))
        ));
        crate::storage::close_fully(&pool).await;
        let pool = crate::storage::connect(&path).await.unwrap();
        let resumed = SessionTurn {
            status_ts: None,
            text: format!("[LANE_EVENT]\n- owner_reply_failed: {body}"),
            ..turn
        };
        assert_eq!(
            notify_ack_failure(&pool, &resumed, &ack_timeout()).await,
            Some(AckNotice::Duplicate)
        );
        assert_eq!(outbox_count(&pool).await, 1);
        assert_eq!(ack_notices(&pool).await.len(), 1);
        crate::storage::close_fully(&pool).await;
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn an_unclaimable_ack_notice_leaves_a_durable_uncertain_row() {
        let pool = crate::storage::memory().await.unwrap();
        // The claim write fails; the best-effort uncertainty row is not rejected.
        sqlx::query("CREATE TRIGGER reject_claim BEFORE INSERT ON turn_failure_notices WHEN NEW.state='claimed' BEGIN SELECT RAISE(ABORT, 'claim store down'); END")
            .execute(&pool).await.unwrap();
        assert_eq!(
            notify_ack_failure(&pool, &ack_turn("1.0"), &ack_timeout()).await,
            Some(AckNotice::Uncertain)
        );
        assert_eq!(
            ack_notices(&pool).await,
            vec![("uncertain".to_owned(), None)]
        );
        assert_eq!(outbox_count(&pool).await, 0);
        // Never upgraded to delivered by a later attempt for the same owner turn.
        assert_eq!(
            notify_ack_failure(&pool, &ack_turn("1.0"), &ack_timeout()).await,
            Some(AckNotice::Duplicate)
        );
        assert_eq!(
            ack_notices(&pool).await,
            vec![("uncertain".to_owned(), None)]
        );
    }

    #[test]
    fn a_dashboard_turn_has_no_stable_owner_turn_id() {
        let web = SessionTurn {
            status_ts: None,
            text: "hi".into(),
            ..ack_turn("1.0")
        };
        assert_eq!(owner_turn_id(&web), None);
    }

    #[tokio::test]
    async fn a_queued_action_loop_event_reaches_the_engine_on_any_hub() {
        use crate::supervisor::system_work::{tests as system, SystemTurns};
        for upgraded in [false, true] {
            let pool = system::owner_pool().await;
            if upgraded {
                crate::supervisor::cutover::note_import(&pool)
                    .await
                    .unwrap();
            }
            system::queue_event(
                &pool,
                &system::dm(),
                "action_loop",
                "a routine bot-handled item",
            )
            .await;
            let (core, host, _data) = crate::supervisor::fake_core_host::core(&pool).await;
            let turns = SystemTurns::new(pool.clone(), core, system::dm());
            assert_eq!(turns.tick(chrono::Utc::now()).await.unwrap(), 1);
            turns.settled().await;
            let engine = host.messages();
            assert_eq!(engine.len(), 1, "{engine:?}");
            assert!(engine[0].contains("action_loop"), "{engine:?}");
            let open: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM lane_events WHERE delivered_at IS NULL")
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(open, 0, "the engine admitted the event");
        }
    }

    /// The Slack delivery tick never takes a lane event as a model turn: it sweeps and drains
    /// the outbox only. Lane events belong to the engine loop or, on a hub without an engine,
    /// to `system_work::relay_without_engine`.
    #[tokio::test]
    async fn the_slack_delivery_tick_takes_no_lane_event() {
        use crate::supervisor::system_work::tests as system;
        let pool = system::owner_pool().await;
        system::queue_event(&pool, &system::dm(), "cron_problem", "a cron job failed").await;
        let mut last_sweep = None;
        delivery_tick(&pool, &mut last_sweep).await;
        assert!(last_sweep.is_some(), "the sweeps ran");
        let open: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM lane_events WHERE delivered_at IS NULL")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(open, 1, "the lane_events row is left to its own loop");
    }

    fn ladder_turn(ts: &str) -> SessionTurn {
        SessionTurn {
            key: SessionKey::new("slack", Some("T1"), "CHOME", Some("100.1"), "")
                .with_bot_id("UBOT"),
            reply_channel: Some("CHOME".into()),
            reply_thread: Some("100.1".into()),
            status_ts: Some(ts.into()),
            text: "deploy it".into(),
        }
    }

    /// The resume turn the delivery loop builds from the newest queued resume, which it claims.
    async fn next_resume(pool: &SqlitePool, turn: &SessionTurn) -> SessionTurn {
        let (id, body): (i64, String) = sqlx::query_as(
            "SELECT id, body FROM lane_events WHERE delivery_reason='guest_resume_pending' ORDER BY id DESC LIMIT 1",
        )
        .fetch_one(pool).await.unwrap();
        sqlx::query("UPDATE lane_events SET delivery_reason='guest_resume' WHERE id=?")
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
        SessionTurn {
            status_ts: None,
            text: body,
            ..turn.clone()
        }
    }

    async fn ladder_row(
        pool: &SqlitePool,
        turn: &SessionTurn,
        owner_turn: &str,
    ) -> Option<(i64, String)> {
        sqlx::query_as(
            "SELECT attempt, state FROM owner_turn_attempts WHERE session_key=? AND owner_turn=?",
        )
        .bind(turn.key.storage_key())
        .bind(owner_turn)
        .fetch_optional(pool)
        .await
        .unwrap()
    }

    /// Minutes from each queued resume of `owner_turn` to its release, oldest first.
    async fn release_minutes(pool: &SqlitePool, owner_turn: &str) -> Vec<i64> {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT created_at, release_at FROM lane_events WHERE kind='owner_reply_failed' AND source_event_id=? ORDER BY id",
        )
        .bind(format!("owner-turn:{owner_turn}"))
        .fetch_all(pool).await.unwrap();
        rows.iter()
            .map(|(created, release)| {
                let at = |raw: &str| chrono::DateTime::parse_from_rfc3339(raw).unwrap();
                (at(release) - at(created)).num_minutes()
            })
            .collect()
    }

    fn posted_texts(calls: &super::super::slack_web::mock::Calls) -> Vec<String> {
        calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(method, _)| method == "chat.postMessage")
            .map(|(_, body)| body["text"].as_str().unwrap_or_default().to_owned())
            .collect()
    }

    #[tokio::test]
    async fn a_failed_resume_climbs_the_ladder_and_is_exhausted_once() {
        let pool = crate::storage::memory().await.unwrap();
        let now = chrono::Utc::now();
        let turn = ladder_turn("200.1");
        assert_eq!(
            schedule_resume_at(&pool, &turn, "mhc turn failed: boom", "200.1", now).await,
            Resume::Queued {
                attempt: 1,
                minutes: 5
            }
        );
        for (attempt, minutes) in [(2, 15), (3, 30), (4, 60), (5, 120)] {
            let resume = next_resume(&pool, &turn).await;
            assert_eq!(
                schedule_resume_at(&pool, &resume, "mhc turn failed: boom", "200.1", now).await,
                Resume::Queued { attempt, minutes }
            );
            assert_eq!(
                ladder_row(&pool, &turn, "200.1").await,
                Some((attempt, "pending".to_owned()))
            );
        }
        let last = next_resume(&pool, &turn).await;
        assert_eq!(
            schedule_resume_at(&pool, &last, "mhc turn failed: boom", "200.1", now).await,
            Resume::Exhausted { attempts: 5 }
        );
        // A repeated failure of the spent turn (a duplicate delivery) says nothing more.
        assert_eq!(
            schedule_resume_at(&pool, &last, "mhc turn failed: boom", "200.1", now).await,
            Resume::Settled
        );
        assert_eq!(
            release_minutes(&pool, "200.1").await,
            vec![5, 15, 30, 60, 120]
        );
        assert_eq!(
            ladder_row(&pool, &turn, "200.1").await,
            Some((5, "exhausted".to_owned()))
        );
        assert_eq!(exhausted_notice(5), "\u{26a0}\u{fe0f} 메시지에 답하지 못했어요. hub가 자동으로 5번 다시 시도했지만 모두 실패했어요. 잠시 뒤 다시 보내 주세요.");
    }

    #[tokio::test]
    async fn a_usage_limit_waits_for_its_reset_and_declined_approvals_are_never_queued() {
        let pool = crate::storage::memory().await.unwrap();
        let now = chrono::Utc::now();
        let turn = ladder_turn("300.1");
        assert_eq!(
            schedule_resume_at(&pool, &turn, "503 no available accounts", "300.1", now).await,
            Resume::Queued {
                attempt: 1,
                minutes: USAGE_LIMIT_FIRST_RESUME_MINUTES
            }
        );
        let resume = next_resume(&pool, &turn).await;
        assert_eq!(
            schedule_resume_at(
                &pool,
                &resume,
                "429 Too Many Requests: retry after 600",
                "300.1",
                now
            )
            .await,
            Resume::Queued {
                attempt: 2,
                minutes: 10
            }
        );
        // A reset that cannot be read (or lies beyond a day) falls back to the ladder's rung.
        let resume = next_resume(&pool, &turn).await;
        assert_eq!(
            schedule_resume_at(
                &pool,
                &resume,
                "quota exceeded, retry after 99999999999999999999",
                "300.1",
                now
            )
            .await,
            Resume::Queued {
                attempt: 3,
                minutes: 30
            }
        );
        assert_eq!(release_minutes(&pool, "300.1").await, vec![30, 10, 30]);
        let hours = ladder_turn("302.1");
        assert_eq!(
            schedule_resume_at(
                &pool,
                &hours,
                "Usage limit reached (429). Try again in 2 hours",
                "302.1",
                now
            )
            .await,
            Resume::Queued {
                attempt: 1,
                minutes: 120
            }
        );
        // The owner declined approvals: never retried, never on the ladder.
        let denied = ladder_turn("301.1");
        assert_eq!(
            schedule_resume_at(&pool, &denied, turn_outcome::DENIAL_LIMIT, "301.1", now).await,
            Resume::NotQueued
        );
        assert_eq!(ladder_row(&pool, &denied, "301.1").await, None);
        assert!(release_minutes(&pool, "301.1").await.is_empty());
    }

    #[tokio::test]
    async fn an_ambiguous_failure_posts_one_retry_card_and_queues_only_the_owners_retry() {
        let pool = crate::storage::memory().await.unwrap();
        let (base, calls) = super::super::slack_web::mock::serve_scripted("UBOT", Vec::new()).await;
        let turn = ladder_turn("400.1");
        let failed: Result<turn_outcome::TurnOutcome> = Err(crate::HubError::message(
            turn_outcome::TRANSPORT_LOST_MID_TURN,
        ));
        super::super::slack::with_test_api(base.clone(), "xoxb-test".into(), async {
            settle_failure(
                &pool,
                &turn,
                turn_outcome::TRANSPORT_LOST_MID_TURN,
                "400.1",
                &failed,
            )
            .await;
            // The same owner turn failing ambiguously again posts nothing more.
            settle_failure(
                &pool,
                &turn,
                turn_outcome::TRANSPORT_LOST_MID_TURN,
                "400.1",
                &failed,
            )
            .await;
        })
        .await;
        let cards: Vec<Value> = calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(method, _)| method == "chat.postMessage")
            .map(|(_, body)| body.clone())
            .collect();
        eprintln!("ambiguous: Slack chat.postMessage bodies: {cards:#?}");
        assert_eq!(cards.len(), 1, "one notice per owner turn: {cards:?}");
        assert_eq!(cards[0]["text"], ambiguous_notice());
        let value = cards[0]["blocks"][1]["elements"][0]["value"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            value,
            format!("omon:turn-retry:400.1|{}", turn.key.storage_key())
        );
        let lane: Vec<(String, Option<String>)> =
            sqlx::query_as("SELECT kind, delivered_at FROM lane_events ORDER BY id")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert!(
            lane.iter()
                .all(|(kind, delivered)| kind == "owner_turn_ambiguous" && delivered.is_some()),
            "the hub replays nothing and wakes no lead turn: {lane:?}"
        );
        assert_eq!(
            ladder_row(&pool, &turn, "400.1").await,
            Some((0, "ambiguous".to_owned()))
        );

        let owners = vec!["UOWNER".to_owned()];
        let click = |user: &str, value: &str| {
            json!({
                "type": "block_actions",
                "user": {"id": user},
                "channel": {"id": "CHOME"},
                "container": {"message_ts": "1700000000.000001", "channel_id": "CHOME"},
                "actions": [{"action_id": "omon:turn-retry", "value": value}],
            })
        };
        super::super::slack::with_test_api(base, "xoxb-test".into(), async {
            // A stranger, a malformed value and a value of another card queue nothing.
            assert!(
                super::super::turn_approval::handle_retry_click(
                    &pool,
                    &click("USTRANGER", value.as_str()),
                    &owners
                )
                .await
            );
            assert!(
                super::super::turn_approval::handle_retry_click(
                    &pool,
                    &click("UOWNER", "omon:turn-retry:garbage"),
                    &owners
                )
                .await
            );
            assert!(
                !super::super::turn_approval::handle_retry_click(
                    &pool,
                    &click("UOWNER", "omon:approval:x:once"),
                    &owners
                )
                .await
            );
            assert_eq!(release_minutes(&pool, "400.1").await, Vec::<i64>::new());
            // The owner's press queues the resume now; a second press is stale.
            assert!(
                super::super::turn_approval::handle_retry_click(
                    &pool,
                    &click("UOWNER", value.as_str()),
                    &owners
                )
                .await
            );
            assert!(
                super::super::turn_approval::handle_retry_click(
                    &pool,
                    &click("UOWNER", value.as_str()),
                    &owners
                )
                .await
            );
        })
        .await;
        assert_eq!(release_minutes(&pool, "400.1").await, vec![0]);
        assert_eq!(
            ladder_row(&pool, &turn, "400.1").await,
            Some((1, "pending".to_owned()))
        );
        let updates: Vec<String> = calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(method, _)| method == "chat.update")
            .map(|(_, body)| body["text"].as_str().unwrap_or_default().to_owned())
            .collect();
        eprintln!("ambiguous: Slack chat.update texts after the presses: {updates:#?}");
        assert_eq!(updates.len(), 2, "{updates:?}");
        assert!(updates[0].contains("<@UOWNER>"), "{updates:?}");
        assert_eq!(updates[1], super::super::turn_approval::stale_retry());
    }

    use crate::supervisor::fake_core_host::{core_on, DataDir, FakeCoreHost};

    type FakeCore = (Arc<AgentCore>, Arc<FakeCoreHost>, DataDir);

    async fn guest_core(pool: &SqlitePool) -> FakeCore {
        core_on(pool, "omo-compatible").await
    }

    async fn guest_turn(core: &FakeCore, pool: &SqlitePool, turn: SessionTurn) -> Option<String> {
        TEST_CORE
            .scope(core.0.clone(), run_session_turn(&config(), pool, turn))
            .await
    }

    /// The harness fails the turn and its first resume, then answers the second resume. The
    /// sender hears one line, then the answer, and every run is restricted.
    #[tokio::test]
    async fn a_turn_failing_twice_then_answering_is_told_once() {
        let pool = crate::storage::memory().await.unwrap();
        let failing = guest_core(&pool).await;
        failing.1.fail_runs();
        let answering = guest_core(&pool).await;
        answering.1.reply("deploy it", "배포 끝났어요");
        let (base, calls) = super::super::slack_web::mock::serve_scripted("UBOT", Vec::new()).await;
        let turn = ladder_turn("500.1");
        let replies = super::super::slack::with_test_api(base, "xoxb-test".into(), async {
            let first = guest_turn(&failing, &pool, turn.clone()).await;
            let resumed = next_resume(&pool, &turn).await;
            let second = guest_turn(&failing, &pool, resumed).await;
            let resumed = next_resume(&pool, &turn).await;
            let third = guest_turn(&answering, &pool, resumed).await;
            [first, second, third]
        })
        .await;
        assert_eq!(replies, [None, None, Some("배포 끝났어요".to_owned())]);
        let posts = posted_texts(&calls);
        let notices = posts
            .iter()
            .filter(|text| text.contains('\u{26a0}'))
            .count();
        assert_eq!(notices, 1, "{posts:?}");
        assert_eq!(
            ladder_row(&pool, &turn, "500.1").await,
            Some((2, "answered".to_owned()))
        );
        let runs = answering.1.runs();
        assert!(runs.iter().all(|run| run.servers == 0));
        assert_eq!(runs[0].request.permission.as_deref(), Some("read-only"));
    }

    #[tokio::test]
    async fn a_turn_failing_every_resume_ends_with_one_closing_notice() {
        let pool = crate::storage::memory().await.unwrap();
        let failing = guest_core(&pool).await;
        failing.1.fail_runs();
        let (base, calls) = super::super::slack_web::mock::serve_scripted("UBOT", Vec::new()).await;
        let turn = ladder_turn("600.1");
        super::super::slack::with_test_api(base, "xoxb-test".into(), async {
            guest_turn(&failing, &pool, turn.clone()).await;
            for _ in 0..RESUME_LADDER_MINUTES.len() {
                let resumed = next_resume(&pool, &turn).await;
                guest_turn(&failing, &pool, resumed).await;
            }
        })
        .await;
        let posts = posted_texts(&calls);
        let notices = posts
            .iter()
            .filter(|text| text.contains('\u{26a0}'))
            .count();
        assert_eq!(notices, 2, "{posts:?}");
        assert_eq!(
            release_minutes(&pool, "600.1").await,
            vec![5, 15, 30, 60, 120]
        );
        assert_eq!(
            ladder_row(&pool, &turn, "600.1").await,
            Some((5, "exhausted".to_owned()))
        );
    }

    #[tokio::test]
    async fn a_due_guest_resume_is_released_once_and_never_to_the_dispatcher() {
        let pool = crate::storage::memory().await.unwrap();
        let now = chrono::Utc::now();
        let turn = ladder_turn("700.1");
        assert!(schedule_resume_at(&pool, &turn, "boom", "700.1", now)
            .await
            .queued());
        let open: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM lane_events WHERE delivered_at IS NULL")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(open, 0, "no supervisor turn may take it");
        let (base, _calls) =
            super::super::slack_web::mock::serve_scripted("UBOT", Vec::new()).await;
        let config = Arc::new(config());
        let due = now + chrono::Duration::minutes(RESUME_LADDER_MINUTES[0]);
        let early = release_guest_resumes(&config, &pool, now).await.unwrap();
        assert!(early.is_empty());
        super::super::slack::with_test_api(base, "xoxb-test".into(), async {
            let first = release_guest_resumes(&config, &pool, due).await.unwrap();
            assert_eq!(first.len(), 1);
            for task in first {
                task.await.unwrap();
            }
        })
        .await;
        let again = release_guest_resumes(&config, &pool, due).await.unwrap();
        assert!(again.is_empty());
    }

    /// Nothing answers a held message later, so the owner's line about it outlives the next answer.
    #[tokio::test]
    async fn an_unanswered_message_is_told_although_the_next_one_is_answered() {
        use crate::supervisor::usage_limits::{set_limit, use_up_today, Scope};
        let pool = crate::storage::memory().await.unwrap();
        let core = guest_core(&pool).await;
        core.1.reply("deploy it", "done");
        let (base, _calls) =
            super::super::slack_web::mock::serve_scripted("UBOT", Vec::new()).await;
        super::super::slack::with_test_api(base, "xoxb-test".into(), async {
            use_up_today(&pool).await;
            guest_turn(&core, &pool, ladder_turn("900.1")).await;
            assert!(core.1.runs().is_empty());
            set_limit(&pool, Scope::Day, None).await.unwrap();
            guest_turn(&core, &pool, ladder_turn("900.2")).await;
            assert_eq!(core.1.runs().len(), 1);
        })
        .await;
        let lines = crate::spend_guard::waiting_notices(&pool).await.unwrap();
        let chats = lines
            .iter()
            .filter(|(key, _)| key.starts_with("held-chat:"));
        assert_eq!(chats.count(), 1, "{lines:?}");
    }

    #[tokio::test]
    async fn a_guest_on_an_unproven_harness_is_refused_with_the_reason() {
        let pool = crate::storage::memory().await.unwrap();
        let unproven = core_on(&pool, "codex").await;
        let (base, _calls) =
            super::super::slack_web::mock::serve_scripted("UBOT", Vec::new()).await;
        let reply = super::super::slack::with_test_api(
            base,
            "xoxb-test".into(),
            guest_turn(&unproven, &pool, ladder_turn("800.1")),
        )
        .await;
        assert!(reply.unwrap().contains("codex"));
        assert!(unproven.1.runs().is_empty());
    }
}
