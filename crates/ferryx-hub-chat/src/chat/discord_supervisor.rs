//! Discord as an owner supervisor conversation.
//!
//! - **Who.** Only the configured owner (`owner_discord_id`). Every other author keeps the
//!   existing path (the meta pane, or the pane a profile names).
//! - **Which messages.** The owner's DM, a channel or thread bound to the supervisor
//!   (`supervisor_channel_bindings`, provider `discord`), and an owner message that mentions the
//!   bot in a channel (which binds that channel or thread on first contact) go to the
//!   supervisor's message route ([`super::intake::to_supervisor`]): a DM to his default pane
//!   session, a channel or thread to that channel's own session, created in the folder of the
//!   project the channel is bound to. The route posts the reply in the same channel. A Discord
//!   thread is a channel of its own. A message a profile routes to a lane pane is addressed to
//!   that lane and keeps its routing; the owner is told where it went, or why it did not get
//!   there.
//! - **Receipt.** An "eyes" reaction at once. A message the route refuses is answered with the
//!   reason in the same channel.
//! - **Commands.** The owner's direct commands ("stop everything", rules, limits) are carried
//!   out by the hub and answered at once.
//! - **Forwarded messages** (`message_snapshots`) are someone else's words: their text reaches
//!   the supervisor quoted, as on Telegram, and is never run as one of the owner's commands.
use std::borrow::Cow;

use serde_json::Value;
use sqlx::SqlitePool;

use super::adapter::Attachment;
use super::owner_turn::{self, bind, existing_binding, owner_principal};
use super::router::{Inbound, ProfileRouter};
use super::session::SessionKey;
use crate::supervisor::app_work::OwnerChannel;
use crate::supervisor::obligations::OwnerLanguage;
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
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MessageFacts {
    pub mentions_bot: bool,
    pub forwarded: bool,
    /// The author and text of an older message this one replies to, when the bot did not write
    /// it: quoted to the supervisor as context.
    #[serde(default)]
    pub replied: Option<(String, String)>,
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
        let replied = data.get("referenced_message").and_then(|replied| {
            let author = replied.pointer("/author/id").and_then(Value::as_str)?;
            let text = replied.get("content").and_then(Value::as_str)?;
            // A post of this bot is quoted too: a scheduled report the hub posted is not in the
            // session's conversation.
            let author = if bot.as_deref() == Some(author) {
                super::intake::OWN_POST_AUTHOR.to_owned()
            } else {
                format!("<@{author}>")
            };
            Some((author, text.to_owned()))
        });
        Self {
            mentions_bot,
            forwarded,
            replied,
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
    /// The supervisor's: his DM, or a channel bound to the supervisor.
    Supervisor,
    /// The supervisor owns the message but the channel could not be bound: the owner is told.
    BindFailed,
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
) -> Route {
    let pane = super::router::inbound_pane(inbound, profiles, meta_session_id);
    if pane != meta_session_id {
        return Route::Lane { pane };
    }
    let dm = inbound.guild_id.is_none();
    let Some(owner) = owner_principal(pool).await else {
        return Route::Legacy;
    };
    if dm {
        return Route::Supervisor;
    }
    let address = address(inbound, owner);
    if existing_binding(pool, &address).await.is_some() {
        return Route::Supervisor;
    }
    if !facts.mentions_bot {
        // An unaddressed message in a channel the owner never bound stays where it went before.
        return Route::Legacy;
    }
    match bind(pool, &address).await {
        Some(_) => Route::Supervisor,
        None => Route::BindFailed,
    }
}

/// The outbox session of one Discord channel: no member, so the post goes to the channel id
/// itself (a DM channel, a channel or a thread).
pub fn session(channel: &str) -> SessionKey {
    SessionKey::new(PLATFORM, None::<String>, channel, None::<String>, "")
}

/// What the supervisor reads of `inbound`: a forward is marked as quoted.
fn prompt(inbound: &Inbound, facts: &MessageFacts) -> String {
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
    /// One of the owner's direct commands, carried out by the hub and answered.
    Command,
    /// Handed to the supervisor's message route, which posts the reply when the turn ends.
    Submitted,
    /// The owner was told why the supervisor could not take it.
    Refused,
    /// Routed to a lane pane; the owner was told where (`delivered` when the pane took it).
    Lane { delivered: bool },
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

/// Takes the owner's message: acknowledges it and carries it out as one of his commands, hands
/// it to the supervisor's message route, routes it to the lane pane it is addressed to, or
/// refuses it with the reason. [`Handled::Legacy`] leaves it to the caller's legacy routing.
pub async fn handle(pool: &SqlitePool, message: OwnerMessage<'_>) -> Handled {
    let inbound = message.inbound;
    let Some(message_id) = inbound.event_id.clone().filter(|id| !id.trim().is_empty()) else {
        return Handled::Legacy;
    };
    let route = route(
        pool,
        inbound,
        message.facts.clone(),
        message.profiles,
        message.meta_session_id,
    )
    .await;
    if route == Route::Legacy {
        return Handled::Legacy;
    }
    super::discord::react(&inbound.channel_id, &message_id, READ_RECEIPT_EMOJI, true).await;
    if !message.facts.forwarded {
        if let Some(reply) = command(pool, inbound, &message_id).await {
            post(pool, inbound, &reply).await;
            return Handled::Command;
        }
    }
    match route {
        Route::Legacy => Handled::Legacy,
        Route::Lane { pane } => lane(pool, &message, &pane).await,
        Route::BindFailed => {
            post(pool, inbound, BIND_FAILED_NOTICE).await;
            Handled::Refused
        }
        Route::Supervisor => {
            submit(
                pool,
                inbound,
                message.facts.clone(),
                &message.files,
                &message_id,
            )
            .await
        }
    }
}

/// The owner's message when it is a command the hub carries out itself: its reply.
async fn command(pool: &SqlitePool, inbound: &Inbound, message_id: &str) -> Option<String> {
    let principal = owner_principal(pool).await;
    let thread = Some((inbound.channel_id.as_str(), message_id));
    let held = crate::supervisor::owner_commands::hold_questions(&inbound.text);
    let reply = owner_turn::hub_command(pool, thread, principal.as_deref(), &inbound.text).await;
    drop(held);
    if reply.is_some() {
        // A stopped turn may have given a question back while the command was on its way.
        Box::pin(crate::supervisor::obligations::show_reopened(pool)).await;
    }
    reply
}

/// Posts `text` in the channel of `inbound`.
async fn post(pool: &SqlitePool, inbound: &Inbound, text: &str) {
    super::intake::answer(pool, &session(&inbound.channel_id), text).await;
}

/// Hands the owner's message to the supervisor's message route: a DM goes to his default
/// session, a channel or thread to that channel's own session, created in the folder of the
/// project the channel is bound to. A refusal is answered in the channel.
async fn submit(
    pool: &SqlitePool,
    inbound: &Inbound,
    facts: MessageFacts,
    files: &[Attachment],
    message_id: &str,
) -> Handled {
    let Some(owner) = owner_principal(pool).await else {
        post(pool, inbound, owner_turn::NO_OWNER_NOTICE).await;
        return Handled::Refused;
    };
    let channel = inbound
        .guild_id
        .as_deref()
        .map(|guild| super::intake::channel_address(PLATFORM, Some(guild), &inbound.channel_id));
    let cwd = match channel {
        Some(_) => match super::intake::channel_folder(
            pool,
            crate::chat::discord::PROVIDER,
            &inbound.channel_id,
        )
        .await
        {
            Ok(folder) => folder,
            Err(error) => {
                tracing::warn!(code = %error.code, message = %error.message, "the folder of a discord channel was not read");
                post(pool, inbound, &super::intake::refusal_text(&error)).await;
                return Handled::Refused;
            }
        },
        None => None,
    };
    let text = super::intake::with_context(
        prompt(inbound, &facts),
        facts.replied.as_ref().and_then(|replied| {
            super::intake::quoted_context(
                "the older message this replies to",
                std::slice::from_ref(replied),
            )
        }),
    );
    let text = match super::adapter::adapter_for(PLATFORM) {
        Some(messenger) => owner_turn::name_files(messenger, text, files, message_id).await,
        None => text,
    };
    let title = match &channel {
        Some(address) => {
            super::intake::new_channel_title(
                address,
                super::discord::channel_name(&inbound.channel_id),
            )
            .await
        }
        None => None,
    };
    let submitted = super::intake::to_supervisor(super::intake::ToSupervisor {
        surface: crate::chat::discord::PROVIDER,
        request_id: super::intake::message_request_id(PLATFORM, &inbound.channel_id, message_id),
        principal: owner,
        channel,
        reply: session(&inbound.channel_id),
        text,
        reply_to: inbound.reply_to_message_id.clone(),
        cwd,
        forwarded: facts.forwarded,
        title,
    })
    .await;
    match submitted {
        Ok(_) => Handled::Submitted,
        Err(error) => {
            tracing::warn!(code = %error.code, message = %error.message, "a discord message was not taken by the supervisor");
            post(pool, inbound, &super::intake::refusal_text(&error)).await;
            Handled::Refused
        }
    }
}

/// An owner message an earlier build stored to run again.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DiscordTurn {
    pub inbound: Inbound,
    pub facts: MessageFacts,
    #[serde(default)]
    pub files: Vec<Attachment>,
}

/// Hands an owner message an earlier build stored to run again to the supervisor's message
/// route. The route answers the same message id as the same message, so nothing runs twice.
pub async fn resume(
    pool: &SqlitePool,
    inbound: &Inbound,
    facts: MessageFacts,
    files: &[Attachment],
) {
    let Some(message_id) = inbound.event_id.as_deref() else {
        return;
    };
    if let Some(owner) = owner_principal(pool).await {
        if inbound.guild_id.is_some() && bind(pool, &address(inbound, owner)).await.is_none() {
            post(pool, inbound, BIND_FAILED_NOTICE).await;
            return;
        }
    }
    submit(pool, inbound, facts, files, message_id).await;
}

/// A message addressed to a lane pane: it keeps its routing, and the owner is told where it
/// went, or why it did not get there and what to do about it.
async fn lane(pool: &SqlitePool, message: &OwnerMessage<'_>, pane: &str) -> Handled {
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
    post(pool, inbound, &text).await;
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
