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
    let context = SlackContext {
        config,
        pool,
        admitted,
        routed: &routed,
        owner_text: &owner_text,
        prepared,
        root_quoted: thread_root.is_some(),
        carried: Mutex::default(),
    };
    let scope = &routed.scope;
    let thread = scope.channel_key.split(':').nth(4).unwrap_or_default();
    let origin = TurnOrigin {
        principal: Some(routed.principal.clone()),
        source_message_id: Some(routed.source_message_id.clone()),
        original_body: thread_root
            .and_then(|root| owner_thread_root(root, admitted, &routed.principal)),
        project_id: routed.project_id.clone(),
        thread: Some((admitted.channel.clone(), thread.to_owned())),
        conversation_id: Some(scope.key()),
    };
    // A Slack thread reply names the thread root; any other reply names the quoted message.
    let reply_to = super::slack_turn::reply_thread_ts(&admitted.event).or_else(|| {
        let quoted = admitted.event.get("quoted_message_ts");
        let replied = admitted.event.pointer("/message/ts");
        replied
            .and_then(Value::as_str)
            .or_else(|| quoted.and_then(Value::as_str))
    });
    let channel = OwnerChannel {
        channel_key: scope.channel_key.clone().into(),
        adapter: ChannelProvider::SLACK,
        owner_authored: true,
    };
    let message = OwnerMessage::new(
        pool,
        channel,
        admitted.key.clone(),
        &admitted.message_ts,
        &admitted.channel,
        &owner_text,
    )
    .in_exchange(exchange(
        pool,
        admitted,
        &routed.source_message_id,
        &owner_text,
    ))
    .replying_to(reply_to)
    .placed(origin, &context, prepared);
    let request = open_request(admitted, &message.exchange).await;
    persist_session(pool, &admitted.key).await;
    let outcome = match message.command(&request, Some(conversation)).await {
        Some(outcome) => outcome,
        None => {
            let binding = routed.channel_binding_id.clone();
            message.answer(&request, conversation, binding).await
        }
    };
    match outcome.ended {
        // The request stays open and keeps its read receipt; the lead continues once.
        Ended::Nothing => {}
        Ended::Stopped => {
            super::slack_turn::react(&admitted.channel, &admitted.message_ts, "eyes", false).await;
        }
        Ended::Failed { .. } | Ended::NoOwner => {
            close_receipt(&admitted.channel, &admitted.message_ts, "x").await;
        }
        Ended::Answered { .. } | Ended::Silent => {
            close_receipt(&admitted.channel, &admitted.message_ts, "white_check_mark").await;
        }
    }
    if matches!(outcome.ended, Ended::Answered { .. } | Ended::Failed { .. }) {
        context.measure_claims().await;
    }
    Some(outcome.text)
}

/// What Slack adds around the owner's turn: the message's Slack context, his live status
/// message and Slack's own text filters.
struct SlackContext<'a> {
    config: &'a SlackTurnConfig,
    pool: &'a SqlitePool,
    admitted: &'a Admitted,
    routed: &'a Routed,
    owner_text: &'a str,
    /// The message with its quoted thread root, forwards and attachments.
    prepared: &'a str,
    root_quoted: bool,
    carried: Mutex<Carried>,
}

/// What the turn under way carries, kept until it ends.
#[derive(Default)]
struct Carried {
    briefings: Option<crate::mirror::CronBriefings>,
    thread: Option<super::slack_turn::thread_context::ThreadContext>,
    status: Option<super::slack_turn::TurnStatus>,
    claims: Vec<ExtractedClaim>,
}

impl SlackContext<'_> {
    fn carried(&self) -> MutexGuard<'_, Carried> {
        self.carried.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Schedules a check of what the posted answer claimed to have measured.
    async fn measure_claims(&self) {
        let claims = std::mem::take(&mut self.carried().claims);
        let target = report_claims::Target {
            session_key: self.admitted.key.storage_key(),
            channel: self.admitted.channel.clone(),
            thread: self.admitted.reply_thread.clone(),
            cwd: crate::hub_env::var_os("HOME")
                .map(std::path::PathBuf::from)
                .unwrap_or_default(),
        };
        report_claims::record_and_schedule(self.pool, &target, claims, report_claims::delay())
            .await;
    }
}

#[async_trait]
impl TurnContext for SlackContext<'_> {
    fn started(&self) {
        self.carried().status = super::slack_turn::TurnStatus::start(
            self.config,
            &self.admitted.key,
            Some(self.admitted.channel.as_str()),
            self.admitted.reply_thread.as_deref(),
            self.owner_text,
        );
    }

    async fn prompt(&self, engine: &dyn Conversation) -> String {
        // Cron deliveries mirrored into this session ride on the turn, consumed only on success.
        let storage_key = self.admitted.key.storage_key();
        let briefings = crate::mirror::peek_pending_cron_briefings(self.pool, &storage_key)
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "cron briefings were not loaded");
                None
            });
        let mut message = conversation_message(
            self.routed,
            self.owner_text,
            self.prepared,
            briefings.as_ref().map(|briefings| briefings.text.as_str()),
        );
        // The bot's own latest posts in this thread (the root is already quoted in `prepared`).
        // A block counts as seen per engine generation, so a restarted engine sees it again.
        let engine = format!("supervisor:{}", engine.engine_generation());
        let thread_turn = super::slack_turn::thread_context::ThreadTurn {
            key: &self.admitted.key,
            bot: Some(self.admitted.bot_user.as_str()),
            answering: Some(self.admitted.message_ts.as_str()),
            root_quoted: self.root_quoted,
            fresh_engine: false,
            engine: &engine,
        };
        let thread = super::slack_turn::thread_context::load(&thread_turn).await;
        if let Some(thread) = &thread {
            message.push_str("\n\n");
            message.push_str(&thread.block);
        }
        let mut carried = self.carried();
        carried.briefings = briefings;
        carried.thread = thread;
        message
    }

    fn outgoing(&self, text: String) -> String {
        let (text, claims) = report_claims::strip_reply(&text);
        self.carried().claims.extend(claims);
        super::slack_turn::outgoing_text(&text)
    }

    async fn finished(&self, turn: Result<(), &str>) {
        let (briefings, thread, status) = {
            let mut carried = self.carried();
            (
                carried.briefings.take(),
                carried.thread.take(),
                carried.status.take(),
            )
        };
        if let Some(status) = status {
            let outcome = turn.map_err(|error| match error {
                owner_turn::STOPPED => super::slack_turn::STOPPED_REASON.to_owned(),
                error => error.to_owned(),
            });
            status.finish(outcome).await;
        }
        if turn.is_err() {
            return;
        }
        if let Some(thread) = thread {
            thread.delivered();
        }
        if let Some(briefings) = briefings {
            if let Err(error) =
                crate::mirror::mark_cron_briefings_injected(self.pool, &briefings.message_ids).await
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
    if failure.is_some() {
        // The turn's questions are taken back with it, so its notice shows none to answer.
        record
            .outcomes
            .retain(|outcome| !matches!(outcome, SubmitOutcome::NeedsChoice { .. }));
    }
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
        let channel = &admitted.channel;
        questions::remember_message(pool, ChannelProvider::Slack, channel, &text, &ts).await;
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

/// Answers the owner's hub command ([`owner_turn::hub_command`]) in its thread. `held` keeps the
/// questions it gave back for this reply until that is stored.
async fn answer_command(
    pool: &SqlitePool,
    admitted: &Admitted,
    source_message_id: &str,
    owner_text: &str,
    reply: &str,
    held: Option<CommandReply>,
) {
    let exchange = exchange(pool, admitted, source_message_id, owner_text);
    let request = open_request(admitted, &exchange).await;
    persist_session(pool, &admitted.key).await;
    exchange.record_owner(owner_text).await;
    let answer = Ok(Reply {
        text: reply.to_owned(),
        silent: false,
    });
    exchange.settle(&request, &answer).await;
    drop(held);
    Box::pin(obligations::show_reopened(pool)).await;
    close_receipt(&admitted.channel, &admitted.message_ts, "white_check_mark").await;
}

/// `reply`, the hub's own answer to the owner's message, with the question a stop would hide
/// ([`owner_commands::with_question`]).
pub(crate) async fn keep_question(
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
        ChannelProvider::SLACK,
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
        adapter: ChannelProvider::SLACK,
        owner_authored: true,
    };
    let mut actor = channel.actor(principal, &admitted.message_ts, owner_text);
    actor.source_message_id = routed.source_message_id.clone();
    let reference = super::slack_turn::reply_thread_ts(&admitted.event)
        .map(|root| questions::Reference::Message(root.to_owned()));
    owner_commands::with_question(pool, &actor, &conversation, reference.as_ref(), reply).await
}

/// Answers the owner's message with `failure` instead of a turn, in its own thread.
async fn refuse(pool: &SqlitePool, admitted: &Admitted, source_message_id: &str, failure: Failure) {
    let owner_text = owner_authored_text(&admitted.event, &admitted.bot_user);
    let exchange = exchange(pool, admitted, source_message_id, &owner_text);
    let request = open_request(admitted, &exchange).await;
    persist_session(pool, &admitted.key).await;
    exchange.record_owner(&owner_text).await;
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

/// One turn of the dashboard message `request_id`.
pub async fn run_dashboard(
    pool: &SqlitePool,
    key: &crate::chat::session::SessionKey,
    request_id: &str,
    text: &str,
) -> String {
    let app = crate::supervisor::app_work::APP_CHANNEL;
    let message = OwnerMessage::new(pool, APP_TURNS, key.clone(), request_id, app, text)
        .in_exchange(Exchange {
            pool,
            adapter: ChannelProvider::DESKTOP,
            conversation_id: app.to_owned(),
            source_message_id: request_id.to_owned(),
            channel_id: None,
            thread_id: None,
            text,
            transcript: key.storage_key(),
            bot: String::new(),
            // The dashboard streams the transcript; a Slack session also reads it in its thread.
            reply: (key.platform == super::slack_turn::PLATFORM)
                .then(|| reply_session(&key.channel_id, key.thread_id.as_deref())),
        });
    let request = message
        .exchange
        .open(Some(&Resume::Dashboard {
            key: key.clone(),
            request_id: request_id.to_owned(),
            text: text.to_owned(),
        }))
        .await;
    let engine = owner_turn::engine();
    // An owner command waits for no turn and needs no engine.
    let outcome = match message.command(&request, engine.as_deref()).await {
        Some(outcome) => outcome,
        None => match engine {
            Some(engine) => message.answer(&request, engine.as_ref(), None).await,
            None => message.unavailable(&request).await,
        },
    };
    crate::runtime_signals::notify_messages_changed();
    outcome.text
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
    // A hub command needs no engine.
    let owner_text = owner_authored_text(&admitted.event, &admitted.bot_user);
    let held = owner_commands::hold_questions(&owner_text);
    if let Some(reply) = owner_turn::hub_command(pool, None, None, None, &owner_text).await {
        let reply = keep_question(pool, admitted, &owner_text, reply).await;
        answer_command(pool, admitted, &source, &owner_text, &reply, held).await;
        return true;
    }
    refuse(pool, admitted, &source, Failure::unavailable()).await;
    true
}

/// The owner's message on a hub that has no supervisor owner for him.
pub const OWNER_NOT_SET_UP_NOTICE: &str = "SUPERVISOR_NOT_SET_UP: your messages are answered by your supervisor, but this hub has no supervisor owner for you yet, so nothing was started. Run `ferryx hub setup` (or the desktop Supervisor setup) first.";

/// Answers the owner's message that no supervisor route took ([`route_owner`] read it as not
/// the supervisor's: no supervisor owner principal matches him) with the setup notice in its
/// thread. The owner's slash-command turns do not come here: they start in his supervisor
/// conversation.
pub async fn refuse_owner_route(pool: &SqlitePool, admitted: &Admitted) {
    let notice = OWNER_NOT_SET_UP_NOTICE;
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
