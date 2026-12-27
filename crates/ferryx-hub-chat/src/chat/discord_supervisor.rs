//! Discord as an owner supervisor conversation, with the same reply obligation as Slack and
//! Telegram.
//!
//! - **Who.** Only the configured owner (`owner_discord_id`). Every other author keeps the
//!   existing path (the meta pane, or the pane a profile names) and gets no obligation.
//! - **Which messages.** The owner's DM, a channel or thread
//!   bound to the supervisor (`supervisor_channel_bindings`, provider `discord`), and an owner
//!   message that mentions the bot in a channel (which binds that channel or thread on first
//!   contact) are turns of the retained supervisor conversation in scope
//!   `discord:<channel id>`. A Discord thread is a channel of its own, so a binding made in a
//!   thread covers that thread only. A message a profile routes to a lane pane is addressed to
//!   that lane and keeps its routing; the owner still gets an answer (where it went, or why it
//!   did not get there) and an obligation.
//! - **Obligation.** A read receipt ("eyes" reaction) at once, an obligation whose holding and
//!   progress lines go into the same channel, a failure reply in the same channel when the turn
//!   fails or the channel could not be bound, and one continuation of the lead when the turn
//!   settled with requests still unanswered.
//! - **Questions.** A project or host question the turn asks is this channel's. The owner's
//!   reply to the message that carried it (Discord's `message_reference`), a message naming its
//!   id, or an option of the newest open one answers it ([`questions::bind`]).
//! - **Forwarded messages** (`message_snapshots`) are someone else's words: the turn is quoted
//!   and only reads and reports status, as on Telegram.
use std::borrow::Cow;

use serde_json::Value;
use sqlx::SqlitePool;

use super::adapter::Attachment;
use super::owner_turn::{
    self, bind, existing_binding, owner_principal, Conversation, Ended, Engine,
};
use super::router::{Inbound, ProfileRouter};
use super::session::SessionKey;
use crate::supervisor::app_work::OwnerChannel;
use crate::supervisor::obligations::{OpenRequest, OwnerLanguage, Resume, TurnEnd};
use crate::supervisor::scope::ConversationScope;
use crate::supervisor::ChannelAddress;

pub const PLATFORM: &str = super::discord::PLATFORM;
const CHANNEL_PREFIX: &str = "discord:";
/// The read receipt reaction.
pub const READ_RECEIPT_EMOJI: &str = "\u{1F440}";

/// The owner gets this when his channel could not be bound to his supervisor.
pub const BIND_FAILED_NOTICE: &str = "SUPERVISOR_BIND_FAILED: this channel could not be connected to your supervisor, so nothing was started.";

/// The bot's own user id, read from the gateway's `READY` frame: a message mentioning it is
/// addressed to the supervisor.
static BOT_USER: crate::running_bot::BotSlot<String> = crate::running_bot::BotSlot::new();

/// Remembers the bot user id of a `READY` frame.
pub fn observe_ready(frame: &Value) {
    if frame.get("t").and_then(Value::as_str) != Some("READY") {
        return;
    }
    if let Some(id) = frame.pointer("/d/user/id").and_then(Value::as_str) {
        BOT_USER.set(id.to_owned());
    }
}

/// What the raw `MESSAGE_CREATE` says beyond [`Inbound`]: whether it mentions the bot and
/// whether it forwards someone else's message.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MessageFacts {
    pub mentions_bot: bool,
    pub forwarded: bool,
}

impl MessageFacts {
    pub fn of(frame: &Value) -> Self {
        let data = frame.get("d").unwrap_or(&Value::Null);
        let bot = BOT_USER.get();
        let mentions_bot = data
            .get("mentions")
            .and_then(Value::as_array)
            .is_some_and(|mentions| {
                mentions.iter().any(|user| match &bot {
                    Some(bot) => user.get("id").and_then(Value::as_str) == Some(bot.as_str()),
                    None => user.get("bot").and_then(Value::as_bool) == Some(true),
                })
            });
        let forwarded = data
            .get("message_snapshots")
            .and_then(Value::as_array)
            .is_some_and(|snapshots| !snapshots.is_empty());
        Self {
            mentions_bot,
            forwarded,
        }
    }
}

/// The owner conversation of one Discord channel (a DM, a channel or a thread).
pub fn owner_channel(channel_id: &str) -> OwnerChannel {
    OwnerChannel {
        channel_key: Cow::Owned(format!("{CHANNEL_PREFIX}{channel_id}")),
        adapter: crate::chat::discord::PROVIDER,
        owner_authored: true,
    }
}

/// The same channel for a forwarded message: someone else's words, read and status only.
pub fn quoted_channel(channel_id: &str) -> OwnerChannel {
    OwnerChannel {
        owner_authored: false,
        ..owner_channel(channel_id)
    }
}

/// The conversation scope of one Discord channel.
pub fn scope(channel_id: &str) -> ConversationScope {
    owner_channel(channel_id).scope()
}

/// The Discord channel `scope` belongs to (a snowflake id); `None` for every other scope.
pub fn channel_of_scope(scope: &ConversationScope) -> Option<OwnerChannel> {
    let channel = scope.channel_key.strip_prefix(CHANNEL_PREFIX)?;
    let numeric = !channel.is_empty() && channel.bytes().all(|byte| byte.is_ascii_digit());
    (scope.project_id.is_none() && numeric).then(|| owner_channel(channel))
}

/// How one owner message is taken.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    /// Not the supervisor's: the legacy routing (meta pane) takes it.
    Legacy,
    /// Addressed to the lane pane a profile names: routed there, answered with where it went.
    Lane { pane: String },
    /// A turn of the supervisor conversation, in the bound channel (`None` for an unbound DM,
    /// which binds on first contact like Telegram).
    Supervisor { binding: Option<String> },
    /// The supervisor owns the message but the channel could not be bound: the owner is told.
    BindFailed,
    /// The supervisor owns the message but no ready engine can take it.
    Unavailable,
}

/// The binding address of `inbound`'s channel for `owner`.
fn address(inbound: &Inbound, owner: String) -> ChannelAddress {
    ChannelAddress {
        provider: crate::chat::discord::PROVIDER,
        workspace_id: inbound.guild_id.clone().unwrap_or_default(),
        account_id: String::new(),
        channel_id: inbound.channel_id.clone(),
        thread_id: String::new(),
        owner_principal: owner,
    }
}

/// Decides how the owner's message `inbound` is taken. Non-owner messages never reach here.
pub async fn route(
    pool: &SqlitePool,
    inbound: &Inbound,
    facts: MessageFacts,
    profiles: &ProfileRouter,
    meta_session_id: &str,
    engine: &Engine,
) -> Route {
    let pane = super::router::inbound_pane(inbound, profiles, meta_session_id);
    if pane != meta_session_id {
        return Route::Lane { pane };
    }
    let dm = inbound.guild_id.is_none();
    let Some(owner) = owner_principal(pool).await else {
        return Route::Legacy;
    };
    let address = address(inbound, owner);
    let bound = existing_binding(pool, &address).await;
    if !dm && bound.is_none() && !facts.mentions_bot {
        // An unaddressed message in a channel the owner never bound stays where it went before.
        return Route::Legacy;
    }
    if engine.resolve().is_none() {
        // The owner's message is the supervisor's: without a ready engine the owner is told so,
        // and no other model answers it.
        return Route::Unavailable;
    }
    match bound {
        Some(binding) => Route::Supervisor {
            binding: Some(binding),
        },
        None => match bind(pool, &address).await {
            Some(binding) => Route::Supervisor {
                binding: Some(binding),
            },
            // A DM is the owner's own conversation with or without a binding (its goals then
            // report in the app); only a channel needs one to be the supervisor's.
            None if dm => Route::Supervisor { binding: None },
            None => Route::BindFailed,
        },
    }
}

/// The outbox session of one Discord channel: no member, so the post goes to the channel id
/// itself (a DM channel, a channel or a thread).
pub fn session(channel: &str) -> SessionKey {
    SessionKey::new(PLATFORM, None::<String>, channel, None::<String>, "")
}

/// `inbound` as an owner message of its channel. `prompt` is what the engine reads.
fn owner_message<'a>(
    pool: &'a SqlitePool,
    inbound: &'a Inbound,
    facts: MessageFacts,
    message_id: &'a str,
    prompt: &'a str,
    files: &'a [Attachment],
) -> owner_turn::OwnerMessage<'a> {
    let channel = if facts.forwarded {
        quoted_channel(&inbound.channel_id)
    } else {
        owner_channel(&inbound.channel_id)
    };
    owner_turn::OwnerMessage::new(
        pool,
        channel,
        session(&inbound.channel_id),
        message_id,
        &inbound.channel_id,
        &inbound.text,
    )
    .read_as(prompt)
    .with_files(files)
    .replying_to(inbound.reply_to_message_id.as_deref())
}

/// What the engine reads of `inbound`: a forward is marked as quoted.
fn prompt(inbound: &Inbound, facts: MessageFacts) -> String {
    if facts.forwarded {
        owner_turn::quote_forwarded("a Discord forward", &inbound.text)
    } else {
        inbound.text.clone()
    }
}

/// What one owner message became.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Handled {
    /// The legacy routing takes it; nothing was done here.
    Legacy,
    /// A supervisor turn whose reply was queued (`posted` when a transport took it now).
    Conversed { posted: bool },
    /// A supervisor turn that answered with an explicit silence, or with nothing.
    Silent,
    /// The owner was told why the supervisor could not take it.
    Refused,
    /// Routed to a lane pane; the owner was told where (`delivered` when the pane took it).
    Lane { delivered: bool },
    /// The supervisor turn was started in the background ([`handle`] with `detach`).
    Started,
}

/// One Discord owner message, as [`super::discord::apply_dispatch`] hands it over.
pub struct OwnerMessage<'a> {
    pub inbound: &'a Inbound,
    pub facts: MessageFacts,
    pub profiles: &'a ProfileRouter,
    pub meta_session_id: &'a str,
    pub control: &'a dyn crate::agent_control::AgentControl,
    /// The files that came with the message.
    pub files: Vec<Attachment>,
}

/// Takes the owner's message: acknowledges it, opens its obligation, and answers it through the
/// supervisor, the lane pane it is addressed to, or a refusal. [`Handled::Legacy`] leaves it to
/// the caller's legacy routing. With `detach` the supervisor turn runs in its own task, so the
/// gateway keeps reading while it runs; the receipt and the obligation are in place first.
pub async fn handle(
    pool: &SqlitePool,
    message: OwnerMessage<'_>,
    engine: &Engine,
    detach: bool,
) -> Handled {
    let inbound = message.inbound;
    let Some(message_id) = inbound.event_id.clone().filter(|id| !id.trim().is_empty()) else {
        return Handled::Legacy;
    };
    let route = route(
        pool,
        inbound,
        message.facts,
        message.profiles,
        message.meta_session_id,
        engine,
    )
    .await;
    if route == Route::Legacy {
        return Handled::Legacy;
    }
    let prompt = prompt(inbound, message.facts);
    let turn = owner_message(
        pool,
        inbound,
        message.facts,
        &message_id,
        &prompt,
        &message.files,
    );
    // Redelivered after a crash: its stored request is answered or runs again by itself.
    if owner_turn::already_owned(
        pool,
        turn.exchange.adapter,
        &turn.exchange.source_message_id,
    )
    .await
    {
        return Handled::Silent;
    }
    // A message addressed to a lane pane does not run again.
    let resumable = !matches!(route, Route::Lane { .. });
    let request = open(&turn, inbound, message.facts, &message.files, resumable).await;
    let running = engine.resolve();
    if let Some(outcome) = turn.command(&request, running.as_deref()).await {
        return match outcome.ended {
            Ended::Answered { posted } => Handled::Conversed { posted },
            _ => Handled::Refused,
        };
    }
    match route {
        Route::Legacy => Handled::Legacy,
        Route::Lane { pane } => lane(pool, &message, &request, &pane).await,
        Route::Unavailable => {
            turn.unavailable(&request).await;
            Handled::Refused
        }
        Route::BindFailed => {
            let end = TurnEnd::Failed {
                error: "BIND_FAILED",
                notice: BIND_FAILED_NOTICE,
            };
            request.settle(Some(&turn.session), end).await;
            Handled::Refused
        }
        Route::Supervisor { binding } => {
            let Some(conversation) = engine.resolve() else {
                turn.unavailable(&request).await;
                return Handled::Refused;
            };
            if detach {
                let pool = pool.clone();
                let inbound = inbound.clone();
                let facts = message.facts;
                let files = message.files.clone();
                crate::running_bot::spawn(async move {
                    let turn = owner_message(&pool, &inbound, facts, &message_id, &prompt, &files);
                    converse(&turn, &request, conversation.as_ref(), binding).await;
                });
                return Handled::Started;
            }
            converse(&turn, &request, conversation.as_ref(), binding).await
        }
    }
}

/// Acknowledges the owner's message and opens its request, which can run its turn again when it
/// is `resumable`.
async fn open(
    turn: &owner_turn::OwnerMessage<'_>,
    inbound: &Inbound,
    facts: MessageFacts,
    files: &[Attachment],
    resumable: bool,
) -> OpenRequest {
    super::discord::react(
        &inbound.channel_id,
        turn.message_id,
        READ_RECEIPT_EMOJI,
        true,
    )
    .await;
    let resume = resumable.then(|| {
        Resume::Discord(Resume::stored(&DiscordTurn {
            inbound: inbound.clone(),
            facts,
            files: files.to_vec(),
        }))
    });
    turn.exchange.open(resume.as_ref()).await
}

/// An owner message as its request stores it.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DiscordTurn {
    pub inbound: Inbound,
    pub facts: MessageFacts,
    #[serde(default)]
    pub files: Vec<Attachment>,
}

/// Runs the owner's message again: its earlier turn failed or was cut off.
pub async fn resume(
    pool: &SqlitePool,
    inbound: &Inbound,
    facts: MessageFacts,
    files: &[Attachment],
) {
    let Some(message_id) = inbound.event_id.as_deref() else {
        return;
    };
    let binding = match owner_principal(pool).await {
        Some(owner) => bind(pool, &address(inbound, owner)).await,
        None => None,
    };
    let prompt = prompt(inbound, facts);
    let turn = owner_message(pool, inbound, facts, message_id, &prompt, files);
    let request = open(&turn, inbound, facts, files, true).await;
    let engine = Engine::Installed.resolve();
    if turn.command(&request, engine.as_deref()).await.is_some() {
        return;
    }
    let Some(conversation) = engine else {
        turn.unavailable(&request).await;
        return;
    };
    converse(&turn, &request, conversation.as_ref(), binding).await;
}

/// A message addressed to a lane pane: it keeps its routing, and the owner is told where it
/// went, which answers the request, or why it did not get there and what to do about it.
async fn lane(
    pool: &SqlitePool,
    message: &OwnerMessage<'_>,
    request: &OpenRequest,
    pane: &str,
) -> Handled {
    let inbound = message.inbound;
    let language = OwnerLanguage::detect(&inbound.text);
    let routed = super::router::route_inbound(
        inbound,
        message.profiles,
        message.meta_session_id,
        message.control,
    )
    .await;
    if routed.is_ok() {
        if let Err(error) = super::router::remember_inbound_origin(
            pool,
            inbound,
            message.profiles,
            message.meta_session_id,
        )
        .await
        {
            tracing::warn!(%error, "discord chat origin was not stored");
        }
    }
    let text = lane_ack(
        language,
        pane,
        routed.as_ref().err().map(ToString::to_string).as_deref(),
    );
    let end = match &routed {
        Ok(_) => TurnEnd::Answer(&text),
        Err(_) => TurnEnd::Refused(&text),
    };
    request
        .settle(Some(&session(&inbound.channel_id)), end)
        .await;
    Handled::Lane {
        delivered: routed.is_ok(),
    }
}

/// The owner's answer to a message routed to a lane pane.
pub fn lane_ack(language: OwnerLanguage, pane: &str, error: Option<&str>) -> String {
    let reason: Option<String> = error.map(|error| error.chars().take(160).collect());
    match (language, reason) {
        (OwnerLanguage::Korean, None) => format!("{pane} 세션에 전달했어요."),
        (OwnerLanguage::Korean, Some(reason)) => {
            format!("{pane} 세션에 전달하지 못했어요 ({reason}). 다시 보내 주시거나 DM으로 말씀해 주세요.")
        }
        (OwnerLanguage::English, None) => format!("Sent to session {pane}."),
        (OwnerLanguage::English, Some(reason)) => {
            format!("Could not send this to session {pane} ({reason}). Send it again, or ask me in a DM.")
        }
    }
}

/// Runs the message's supervisor turn ([`super::owner_turn`]) and swaps its read receipt for how
/// the turn ended.
async fn converse(
    turn: &owner_turn::OwnerMessage<'_>,
    request: &OpenRequest,
    engine: &dyn Conversation,
    binding: Option<String>,
) -> Handled {
    let ended = turn.answer(request, engine, binding).await.ended;
    let done = match ended {
        Ended::NoOwner => return Handled::Refused,
        Ended::Failed { .. } => Some("\u{274C}"),
        Ended::Answered { .. } | Ended::Silent | Ended::Nothing => Some("\u{2705}"),
        Ended::Stopped => None,
    };
    let channel = &turn.session.channel_id;
    super::discord::react(channel, turn.message_id, READ_RECEIPT_EMOJI, false).await;
    if let Some(done) = done {
        super::discord::react(channel, turn.message_id, done, true).await;
    }
    match ended {
        Ended::Answered { posted } | Ended::Failed { posted } => Handled::Conversed { posted },
        Ended::Silent | Ended::Nothing | Ended::NoOwner | Ended::Stopped => Handled::Silent,
    }
}
