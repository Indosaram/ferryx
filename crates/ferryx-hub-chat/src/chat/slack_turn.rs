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
use super::turn_outcome;
use crate::error::Result;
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


/// Sentinel of the hub's resume of a failed turn: a failing turn that carries it is the next
/// rung of its owner turn's resume ladder.
pub const RESUME_MARKER: &str = "[hub resume]";

const THREAD_CONTEXT_LINES: usize = 12;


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
}
