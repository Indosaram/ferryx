//! Slack message → the supervisor's message route → threaded Slack reply. Every admitted
//! person's message goes to the route ([`super::intake::to_supervisor`]): the owner's direct
//! messages to his default session, another person's to their own session, a channel message to
//! that channel's session. The route posts the reply in the message's thread.
//!
//! Admission mirrors omo-gateway's `map_event`: only allowed users (`SLACK_ALLOWED_USERS` and
//! the configured hub owner; with neither, nobody); DMs always; in channels, an `app_mention`, any message in a
//! free-response channel (`SLACK_HOME_CHANNEL`, `SLACK_FREE_RESPONSE_CHANNELS`), or a reply in a
//! thread the bot already talks in. A top-level channel message roots its own thread.
//!
//! The session key is omo-gateway's; the thread a reply goes to is the message's own.
use std::sync::Arc;

use serde_json::{json, Value};
use sqlx::SqlitePool;

use super::intake::{intake, Incoming, Intake};
use super::session::{SessionKey, SessionState};
use crate::running_bot::BotSlot;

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

/// omo-gateway writes `updated_at` as RFC 3339 with microseconds (`...+00:00`). SQLite's
/// `CURRENT_TIMESTAMP` (`2026-10-23 05:58:20`) sorts before every omo row, so recency
/// queries over the shared table went wrong.
pub fn omo_timestamp() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, false)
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

/// The commitment thread of a Slack reply: `channel` or `channel:thread_ts`.
fn commitment_thread_ref(channel: &str, thread: Option<&str>) -> String {
    match thread.filter(|thread| !thread.is_empty()) {
        Some(thread) => format!("{channel}:{thread}"),
        None => channel.to_owned(),
    }
}

/// omo's ingress enrichment and prompt rendering for a real Slack message (synthetic turns,
/// with a `Null` event, go through as typed).
pub async fn prepare_prompt(pool: &SqlitePool, admitted: &Admitted) -> String {
    prepare_prompt_in(pool, admitted, &super::slack_ingress::attachment_dir()).await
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
            let thread = admitted
                .reply_thread
                .as_deref()
                .or(Some(&admitted.message_ts));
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
    let thread = reply_thread_ts(&admitted.event).map(|thread| (admitted.channel.as_str(), thread));
    // Only what the owner wrote himself is a command: never a quote or a forwarded block.
    let own = match admitted.event {
        Value::Null => admitted.text.clone(),
        ref event => super::slack_supervisor::owner_authored_text(event, &admitted.bot_user),
    };
    let held = crate::supervisor::owner_commands::hold_questions(&own);
    let reply = super::owner_turn::hub_command(pool, thread, Some(&principal), &own).await;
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

/// The sender's name in Slack's profile on the event, when it carries one.
fn profile_name(admitted: &Admitted) -> Option<&str> {
    let profile = admitted.event.get("user_profile")?;
    ["display_name", "real_name", "name"]
        .iter()
        .find_map(|field| {
            profile
                .get(*field)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
        })
}

/// The sender's name as the message carries it: Slack's profile on the event, else the user id.
fn sender_name(admitted: &Admitted) -> String {
    profile_name(admitted).map_or_else(
        || admitted.user.clone(),
        |name| format!("{name} ({})", admitted.user),
    )
}

/// The name of the Slack channel `channel` (`conversations.info`); `None` when Slack does not say.
async fn channel_name(channel: &str) -> Option<String> {
    match super::slack_web::post_form("conversations.info", &[("channel", channel)]).await {
        Ok(info) => info
            .pointer("/channel/name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned),
        Err(error) => {
            tracing::warn!(%error, channel, "the slack channel's name was not read");
            None
        }
    }
}

/// What the session reads: which conversation and thread the message is in and who sent it,
/// then the message with its Slack context.
fn labelled(admitted: &Admitted, prepared: &str) -> String {
    let place = if admitted.dm {
        "slack direct message".to_owned()
    } else {
        let thread = admitted
            .reply_thread
            .as_deref()
            .unwrap_or(&admitted.message_ts);
        format!("slack channel {} thread {thread}", admitted.channel)
    };
    format!("[{place} | from {}]\n{prepared}", sender_name(admitted))
}

/// Hands an admitted message to the supervisor's message route and acknowledges it. The same
/// delivery again (live and backfill both saw it, or Slack redelivered it) is the same message:
/// nothing runs twice. A refusal is told in the message's thread.
/// The earlier messages of the thread `admitted` is in that the supervisor has not seen: those
/// after the last message of this thread it was given (none when it was just brought in), up to
/// this one, without its own posts. A thread Slack does not return in time is logged and the
/// message goes on without them.
async fn unseen_thread_context(pool: &SqlitePool, admitted: &Admitted) -> Option<String> {
    let thread = admitted
        .key
        .thread_id
        .as_deref()
        .filter(|thread| !thread.is_empty())?;
    if thread == admitted.message_ts {
        return None;
    }
    let seen = match super::slack_backfill::read_cursor(
        pool,
        &admitted.bot_user,
        &admitted.channel,
        thread,
    )
    .await
    {
        Ok(seen) => seen,
        Err(error) => {
            tracing::warn!(%error, "the slack thread cursor was not read; no thread context");
            return None;
        }
    };
    let fetched = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        super::slack_web::thread_messages(&admitted.channel, thread),
    )
    .await;
    let messages = match fetched {
        Ok(Ok(messages)) => messages,
        Ok(Err(error)) => {
            tracing::warn!(%error, channel = %admitted.channel, "the slack thread was not read; no thread context");
            return None;
        }
        Err(_) => {
            tracing::warn!(channel = %admitted.channel, "the slack thread read timed out; no thread context");
            return None;
        }
    };
    super::intake::quoted_context(
        "earlier messages in this thread",
        &unseen(&messages, seen.as_deref(), admitted),
    )
}

const THREAD_CONTEXT_HOURS: i64 = 24;
const THREAD_CONTEXT_LINES: usize = 12;
const THREAD_CONTEXT_CHARS: usize = 300;

/// The latest messages of the other threads of a top-level conversation (the owner DM) within
/// the last day, from the chat transcript the message route writes: the owner's answers to
/// questions asked there, with the bot's text they answer, as origin/main's lead turns carried
/// them, so a decision made in a thread stays visible to later top-level messages. `None` for a
/// message in a thread or when nobody said anything in another thread.
pub(crate) async fn thread_replies_context(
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
    let since = now - chrono::Duration::hours(THREAD_CONTEXT_HOURS);
    let rows: Vec<(String, String, String)> = match sqlx::query_as(
        "SELECT session_key, role, content FROM messages
          WHERE session_key <> ? AND role IN ('user', 'assistant')
            AND julianday(created_at) > julianday(?)
          ORDER BY sequence",
    )
    .bind(key.storage_key())
    .bind(since.to_rfc3339())
    .fetch_all(pool)
    .await
    {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(%error, "thread replies were not loaded for a top-level message");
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
            let text: String = content.split_whitespace().collect::<Vec<_>>().join(" ");
            let text: String = text.chars().take(THREAD_CONTEXT_CHARS).collect();
            let who = if role == "user" { "owner" } else { "bot" };
            (!text.is_empty()).then(|| format!("- thread {thread} {who}: {text}"))
        })
        .collect();
    if !lines.iter().any(|line| line.contains(" owner: ")) {
        return None;
    }
    let newest = &lines[lines.len().saturating_sub(THREAD_CONTEXT_LINES)..];
    Some(format!(
        "[Recent messages in this conversation's threads (last 24 hours). The owner's answers there are decisions already made: do not ask them again.]\n{}",
        newest.join("\n")
    ))
}

/// The (author, text) of `messages` after `seen` and before `admitted`, not the bot's own.
fn unseen(messages: &[Value], seen: Option<&str>, admitted: &Admitted) -> Vec<(String, String)> {
    let ts_of = |message: &Value| {
        message
            .get("ts")
            .and_then(Value::as_str)
            .and_then(|ts| ts.parse::<f64>().ok())
    };
    let after = seen
        .and_then(|ts| ts.parse::<f64>().ok())
        .unwrap_or(f64::MIN);
    let before = admitted.message_ts.parse::<f64>().unwrap_or(f64::MAX);
    messages
        .iter()
        .filter(|message| ts_of(message).is_some_and(|ts| ts > after && ts < before))
        .filter(|message| {
            message.get("bot_id").is_none()
                && str_field(message, "user") != Some(admitted.bot_user.as_str())
        })
        .map(|message| {
            let author = str_field(message, "user")
                .map_or_else(|| "someone".to_owned(), |user| format!("<@{user}>"));
            (
                author,
                super::slack_ingress::quote_text(str_field(message, "text").unwrap_or_default()),
            )
        })
        .collect()
}

/// `admitted` waits as an ordinary message of its sender (also `/omo-retry`).
pub async fn submit_admitted(pool: &SqlitePool, admitted: &Admitted) {
    Box::pin(hand_over(pool, admitted, false)).await;
}

/// How often a status message's turn is read.
const STATUS_POLL: std::time::Duration = std::time::Duration::from_secs(5);

/// The reason a status message closes with when its message was stopped.
const STOPPED_REASON: &str = "stopped by the owner";

/// omo's status message for the owner's long Slack turns (owner DM or home channel): posted and
/// edited on its interval while the message's turn runs, closed when the message settles; and the
/// Retry card of any message whose outcome cannot be known ([`super::retry_card`]).
fn show_status(
    accepted: &crate::supervisor::messages::Accepted,
    admitted: &Admitted,
    thread: Option<&str>,
) {
    use super::turn_signs::{Step, Watch};
    use super::turn_status::StatusMessage;
    use crate::supervisor::messages::MessageState;
    let Some(config) = installed() else {
        return;
    };
    let owner_lead = config
        .allowed_users
        .first()
        .is_some_and(|owner| super::turn_status::is_owner_lead(&admitted.key, owner));
    let status_shown = super::turn_status::enabled() && owner_lead;
    let Ok(route) = super::intake::supervisor_route() else {
        return;
    };
    let mut watch = Watch::new(route, &accepted.request_id, STATUS_POLL);
    let key = admitted.key.storage_key();
    let request_id = accepted.request_id.clone();
    let (channel, text) = (admitted.channel.clone(), admitted.text.clone());
    let thread = thread.map(str::to_owned);
    crate::running_bot::spawn(async move {
        let mut status: Option<StatusMessage> = None;
        let settled = loop {
            match watch.next().await {
                Step::Waiting => {}
                Step::Working if status_shown => {
                    let now = chrono::Utc::now();
                    let message = status.get_or_insert_with(|| {
                        StatusMessage::new(
                            &key,
                            &channel,
                            thread.as_deref(),
                            &text,
                            now,
                            super::turn_status::interval(),
                        )
                    });
                    if now >= message.next_due() {
                        message.tick(now).await;
                    }
                }
                Step::Working => {}
                Step::Settled(state) => break Some(state),
                Step::Gone => break None,
            }
        };
        // A message that may have run is never run again by itself: its sender is offered Retry.
        if settled == Some(MessageState::Uncertain) {
            super::retry_card::offer(&channel, thread.as_deref(), &request_id).await;
        }
        let Some(message) = status else {
            return;
        };
        // Every settled message but a stopped one is followed by its reply or failure notice.
        let (outcome, answered) = match settled {
            Some(MessageState::Finished) => (Ok(()), true),
            Some(MessageState::Cancelled) => (Err(STOPPED_REASON.to_owned()), false),
            Some(other) => (Err(other.as_str().to_owned()), true),
            None => (Err("the message can no longer be read".to_owned()), false),
        };
        message.finish(chrono::Utc::now(), outcome, answered).await;
    });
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
            tracing::warn!(code = %error.code, message = %error.message, "the folder of a slack channel's session was not read");
            say(
                pool,
                &admitted.channel,
                thread.as_deref(),
                &super::intake::refusal_text(&error),
            )
            .await;
            return;
        }
    };
    // Scheduled (cron) deliveries posted into this conversation that the supervisor has not seen
    // yet ride on the message, so "fix it" under a cron report says what.
    let briefings = crate::mirror::peek_pending_cron_briefings(pool, &admitted.key.storage_key())
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "cron briefings were not loaded");
            None
        });
    // A new session is titled by the channel's or the person's name, not by Slack's ids.
    let title = match &channel {
        Some(address) => {
            super::intake::new_channel_title(address, channel_name(&admitted.channel)).await
        }
        None => profile_name(admitted).map(str::to_owned),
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
        text: super::intake::with_context(
            super::intake::with_context(
                super::intake::with_context(
                    labelled(admitted, &prepared),
                    unseen_thread_context(pool, admitted).await,
                ),
                thread_replies_context(
                    pool,
                    &reply_session(&admitted.channel, thread.as_deref()),
                    chrono::Utc::now(),
                )
                .await,
            ),
            briefings.as_ref().map(|briefings| briefings.text.clone()),
        ),
        reply_to: reply_thread_ts(&admitted.event).map(str::to_owned),
        cwd,
        forwarded: !super::slack_ingress::forwarded(&admitted.event)
            .0
            .is_empty(),
        title,
    };
    let submitted = if steer {
        super::intake::steer_supervisor(message).await
    } else {
        super::intake::to_supervisor(message).await
    };
    match submitted {
        Ok(accepted) => {
            if !accepted.repeated {
                if let Some(briefings) = &briefings {
                    if let Err(error) =
                        crate::mirror::mark_cron_briefings_injected(pool, &briefings.message_ids)
                            .await
                    {
                        tracing::warn!(%error, "cron briefings were not marked injected");
                    }
                }
                // The bot now talks in this thread: unmentioned follow-ups are admitted.
                super::slack_supervisor::persist_session(pool, &admitted.key).await;
                react(&admitted.channel, &admitted.message_ts, "eyes", true).await;
                show_status(&accepted, admitted, thread.as_deref());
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
        SessionKind::Owner | SessionKind::Webhook => false,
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
    // Every thread where the bot can owe the owner an answer is covered.
    if admitted.user != owner {
        return;
    }
    let Some(thread) = reply_thread_ts(&admitted.event) else {
        return;
    };
    let judge = crate::judge::Judge::from_config(crate::judge::typesafe_from_env());
    // Promises the message route recorded, then those of older rows keyed by Slack thread.
    for thread_ref in [
        reply_session(&admitted.channel, Some(thread)).storage_key(),
        commitment_thread_ref(&admitted.channel, Some(thread)),
    ] {
        match crate::commitments::owner_reply(pool, &judge, &thread_ref, &admitted.text).await {
            Ok(closed) if !closed.is_empty() => {
                tracing::info!(count = closed.len(), "owner called off commitments");
            }
            Ok(_) => {}
            Err(error) => tracing::warn!(%error, "owner reply was not checked against commitments"),
        }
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

/// The Slack side of the hub's delivery: every 5s it posts the owner alerts queued in
/// `chat_outbox` to their session's channel. Commitment and report-lesson sweeps run in the
/// hub's own loop ([`crate::owner_alert::serve_delivery`]), whatever messenger is on. Lane
/// events are not dispatched here: the supervisor engine (`supervisor::system_work::serve`)
/// runs them, and without an engine `system_work::serve_without_engine` relays them as received.
pub async fn serve_slack_delivery(pool: SqlitePool) {
    let mut ticks = tokio::time::interval(std::time::Duration::from_secs(5));
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        ticks.tick().await;
        delivery_tick(&pool).await;
    }
}

/// One tick of [`serve_slack_delivery`].
async fn delivery_tick(pool: &SqlitePool) {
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

    /// What the owner answered in a thread of his DM reaches his next top-level message, as on
    /// origin/main; a message in a thread, and another channel's threads, get none of it.
    #[tokio::test]
    async fn a_top_level_message_carries_the_owners_answers_from_other_threads() {
        let pool = crate::storage::memory().await.unwrap();
        let thread = reply_session("D1", Some("100.1"));
        let other_channel = reply_session("D2", Some("200.1"));
        for (key, role, text) in [
            (&thread, "assistant", "Deploy to staging or production?"),
            (&thread, "user", "production, after the backup"),
            (&other_channel, "user", "never shown here"),
        ] {
            crate::chat::transcript::record(&pool, &key.storage_key(), role, text)
                .await
                .unwrap();
        }
        let top = reply_session("D1", None);
        let context = thread_replies_context(&pool, &top, chrono::Utc::now())
            .await
            .expect("the thread's answer is carried");
        assert!(
            context.contains("- thread 100.1 owner: production, after the backup"),
            "{context}"
        );
        assert!(
            context.contains("- thread 100.1 bot: Deploy to staging or production?"),
            "{context}"
        );
        assert!(!context.contains("never shown here"), "{context}");
        assert!(thread_replies_context(&pool, &thread, chrono::Utc::now())
            .await
            .is_none());
        let later = chrono::Utc::now() + chrono::Duration::hours(THREAD_CONTEXT_HOURS + 1);
        assert!(
            thread_replies_context(&pool, &top, later).await.is_none(),
            "a day later it is gone"
        );
    }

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
            "session": {"sessionId": "pane", "pending": {"id": "prompt-1", "options": [{"label": "Proceed"}, {"label": "Stop"}]}, "screenRevision": "r9"}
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

    /// An approval notice left in a shared channel is never answered there: the owner's reply
    /// is taken (no turn runs) and told where to answer, and the pane gets nothing.
    #[tokio::test]
    async fn an_owner_reply_to_an_approval_in_a_shared_channel_answers_nothing() {
        let pool = crate::storage::memory().await.unwrap();
        post_watch_notice(&pool, "C1", "100.1", "local:pane", Some("prompt-1")).await;
        let control = crate::agent_control::RecordingControl::default();
        let mut in_channel = watch_admitted("2");
        in_channel.key = SessionKey::new("slack", Some("T1"), "C1", Some("100.1"), "UOWNER");
        in_channel.channel = "C1".into();
        in_channel.event =
            json!({"channel": "C1", "ts": "100.2", "thread_ts": "100.1", "user": "UOWNER"});
        in_channel.dm = false;
        assert!(answers_the_notice(&control, &pool, &in_channel).await);
        assert!(control.ops().is_empty(), "{:?}", control.ops());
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
    }

    #[test]
    fn only_thread_messages_after_the_last_seen_and_not_the_bots_are_unseen() {
        let c = config();
        let reply = payload(
            // A mention in a channel is answered from its app_mention event; the plain message event
            // of the same post is dropped (admit).
            json!({"type":"app_mention","user":"UOWNER","channel":"CHOME","ts":"5.0","thread_ts":"1.0","text":"<@UBOT> look"}),
        );
        let admitted = admit(&c, &reply, "UBOT", false).unwrap();
        let thread = vec![
            json!({"ts":"1.0","user":"UA","text":"root"}),
            json!({"ts":"2.0","user":"UBOT","text":"my earlier answer"}),
            json!({"ts":"3.0","user":"UB","text":"a follow-up"}),
            json!({"ts":"4.0","bot_id":"B9","text":"another bot"}),
            json!({"ts":"5.0","user":"UOWNER","text":"<@UBOT> look"}),
        ];
        let all = unseen(&thread, None, &admitted);
        assert_eq!(
            all,
            vec![
                ("<@UA>".to_owned(), "root".to_owned()),
                ("<@UB>".to_owned(), "a follow-up".to_owned())
            ]
        );
        assert_eq!(unseen(&thread, Some("2.0"), &admitted).len(), 1);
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
        assert!(slack_session_removed(
            &c,
            SessionKind::Person,
            "person:slack:T1:USTRANGER"
        ));
        assert!(!slack_session_removed(
            &c,
            SessionKind::Person,
            "person:slack:T1:UMEMBER"
        ));
        // Another platform's person is not Slack's to judge.
        assert!(!slack_session_removed(
            &c,
            SessionKind::Person,
            "person:telegram:7"
        ));
        let gone = super::super::intake::channel_address(PLATFORM, Some("T1"), "CGONE");
        let kept = super::super::intake::channel_address(PLATFORM, Some("T1"), "CHOME");
        assert!(slack_session_removed(&c, SessionKind::Channel, &gone));
        assert!(!slack_session_removed(&c, SessionKind::Channel, &kept));
        c.allowed_channels = vec!["COTHER".into()];
        assert!(slack_session_removed(&c, SessionKind::Channel, &kept));
        // Everyone admitted: nobody's direct messages are removed.
        c.allow_all_users = true;
        assert!(!slack_session_removed(
            &c,
            SessionKind::Person,
            "person:slack:T1:USTRANGER"
        ));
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

    /// The Slack delivery tick never takes a lane event as a model turn: it sweeps and drains
    /// the outbox only. Lane events belong to the engine loop or, on a hub without an engine,
    /// to `system_work::relay_without_engine`.
    #[tokio::test]
    async fn the_slack_delivery_tick_takes_no_lane_event() {
        use crate::supervisor::system_work::tests as system;
        let pool = system::owner_pool().await;
        system::queue_event(&pool, &system::dm(), "cron_problem", "a cron job failed").await;
        delivery_tick(&pool).await;
        let open: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM lane_events WHERE delivered_at IS NULL")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(open, 1, "the lane_events row is left to its own loop");
    }

    /// The owner's command is read from what he wrote himself, not with a forwarded block.
    #[tokio::test]
    async fn an_owner_command_is_read_from_what_he_wrote_himself() {
        let pool = crate::storage::memory().await.unwrap();
        let event = json!({
            "channel": "D1", "ts": "100.2", "user": "UOWNER", "text": "상태",
            "attachments": [{"is_share": true, "text": "deploy to prod"}]
        });
        let (text, _) = super::super::slack_ingress::content_and_files(&event, "상태");
        let mut admitted = watch_admitted(&text);
        admitted.event = event;
        assert!(owner_command(&pool, &admitted).await.is_some());
    }

    #[tokio::test]
    async fn thread_replies_context_uses_created_at_index_and_handles_utc_edge_cases() {
        let pool = crate::storage::memory().await.unwrap();
        let lead = SessionKey::new("slack", None::<String>, "D1", None::<String>, "UOWNER");
        let thread = SessionKey::new("slack", None::<String>, "D1", Some("88.1"), "UOWNER");
        let now = chrono::Utc::now();
        let old_ts = (now - chrono::Duration::hours(25)).to_rfc3339();
        let recent_z = (now - chrono::Duration::hours(1))
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string();
        let recent_plus = (now - chrono::Duration::minutes(30)).to_rfc3339();

        sqlx::query(
            "INSERT INTO messages(id, session_key, role, content, sequence, created_at)
             VALUES
               ('m-old', ?, 'user', 'expired reply', 1, ?),
               ('m-z', ?, 'user', 'recent z reply', 2, ?),
               ('m-plus', ?, 'assistant', 'recent plus reply', 3, ?)",
        )
        .bind(thread.storage_key())
        .bind(&old_ts)
        .bind(thread.storage_key())
        .bind(&recent_z)
        .bind(thread.storage_key())
        .bind(&recent_plus)
        .execute(&pool)
        .await
        .unwrap();

        let plan: Vec<(i64, i64, i64, String)> = sqlx::query_as(
            "EXPLAIN QUERY PLAN
             SELECT session_key, role, content FROM messages
             WHERE session_key <> ? AND role IN ('user', 'assistant')
               AND created_at > ?
             ORDER BY +sequence",
        )
        .bind(lead.storage_key())
        .bind((now - chrono::Duration::hours(THREAD_CONTEXT_HOURS)).to_rfc3339())
        .fetch_all(&pool)
        .await
        .unwrap();
        assert!(
            plan.iter()
                .any(|(_, _, _, detail)| detail.contains("idx_messages_created_at")),
            "expected idx_messages_created_at in query plan, got {plan:?}"
        );

        let context = thread_replies_context(&pool, &lead, now).await.unwrap();
        assert!(!context.contains("expired reply"), "{context}");
        assert!(context.contains("recent z reply"), "{context}");
        assert!(context.contains("recent plus reply"), "{context}");
    }

    #[tokio::test]
    #[ignore = "10WH benchmark"]
    async fn bench_10wh_thread_replies_context_sargable_index() {
        use crate::storage::WriteTx;
        let pool = crate::storage::memory().await.unwrap();
        let lead = SessionKey::new("slack", None::<String>, "D1", None::<String>, "UOWNER");
        let thread = SessionKey::new("slack", None::<String>, "D1", Some("99.1"), "UOWNER");
        let now = chrono::Utc::now();
        let old_ts = (now - chrono::Duration::hours(48)).to_rfc3339();
        let recent_ts = (now - chrono::Duration::minutes(10)).to_rfc3339();

        let mut tx = pool.begin_write().await.unwrap();
        for i in 1..=20_000i64 {
            let ts = if i > 19_990 { &recent_ts } else { &old_ts };
            sqlx::query(
                "INSERT INTO messages(id, session_key, role, content, sequence, created_at)
                 VALUES(?, ?, 'user', 'bench payload', ?, ?)",
            )
            .bind(format!("bench-{i}"))
            .bind(thread.storage_key())
            .bind(i)
            .bind(ts)
            .execute(&mut *tx)
            .await
            .unwrap();
        }
        tx.commit().await.unwrap();

        let start = std::time::Instant::now();
        for _ in 0..50 {
            let ctx = thread_replies_context(&pool, &lead, now).await;
            assert!(ctx.is_some());
        }
        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        println!(
            "10WH_BENCH slack_turn_thread_replies_context rows=20000 iters=50 total_ms={elapsed_ms:.2} per_call_ms={:.3}",
            elapsed_ms / 50.0
        );
    }
}
