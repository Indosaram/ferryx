use super::*;
use crate::chat::owner_turn::{Ended, Exchange, Failure, Reply};
use crate::supervisor::app_work::OwnerChannel;
use crate::chat::slack_turn::{reply_session, say};
use crate::supervisor::obligations::{self, OpenRequest, OwnerRequest, Resume, TurnEnd};

/// Swaps the read receipt of the owner's message for how its turn ended.
async fn close_receipt(channel: &str, ts: &str, done: &str) {
    super::slack_turn::react(channel, ts, "eyes", false).await;
    super::slack_turn::react(channel, ts, done, true).await;
}

pub(super) fn thread_hold_command(text: &str) -> Option<bool> {
    let normalized = text
        .trim()
        .trim_end_matches(['.', '!'])
        .trim()
        .to_lowercase();
    match normalized.as_str() {
        "/hold" | "/pause" | "hold" | "pause" | "멈춰" | "기다려" => Some(true),
        "/continue" | "continue" | "계속해" => Some(false),
        _ => None,
    }
}

/// The owner's own words in `root`, the thread root a reply was enriched with, when the owner
/// wrote it and it is not the message itself. A root by the bot or anyone else is not the
/// owner's request.
pub(super) fn owner_thread_root(
    root: &Value,
    admitted: &Admitted,
    principal: &str,
) -> Option<String> {
    let owner = principal.rsplit(':').next()?;
    let root_ts = root.get("ts").and_then(Value::as_str)?;
    let user = root.get("user").and_then(Value::as_str)?;
    if root_ts == admitted.message_ts || user != owner {
        return None;
    }
    Some(owner_authored_text(root, &admitted.bot_user)).filter(|text| !text.is_empty())
}

/// Runs one owner Slack message through the supervisor. Returns the posted reply, or `None`
/// when the message is not the supervisor's (the caller then keeps the legacy path). The
/// caller has already deduplicated live and backfilled deliveries.
pub async fn try_handle(
    config: &SlackTurnConfig,
    pool: &SqlitePool,
    admitted: &Admitted,
    prepared: &str,
    thread_root: Option<&Value>,
    conversation: &dyn Conversation,
) -> Option<String> {
    let routed = match route_owner(pool, admitted).await {
        SlackRoute::Supervisor(routed) => routed,
        SlackRoute::Legacy => return None,
        SlackRoute::BindFailed { source_message_id } => {
            return Some(refuse_unbound(pool, admitted, &source_message_id).await);
        }
    };
    let owner_text = owner_authored_text(&admitted.event, &admitted.bot_user);
    if let (Some(command), Some(thread_ts)) = (
        thread_hold_command(&owner_text),
        admitted.reply_thread.as_deref(),
    ) {
        if crate::supervisor::hold::thread_has_active_lane(pool, &admitted.channel, thread_ts)
            .await
            .unwrap_or(false)
        {
            let reply = if command {
                match crate::supervisor::hold::slack_thread_command(
                    pool,
                    &conversation.runtime(),
                    &admitted.channel,
                    thread_ts,
                    &routed.principal,
                )
                .await
                {
                    Ok(held) => {
                        let names = held
                            .iter()
                            .map(|entry| {
                                entry
                                    .split_once(':')
                                    .map_or(entry.as_str(), |(lane, _)| lane)
                            })
                            .collect::<Vec<_>>();
                        if names.is_empty() {
                            "No working lanes in this thread needed a hold.".to_owned()
                        } else {
                            format!("Held lanes: {}.", names.join(", "))
                        }
                    }
                    Err(error) => {
                        if error.message.starts_with("not held") {
                            error.message
                        } else {
                            format!("not held: {}", error.message)
                        }
                    }
                }
            } else {
                match crate::supervisor::hold::resume_slack_thread(
                    pool,
                    &admitted.channel,
                    thread_ts,
                )
                .await
                {
                    Ok(held) => {
                        let names = held
                            .iter()
                            .map(|entry| {
                                entry
                                    .split_once(':')
                                    .map_or(entry.as_str(), |(lane, _)| lane)
                            })
                            .collect::<Vec<_>>();
                        if names.is_empty() {
                            "No held lanes in this thread to continue.".to_owned()
                        } else {
                            format!("Continued lanes: {}.", names.join(", "))
                        }
                    }
                    Err(error) => format!("continue failed: {error}"),
                }
            };
            say(
                pool,
                &admitted.channel,
                admitted.reply_thread.as_deref(),
                &reply,
            )
            .await;
            return Some(reply);
        }
    }
    let storage_key = admitted.key.storage_key();
    let exchange = exchange(pool, admitted, &routed.source_message_id, &owner_text);
    let request = open_request(admitted, &exchange).await;
    persist_session(pool, &admitted.key).await;
    let _turn = exchange.begin(&request, prepared).await;
    let actor = ActorContext {
        principal: routed.principal.clone(),
        source_adapter: ChannelProvider::Slack,
        source_message_id: routed.source_message_id.clone(),
        source_body: owner_text.clone(),
        original_body: thread_root
            .and_then(|root| owner_thread_root(root, admitted, &routed.principal)),
        channel_binding_id: routed.channel_binding_id.clone(),
        choices: OwnerChoices {
            project_id: routed.project_id.clone(),
            ..OwnerChoices::default()
        },
    };
    let reply_reference = super::slack_turn::reply_thread_ts(&admitted.event)
        .map(str::to_owned)
        .or_else(|| {
            admitted
                .event
                .pointer("/message/ts")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .or_else(|| {
            admitted
                .event
                .get("quoted_message_ts")
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
    // The same matching as every owner channel; a Slack thread reply names the thread root.
    let question = owner_turn::answered_question(
        pool,
        &routed.principal,
        &OwnerChannel {
            channel_key: format!("slack:{}", admitted.channel).into(),
            adapter: ChannelProvider::Slack,
            owner_authored: true,
        },
        &admitted.key,
        &owner_text,
        reply_reference.as_deref(),
        reply_reference.as_deref(),
    )
    .await;
    let guard = TurnGuard::register(&routed.scope, actor, question);
    let turn = guard.generation;
    // Cron deliveries mirrored into this session ride on the turn, consumed only on success.
    let briefings = crate::mirror::peek_pending_cron_briefings(pool, &storage_key)
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "cron briefings were not loaded");
            None
        });
    let message = conversation_message(
        &routed,
        &owner_text,
        prepared,
        briefings.as_ref().map(|briefings| briefings.text.as_str()),
    );
    // Only the owner's own words close record items he names; quoted text closes nothing.
    let mut message = crate::supervisor::project_record::owner_turn_message(
        pool,
        &owner_text,
        &message,
        chrono::Utc::now(),
    )
    .await;
    // The bot's own latest posts in this thread (the root is already quoted in `prepared`).
    // A block counts as seen per engine generation, so a restarted engine sees it again.
    let engine = format!("supervisor:{}", conversation.engine_generation());
    let thread_turn = super::slack_turn::thread_context::ThreadTurn {
        key: &admitted.key,
        bot: Some(admitted.bot_user.as_str()),
        answering: Some(admitted.message_ts.as_str()),
        root_quoted: thread_root.is_some(),
        fresh_engine: false,
        engine: &engine,
    };
    let thread = super::slack_turn::thread_context::load(&thread_turn).await;
    if let Some(thread) = &thread {
        message.push_str("\n\n");
        message.push_str(&thread.block);
    }
    // Only the owner's own words, without task-only lines, with their provenance, appended to
    // the owner-message log: no engine turn per message (the periodic digest learns them). A
    // source already queued or ingested (a backfill replay) is not queued again.
    let learn = async {
        if owner_text.is_empty() {
            return;
        }
        crate::supervisor::memory::queue_owner_text(
            pool,
            &routed.principal,
            ChannelProvider::Slack,
            &routed.source_message_id,
            routed.project_id.as_deref(),
            &owner_text,
        )
        .await;
    };
    let status_message = super::slack_turn::TurnStatus::start(
        config,
        &admitted.key,
        Some(admitted.channel.as_str()),
        admitted.reply_thread.as_deref(),
        &owner_text,
    );
    // Registered like an omo turn, so `/omo-stop` ends it.
    let registration = super::turns::begin(&storage_key, &admitted.channel);
    let attribution = crate::usage::CallCause::new("owner_message:slack")
        .events([format!("slack:{}", routed.source_message_id)]);
    let converse = crate::usage::with_cause(attribution, async {
        let Some(mut cancel) = super::turns::cancelled(&storage_key) else {
            return conversation.converse(&routed.scope, turn, &message).await;
        };
        tokio::select! {
            reply = conversation.converse(&routed.scope, turn, &message) => reply,
            Ok(_) = cancel.wait_for(|stop| *stop) => Err(STOPPED.to_owned()),
        }
    });
    let (reply, ()) = tokio::join!(converse, learn);
    drop(registration);
    let mut record = guard.record();
    drop(guard);
    if let Some(status_message) = status_message {
        let outcome = match &reply {
            Ok(_) => Ok(()),
            Err(error) if error == STOPPED => Err("stopped by the owner".to_owned()),
            Err(error) => Err(error.clone()),
        };
        status_message.finish(outcome).await;
    }
    if matches!(&reply, Err(error) if error == STOPPED) {
        tracing::info!(session = %storage_key, "supervisor turn stopped by the owner");
        // The owner stopped it: nobody continues it or reminds him of it.
        request.settle(None, TurnEnd::Stopped).await;
        super::slack_turn::react(&admitted.channel, &admitted.message_ts, "eyes", false).await;
        return Some(String::new());
    }
    if reply.is_ok() {
        if let Some(thread) = &thread {
            thread.delivered();
        }
        if let Some(briefings) = &briefings {
            if let Err(error) =
                crate::mirror::mark_cron_briefings_injected(pool, &briefings.message_ids).await
            {
                tracing::warn!(%error, "cron briefings were not marked injected");
            }
        }
    }
    let model = match &reply {
        Ok(text) => super::slack_turn::outgoing_text(text),
        Err(error) => {
            tracing::warn!(%error, "supervisor conversation turn failed");
            crate::meta::omo_client::owner_failure_text(error)
        }
    };
    let (model, claims) = super::report_claims::strip_reply(&model);
    let cited = owned_goals_cited(pool, &routed.principal, &model).await;
    record.cites_owned_goal = !cited.is_empty();
    record.stalled = stalled_goal(
        pool,
        &routed.principal,
        &cited,
        &admitted.channel,
        admitted.reply_thread.as_deref(),
    )
    .await;
    let text = render_reply(&model, &record);
    let turn = match reply {
        Ok(_) => Ok(Reply {
            text,
            silent: super::reply::is_explicit_silence(&model),
        }),
        Err(error) => Err(Failure {
            error,
            notice: text,
        }),
    };
    let ended = exchange.settle(&request, &turn).await;
    if matches!(ended, Ended::Answered { .. } | Ended::Failed { .. }) {
        let target = super::report_claims::Target {
            session_key: storage_key,
            channel: admitted.channel.clone(),
            thread: admitted.reply_thread.clone(),
            cwd: crate::hub_env::var_os("HOME")
                .map(std::path::PathBuf::from)
                .unwrap_or_default(),
        };
        let delay = super::report_claims::delay();
        super::report_claims::record_and_schedule(pool, &target, claims, delay).await;
    }
    match ended {
        // The request stays open and keeps its read receipt; the lead continues once.
        Ended::Nothing => {}
        Ended::Failed { .. } | Ended::NoOwner => {
            close_receipt(&admitted.channel, &admitted.message_ts, "x").await;
        }
        Ended::Answered { .. } | Ended::Silent => {
            close_receipt(&admitted.channel, &admitted.message_ts, "white_check_mark").await;
        }
    }
    // The continuation carries no owner turn, so its work tools act for nobody: it answers from
    // what it knows and starts nothing.
    exchange
        .continue_open_requests(|notice| async move {
            let cause = crate::usage::CallCause::new("owner_continuation:slack")
                .events([format!("slack:{}", routed.source_message_id)]);
            let turn = conversation.converse(&routed.scope, 0, &notice);
            slack_reply(crate::usage::with_cause(cause, turn).await)
        })
        .await;
    Some(match turn {
        Ok(reply) => reply.text,
        Err(failure) => failure.notice,
    })
}

/// The engine's answer as Slack posts it.
fn slack_reply(answer: Result<String, String>) -> Result<Reply, Failure> {
    match answer {
        Ok(text) => {
            let silent = super::reply::is_explicit_silence(&text);
            let text = match silent {
                true => String::new(),
                false => super::slack_turn::outgoing_text(&text),
            };
            Ok(Reply { text, silent })
        }
        Err(error) => {
            let notice = crate::meta::omo_client::owner_failure_text(&error);
            Err(Failure { error, notice })
        }
    }
}

/// The owner's message as an exchange in its Slack thread. `text` is what he wrote himself.
fn exchange<'a>(
    pool: &'a SqlitePool,
    admitted: &'a Admitted,
    source_message_id: &str,
    text: &'a str,
) -> Exchange<'a> {
    let thread_id = admitted.reply_thread.as_deref();
    Exchange {
        pool,
        adapter: ChannelProvider::Slack,
        conversation_id: admitted.channel.clone(),
        source_message_id: source_message_id.to_owned(),
        channel_id: Some(&admitted.channel),
        thread_id,
        text,
        transcript: admitted.key.storage_key(),
        reply: Some(reply_session(&admitted.channel, thread_id)),
    }
}

/// Acknowledges the owner's message and opens its request, which can run its turn again.
async fn open_request(admitted: &Admitted, exchange: &Exchange<'_>) -> OpenRequest {
    super::slack_turn::react(&admitted.channel, &admitted.message_ts, "eyes", true).await;
    let resume = Resume::Slack(Box::new(admitted.clone()));
    let request = exchange.open(Some(&resume)).await;
    // The request is durable: a restart runs it again instead of the backfill.
    crate::chat::intake::keep(
        exchange.pool,
        super::slack_turn::PLATFORM,
        &admitted.channel,
        &admitted.message_ts,
    )
    .await;
    request
}

/// Answers the owner's message with `failure` instead of a turn, in its own thread.
async fn refuse(pool: &SqlitePool, admitted: &Admitted, source_message_id: &str, failure: Failure) {
    let owner_text = owner_authored_text(&admitted.event, &admitted.bot_user);
    let exchange = exchange(pool, admitted, source_message_id, &owner_text);
    let request = open_request(admitted, &exchange).await;
    persist_session(pool, &admitted.key).await;
    exchange.settle(&request, &Err(failure)).await;
    close_receipt(&admitted.channel, &admitted.message_ts, "x").await;
}

/// The owner's message is the supervisor's but its thread could not be bound: the owner is
/// told so in the same thread (never answered by the legacy persona instead).
pub(super) async fn refuse_unbound(
    pool: &SqlitePool,
    admitted: &Admitted,
    source_message_id: &str,
) -> String {
    let failure = Failure {
        error: "BIND_FAILED".to_owned(),
        notice: BIND_FAILED_NOTICE.to_owned(),
    };
    refuse(pool, admitted, source_message_id, failure).await;
    BIND_FAILED_NOTICE.to_owned()
}

/// Acknowledges the owner's lane-routed message and opens its obligation; `None` (touching
/// nothing) for another author or a frame without a message ts.
pub(crate) async fn begin_lane_message(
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
pub(crate) async fn finish_lane_message(lane: &LaneMessage, error: Option<&str>) {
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

/// One turn of the dashboard message `request_id`.
pub(crate) async fn run_dashboard(
    pool: &SqlitePool,
    key: &crate::chat::session::SessionKey,
    request_id: &str,
    text: &str,
) -> String {
    let storage_key = key.storage_key();
    let exchange = Exchange {
        pool,
        adapter: ChannelProvider::Desktop,
        conversation_id: crate::supervisor::app_work::APP_CHANNEL.to_owned(),
        source_message_id: request_id.to_owned(),
        channel_id: None,
        thread_id: None,
        text,
        transcript: storage_key.clone(),
        // The dashboard streams the transcript; a Slack session also reads it in its thread.
        reply: (key.platform == super::slack_turn::PLATFORM)
            .then(|| reply_session(&key.channel_id, key.thread_id.as_deref())),
    };
    let request = exchange
        .open(Some(&Resume::Dashboard {
            key: key.clone(),
            request_id: request_id.to_owned(),
            text: text.to_owned(),
        }))
        .await;
    // An owner command waits for no turn and needs no engine.
    let command = crate::supervisor::owner_commands::handle(pool, text).await;
    let _turn = match command {
        Some(_) => None,
        None => Some(exchange.begin(&request, text).await),
    };
    let turn = match command {
        Some(reply) => {
            exchange.record("user", text).await;
            Ok(Reply {
                text: reply,
                silent: false,
            })
        }
        None => match owner_turn::engine() {
            None => Err(Failure::unavailable()),
            Some(conversation) => {
                dashboard_turn(pool, conversation.as_ref(), &storage_key, request_id, text).await
            }
        },
    };
    exchange.settle(&request, &turn).await;
    crate::dashboard_api::notify_messages_changed();
    match turn {
        Ok(reply) => reply.text,
        Err(failure) => failure.notice,
    }
}

async fn dashboard_turn(
    pool: &SqlitePool,
    conversation: &dyn Conversation,
    storage_key: &str,
    request_id: &str,
    text: &str,
) -> Result<Reply, Failure> {
    let guard = crate::supervisor::app_work::AppTurnGuard::begin(
        conversation.runtime().turns(),
        request_id,
        text,
    );
    let cause = crate::usage::CallCause::new("owner_message:dashboard")
        .events([format!("dashboard:{storage_key}")]);
    // The owner typed this in the dashboard: it closes the record items it names.
    let message =
        crate::supervisor::project_record::owner_turn_message(pool, text, text, chrono::Utc::now())
            .await;
    let scope = crate::supervisor::app_work::app_scope();
    let turn = conversation.converse(&scope, guard.token(), &message);
    let answer = slack_reply(crate::usage::with_cause(cause, turn).await)?;
    Ok(Reply {
        text: owner_turn::render_reply(&answer.text, &guard.outcomes()),
        ..answer
    })
}

/// Answers an owner message the supervisor owns ([`route`]: the owner, a DM or bound channel)
/// with [`owner_turn::ENGINE_UNAVAILABLE_NOTICE`] when no ready engine can take it, whether the engine is
/// absent or not ready: the legacy omo turn never answers the owner instead. Returns false,
/// touching nothing, for a message that is not the owner's (it keeps its omo turn).
pub async fn refuse_without_engine(pool: &SqlitePool, admitted: &Admitted) -> bool {
    if matches!(route_owner(pool, admitted).await, SlackRoute::Legacy) {
        return false;
    }
    let source = format!("{}/{}", admitted.channel, admitted.message_ts);
    refuse(pool, admitted, &source, Failure::unavailable()).await;
    true
}

/// The owner's message the supervisor cannot take on this path: a slash-command turn.
pub const OWNER_SLASH_NOTICE: &str = "SUPERVISOR_OWNER_ROUTE: your messages are answered by your supervisor, and a slash-command turn does not reach it, so nothing was started. Send it as a DM, or mention the bot in a thread.";

/// The owner's message on a hub that has no supervisor owner for him.
pub const OWNER_NOT_SET_UP_NOTICE: &str = "SUPERVISOR_NOT_SET_UP: your messages are answered by your supervisor, but this hub has no supervisor owner for you yet, so nothing was started. Run `ferryx hub setup` (or the desktop Supervisor setup) first.";

/// Answers the owner's message that no supervisor route took ([`route_owner`] read it as not
/// the supervisor's: a slash-command turn has no event, or no supervisor owner principal
/// matches him) with a typed notice in its thread. omo never answers the owner.
pub async fn refuse_owner_route(pool: &SqlitePool, admitted: &Admitted) {
    let team = team_of(admitted);
    let notice = match owner_principal(pool, team.as_deref(), &admitted.user).await {
        Some(_) => OWNER_SLASH_NOTICE,
        None => OWNER_NOT_SET_UP_NOTICE,
    };
    let storage_key = admitted.key.storage_key();
    persist_session(pool, &admitted.key).await;
    if let Err(error) = super::transcript::record(pool, &storage_key, "assistant", notice).await {
        tracing::warn!(%error, "the owner route refusal was not stored");
    }
    say(
        pool,
        &admitted.channel,
        admitted.reply_thread.as_deref(),
        notice,
    )
    .await;
}
