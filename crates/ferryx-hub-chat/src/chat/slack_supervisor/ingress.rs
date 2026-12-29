use super::*;
use std::sync::{Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;

use crate::chat::owner_turn::{Ended, Exchange, Failure, OwnerMessage, Reply, TurnContext};
use crate::chat::report_claims::{self, ExtractedClaim};
use crate::chat::slack_turn::{reply_session, say};
use crate::chat::turns::CommandReply;
use crate::supervisor::app_work::{OwnerChannel, TurnOrigin, APP_TURNS};
use crate::supervisor::obligations::{self, OpenRequest, OwnerRequest, Resume, TurnEnd};
use crate::supervisor::{owner_commands, questions};

/// Swaps the read receipt of the owner's message for how its turn ended.
async fn close_receipt(channel: &str, ts: &str, done: &str) {
    super::slack_turn::react(channel, ts, "eyes", false).await;
    super::slack_turn::react(channel, ts, done, true).await;
}

/// `reply`, the hub's own answer to the owner's message, with the question a stop would hide
/// ([`owner_commands::with_question`]).
pub async fn keep_question(
    pool: &SqlitePool,
    admitted: &Admitted,
    owner_text: &str,
    reply: String,
) -> String {
    if !owner_commands::hides_question(pool, owner_text).await {
        return reply;
    }
    let SlackRoute::Supervisor(routed) = route_owner(pool, admitted).await else {
        return reply;
    };
    let (principal, scope) = (&routed.principal, &routed.scope);
    let thread = scope.channel_key.split(':').nth(4).unwrap_or_default();
    let conversation = questions::Conversation::threaded(
        pool,
        principal,
        crate::chat::slack::PROVIDER,
        scope.key(),
        &admitted.channel,
        thread,
    );
    let conversation = match conversation.await {
        Ok(conversation) => conversation,
        Err(error) => {
            tracing::warn!(%error, "the questions of an owner chat were not read");
            return reply;
        }
    };
    let channel = OwnerChannel {
        channel_key: scope.channel_key.clone().into(),
        adapter: crate::chat::slack::PROVIDER,
        owner_authored: true,
    };
    let mut actor = channel.actor(principal, &admitted.message_ts, owner_text);
    actor.source_message_id = routed.source_message_id.clone();
    let reference = super::slack_turn::reply_thread_ts(&admitted.event)
        .map(|root| questions::Reference::Message(root.to_owned()));
    owner_commands::with_question(pool, &actor, &conversation, reference.as_ref(), reply).await
}

/// Acknowledges the owner's lane-routed message and opens its obligation; `None` (touching
/// nothing) for another author or a frame without a message ts.
pub async fn begin_lane_message(
    pool: &SqlitePool,
    frame: &Value,
    inbound: &super::router::Inbound,
    pane: &str,
) -> Option<LaneMessage> {
    let event = frame.pointer("/payload/event")?;
    let ts = event
        .get("ts")
        .and_then(Value::as_str)
        .filter(|ts| !ts.is_empty())?;
    let team = frame
        .pointer("/payload/team_id")
        .or_else(|| event.get("team"))
        .and_then(Value::as_str);
    owner_principal(pool, team, &inbound.user_id).await?;
    let thread = inbound.thread_id.clone().unwrap_or_else(|| ts.to_owned());
    let source_message_id = format!("{}/{ts}", inbound.channel_id);
    super::slack_turn::react(&inbound.channel_id, ts, "eyes", true).await;
    let request = obligations::open_and_arm(
        pool,
        &OwnerRequest {
            adapter: super::slack_turn::PLATFORM,
            conversation_id: &inbound.channel_id,
            source_message_id: &source_message_id,
            channel_id: Some(&inbound.channel_id),
            thread_id: Some(&thread),
            text: &inbound.text,
            resume: None,
        },
    )
    .await;
    Some(LaneMessage {
        request,
        channel: inbound.channel_id.clone(),
        ts: ts.to_owned(),
        thread,
        pane: pane.to_owned(),
        language: crate::supervisor::obligations::OwnerLanguage::detect(&inbound.text),
    })
}

/// Answers the owner's lane-routed message in its thread: where it went, or why it did not get
/// there (`error`) and what to do about it.
pub async fn finish_lane_message(lane: &LaneMessage, error: Option<&str>) {
    let text = super::discord_supervisor::lane_ack(lane.language, &lane.pane, error);
    let (end, done) = match error {
        Some(_) => (TurnEnd::Refused(&text), "x"),
        None => (TurnEnd::Answer(&text), "white_check_mark"),
    };
    let session = reply_session(&lane.channel, Some(&lane.thread));
    if lane.request.settle(Some(&session), end).await.is_some() {
        close_receipt(&lane.channel, &lane.ts, done).await;
    }
}

/// The dashboard's direct chat (`POST /api/sessions/{id}/chat`): the dashboard is the owner's
/// own surface, so the message is a turn of the supervisor's app conversation (the owner's work
/// tools, adapter `desktop`), answered into the session's transcript the dashboard streams and,
/// for a Slack session, in its Slack thread. It carries a request like every other owner
/// message. Without a ready engine the owner is told so; no other model answers instead.
pub async fn try_dashboard(
    pool: &SqlitePool,
    key: &crate::chat::session::SessionKey,
    text: &str,
) -> String {
    let request_id = format!("dashboard:{}", uuid::Uuid::new_v4());
    run_dashboard(pool, key, &request_id, text).await
}

/// A dashboard message as its request stores it.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DashboardTurn {
    pub key: crate::chat::session::SessionKey,
    pub request_id: String,
    pub text: String,
}

/// The dashboard message `request_id`: one of the owner's direct commands is carried out by the
/// hub; any other message goes to the supervisor's message route as the owner's, in his default
/// session. A Slack session's reply is posted in its thread; a web session's is read by the
/// dashboard from the route. Returns the command's reply, or what the owner is told when the
/// message was not taken; empty once the route has it.
pub async fn run_dashboard(
    pool: &SqlitePool,
    key: &crate::chat::session::SessionKey,
    request_id: &str,
    text: &str,
) -> String {
    let Some(owner) = owner_turn::owner_principal(pool).await else {
        return crate::locale::text(
            crate::config::SLACK_NO_OWNER_HINT.0,
            crate::config::SLACK_NO_OWNER_HINT.1,
        );
    };
    let runtime = owner_turn::engine().map(|engine| engine.runtime());
    let held = owner_commands::hold_questions(text);
    if let Some(reply) =
        owner_turn::hub_command(pool, runtime.as_deref(), None, Some(&owner), text).await
    {
        drop(held);
        Box::pin(crate::supervisor::obligations::show_reopened(pool)).await;
        crate::runtime_signals::notify_messages_changed();
        return reply;
    }
    drop(held);
    use crate::supervisor::messages::{Origin, Place, Reply, SenderIn, Submission};
    let reply = if key.platform == super::slack_turn::PLATFORM {
        Reply::Messenger {
            session: reply_session(&key.channel_id, key.thread_id.as_deref()),
        }
    } else {
        Reply::App {
            client: key.storage_key(),
        }
    };
    let submitted = match super::intake::supervisor_route() {
        Ok(route) => {
            route
                .submit(Submission {
                    request_id: request_id.to_owned(),
                    sender: SenderIn::Person(owner),
                    origin: Origin {
                        surface: ChannelProvider::DESKTOP,
                        place: Place::Private,
                        reply,
                    },
                    text: text.to_owned(),
                    session: None,
                    cwd: None,
                })
                .await
        }
        Err(error) => Err(error),
    };
    crate::runtime_signals::notify_messages_changed();
    match submitted {
        Ok(_) => String::new(),
        Err(error) => super::intake::refusal_text(&error),
    }
}

