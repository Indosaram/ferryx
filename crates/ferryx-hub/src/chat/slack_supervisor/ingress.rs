use super::*;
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
    conversation: &dyn SupervisorConversation,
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
    let request = open_owner_request(pool, admitted, &routed.source_message_id, &owner_text).await;
    let session = reply_session(&admitted.channel, admitted.reply_thread.as_deref());
    let lock = super::slack_turn::session_lock(&storage_key);
    let _turn = lock.lock().await;
    request.started().await;
    persist_session(pool, &admitted.key).await;
    if let Err(error) = super::transcript::record_owner_message(
        pool,
        &storage_key,
        super::slack_turn::PLATFORM,
        &routed.source_message_id,
        prepared,
    )
    .await
    {
        tracing::warn!(%error, "supervisor slack message was not stored");
    }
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
    let guard = TurnGuard::register(&routed.scope, actor, reply_reference);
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
    let (model, failure) = match reply {
        Ok(text) => (super::slack_turn::outgoing_text(&text), None),
        Err(error) => {
            tracing::warn!(%error, "supervisor conversation turn failed");
            (
                crate::meta::omo_client::owner_failure_text(&error),
                Some(error),
            )
        }
    };
    let (model, claims) = super::report_claims::strip_reply(&model);
    let chose_silence = super::reply::is_explicit_silence(&model);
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
    if text.trim().is_empty() {
        if chose_silence {
            // The turn left nothing the owner must read: the silence is his answer.
            request.settle(None, TurnEnd::Silence).await;
            close_receipt(&admitted.channel, &admitted.message_ts, "white_check_mark").await;
        } else {
            // An empty turn answered nothing: the request stays open (and keeps its read
            // receipt) and the lead continues once.
            request.settle(None, TurnEnd::Nothing).await;
        }
        continue_open_requests(pool, admitted, &routed, conversation).await;
        return Some(String::new());
    }
    let (end, done) = match &failure {
        Some(error) => (
            TurnEnd::Failed {
                error,
                notice: &text,
            },
            "x",
        ),
        None => (TurnEnd::Answer(&text), "white_check_mark"),
    };
    let posted = request.settle(Some(&session), end).await;
    if let Some(ts) = posted
        .and_then(|posted| posted.ts)
        .filter(|_| failure.is_none())
    {
        remember_question(pool, &routed, &ts).await;
    }
    if let Err(error) = super::transcript::record(pool, &storage_key, "assistant", &text).await {
        tracing::warn!(%error, "supervisor slack reply was not stored");
    }
    let target = super::report_claims::Target {
        session_key: storage_key.clone(),
        channel: admitted.channel.clone(),
        thread: admitted.reply_thread.clone(),
        cwd: crate::hub_env::var_os("HOME")
            .map(std::path::PathBuf::from)
            .unwrap_or_default(),
    };
    super::report_claims::record_and_schedule(pool, &target, claims, super::report_claims::delay())
        .await;
    super::slack_turn::react(&admitted.channel, &admitted.message_ts, "eyes", false).await;
    super::slack_turn::react(&admitted.channel, &admitted.message_ts, done, true).await;
    continue_open_requests(pool, admitted, &routed, conversation).await;
    Some(text)
}

/// Remembers the message that carried the newest open question of this conversation, so the
/// owner's reply to it answers the question.
async fn remember_question(pool: &SqlitePool, routed: &Routed, ts: &str) {
    if let Err(error) = sqlx::query(
        "UPDATE supervisor_questions SET question_message_ts = ? WHERE question_id = (
            SELECT question_id FROM supervisor_questions
             WHERE owner_principal = ? AND adapter = 'slack' AND conversation_id = ?
               AND status = 'open' AND question_message_ts IS NULL
             ORDER BY created_at DESC LIMIT 1)",
    )
    .bind(ts)
    .bind(&routed.principal)
    .bind(routed.scope.key())
    .execute(pool)
    .await
    {
        tracing::warn!(%error, "supervisor question message reference was not stored");
    }
}

/// Acknowledges the owner's message and opens its request, which can run its turn again.
pub(super) async fn open_owner_request(
    pool: &SqlitePool,
    admitted: &Admitted,
    source_message_id: &str,
    owner_text: &str,
) -> OpenRequest {
    super::slack_turn::react(&admitted.channel, &admitted.message_ts, "eyes", true).await;
    obligations::open_and_arm(
        pool,
        &OwnerRequest {
            adapter: super::slack_turn::PLATFORM,
            conversation_id: &admitted.channel,
            source_message_id,
            channel_id: Some(&admitted.channel),
            thread_id: admitted.reply_thread.as_deref(),
            text: owner_text,
            resume: Some(&Resume::Slack(Box::new(admitted.clone()))),
        },
    )
    .await
}

/// The owner's message is the supervisor's but its thread could not be bound: the owner is
/// told so in the same thread (never answered by the legacy persona instead).
pub(super) async fn refuse_unbound(
    pool: &SqlitePool,
    admitted: &Admitted,
    source_message_id: &str,
) -> String {
    let owner_text = owner_authored_text(&admitted.event, &admitted.bot_user);
    let request = open_owner_request(pool, admitted, source_message_id, &owner_text).await;
    request
        .settle(
            Some(&reply_session(
                &admitted.channel,
                admitted.reply_thread.as_deref(),
            )),
            TurnEnd::Failed {
                error: "BIND_FAILED",
                notice: BIND_FAILED_NOTICE,
            },
        )
        .await;
    close_receipt(&admitted.channel, &admitted.message_ts, "x").await;
    BIND_FAILED_NOTICE.to_owned()
}

/// Cataly's stop gate for this channel: when the lead turn settled and owner requests here are
/// still unanswered, it continues once with the notice listing them, in the thread of the
/// message whose turn just settled. The continuation carries no owner turn, so its work tools
/// act for nobody: it answers from what it knows and starts nothing. A delivered answer answers
/// every listed request.
pub(super) async fn continue_open_requests(
    pool: &SqlitePool,
    admitted: &Admitted,
    routed: &Routed,
    conversation: &dyn SupervisorConversation,
) {
    let continuation = match crate::supervisor::obligations::take_continuation(
        pool,
        "slack",
        &admitted.channel,
        admitted.reply_thread.as_deref(),
        chrono::Utc::now(),
    )
    .await
    {
        Ok(Some(continuation)) => continuation,
        Ok(None) => return,
        Err(error) => {
            tracing::warn!(%error, "open Slack owner requests were not read");
            return;
        }
    };
    let attribution = crate::usage::CallCause::new("owner_continuation:slack")
        .events([format!("slack:{}", routed.source_message_id)]);
    let reply = crate::usage::with_cause(
        attribution,
        conversation.converse(&routed.scope, 0, &continuation.notice),
    )
    .await;
    let reply = reply.map(|text| super::slack_turn::outgoing_text(&text));
    let notice;
    let end = match &reply {
        Ok(text) if text.trim().is_empty() || super::reply::is_explicit_silence(text) => {
            TurnEnd::Nothing
        }
        Ok(text) => TurnEnd::Answer(text),
        Err(error) => {
            tracing::warn!(%error, "slack lead continuation failed");
            notice = crate::meta::omo_client::owner_failure_text(error);
            TurnEnd::Failed {
                error,
                notice: &notice,
            }
        }
    };
    let session = reply_session(&admitted.channel, admitted.reply_thread.as_deref());
    continuation.settle(pool, &session, end).await;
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
    let request = obligations::open_and_arm(
        pool,
        &OwnerRequest {
            adapter: ChannelProvider::Desktop.as_str(),
            conversation_id: crate::supervisor::app_work::APP_CHANNEL,
            source_message_id: request_id,
            channel_id: None,
            thread_id: None,
            text,
            resume: Some(&Resume::Dashboard {
                key: key.clone(),
                request_id: request_id.to_owned(),
                text: text.to_owned(),
            }),
        },
    )
    .await;
    let lock = super::slack_turn::session_lock(&storage_key);
    let _turn = lock.lock().await;
    if let Err(error) = super::transcript::record_owner_message(
        pool,
        &storage_key,
        ChannelProvider::Desktop.as_str(),
        request_id,
        text,
    )
    .await
    {
        tracing::warn!(%error, "dashboard owner message was not stored");
    }
    let answer = match engine() {
        Err(_) => Err((
            "MHC_NOT_RUNNING".to_owned(),
            ENGINE_UNAVAILABLE_NOTICE.to_owned(),
        )),
        Ok(conversation) => {
            request.started().await;
            dashboard_turn(pool, conversation.as_ref(), &storage_key, request_id, text)
                .await
                .map_err(|error| {
                    tracing::warn!(%error, "dashboard supervisor turn failed");
                    let notice = crate::meta::omo_client::owner_failure_text(&error);
                    (error, notice)
                })
        }
    };
    let (reply, end) = match &answer {
        Ok((reply, true)) if reply.trim().is_empty() => (reply, TurnEnd::Silence),
        Ok((reply, false)) if reply.trim().is_empty() => (reply, TurnEnd::Nothing),
        Ok((reply, _)) => (reply, TurnEnd::Answer(reply)),
        Err((error, notice)) => (notice, TurnEnd::Failed { error, notice }),
    };
    if !reply.trim().is_empty() {
        if let Err(error) = super::transcript::record(pool, &storage_key, "assistant", reply).await
        {
            tracing::warn!(%error, "dashboard supervisor reply was not stored");
        }
    }
    // The dashboard streams the transcript; a Slack session also reads it in its thread.
    let session = (key.platform == super::slack_turn::PLATFORM)
        .then(|| reply_session(&key.channel_id, key.thread_id.as_deref()));
    request.settle(session.as_ref(), end).await;
    crate::dashboard_api::notify_messages_changed();
    reply.clone()
}

/// The rendered reply, and whether the supervisor chose silence.
async fn dashboard_turn(
    pool: &SqlitePool,
    conversation: &dyn SupervisorConversation,
    storage_key: &str,
    request_id: &str,
    text: &str,
) -> Result<(String, bool), String> {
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
    let answer = crate::usage::with_cause(
        cause,
        conversation.converse(
            &crate::supervisor::app_work::app_scope(),
            guard.token(),
            &message,
        ),
    )
    .await?;
    let outcomes = guard.outcomes();
    let silent = super::reply::is_explicit_silence(&answer);
    let model = if silent {
        String::new()
    } else {
        super::slack_turn::outgoing_text(&answer)
    };
    Ok((
        super::discord_supervisor::render_reply(&model, &outcomes),
        silent,
    ))
}

/// Code and text of the reply an owner message gets when no ready mhc engine runs in this
/// daemon to take it.
pub const ENGINE_UNAVAILABLE_NOTICE: &str = "MHC_NOT_RUNNING: the supervisor engine is not running on this hub, so new work cannot be started. Earlier conversations stay readable; nothing was registered.";

/// Answers an owner message the supervisor owns ([`route`]: the owner, a DM or bound channel)
/// with [`ENGINE_UNAVAILABLE_NOTICE`] when no ready engine can take it, whether the engine is
/// absent or not ready: the legacy omo turn never answers the owner instead. Returns false,
/// touching nothing, for a message that is not the owner's (it keeps its omo turn).
pub async fn refuse_without_engine(pool: &SqlitePool, admitted: &Admitted) -> bool {
    if matches!(route_owner(pool, admitted).await, SlackRoute::Legacy) {
        return false;
    }
    let storage_key = admitted.key.storage_key();
    persist_session(pool, &admitted.key).await;
    let source = format!("{}/{}", admitted.channel, admitted.message_ts);
    if let Err(error) = super::transcript::record_owner_message(
        pool,
        &storage_key,
        super::slack_turn::PLATFORM,
        &source,
        &admitted.text,
    )
    .await
    {
        tracing::warn!(%error, "supervisor slack message was not stored");
    }
    if let Err(error) =
        super::transcript::record(pool, &storage_key, "assistant", ENGINE_UNAVAILABLE_NOTICE).await
    {
        tracing::warn!(%error, "supervisor unavailable reply was not stored");
    }
    let owner_text = owner_authored_text(&admitted.event, &admitted.bot_user);
    let request = open_owner_request(pool, admitted, &source, &owner_text).await;
    request
        .settle(
            Some(&reply_session(
                &admitted.channel,
                admitted.reply_thread.as_deref(),
            )),
            TurnEnd::Failed {
                error: "MHC_NOT_RUNNING",
                notice: ENGINE_UNAVAILABLE_NOTICE,
            },
        )
        .await;
    close_receipt(&admitted.channel, &admitted.message_ts, "x").await;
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
