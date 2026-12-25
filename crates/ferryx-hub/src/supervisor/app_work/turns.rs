use super::*;
use crate::supervisor::execution_binding_of;

/// How a turn's message answers an open question.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum QuestionAnswer {
    /// The owner named the question (its id, or the app's answer to it): an answer that picks
    /// none of its options is refused.
    Named(String),
    /// A bare option number, bound to the question the chat's last reply asked: one that picks
    /// none of its options answers nothing, and the turn's submit is the model's own.
    Bare(String),
}

impl QuestionAnswer {
    pub(crate) fn id(&self) -> &str {
        match self {
            QuestionAnswer::Named(id) | QuestionAnswer::Bare(id) => id,
        }
    }
}

/// What one owner turn did through the typed work tools. The reply is rendered from this
/// record, never from the model's wording alone ([`crate::chat::owner_reply::render_reply`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TurnRecord {
    /// Outcomes of the submits admission answered (persisted or not).
    pub outcomes: Vec<SubmitOutcome>,
    /// Codes of submit attempts admission refused or failed; nothing was persisted for them.
    pub rejected: Vec<String>,
    /// The turn read an existing goal of this owner through the Status tool.
    pub status_used: bool,
    /// Goals this turn's follow-up corrected, with the revision each correction made: the
    /// owner's message reached work that already runs, so nothing new was registered and
    /// nothing has to be.
    pub corrected: Vec<(String, i64)>,
    /// The reply names an existing goal of this owner.
    pub cites_owned_goal: bool,
    /// A goal the reply names or the thread is bound to is held `degraded`, so it is not
    /// running ([`stalled_goal`]).
    pub stalled: Option<StalledGoal>,
    /// Choices this turn made for the owner from the model's recommendation, one line each, so
    /// the reply names them and the owner can redirect the work.
    pub picked: Vec<String>,
}

/// A goal of this owner held `degraded`, as the reply has to report it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StalledGoal {
    /// The goal's `state_detail`, its failure code first.
    pub detail: String,
    pub retry: RetryStatus,
}

/// Whether a degraded goal comes back by itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryStatus {
    /// A configuration launch failure with automatic retries left.
    Automatic,
    /// A configuration launch failure that used all [`crate::supervisor::AUTO_RETRY_LIMIT`]
    /// retries.
    UsedUp,
    /// Any other failure: only the owner brings it back.
    OwnerOnly,
}

impl StalledGoal {
    pub(crate) fn note(&self) -> String {
        let retry = match self.retry {
            RetryStatus::Automatic => "It will retry automatically",
            RetryStatus::UsedUp => "Retries are used up; tell me to retry or correct it",
            RetryStatus::OwnerOnly => "It will not retry by itself; tell me to retry or correct it",
        };
        format!("This work is not running: {}. {retry}.", self.detail)
    }
}

impl TurnRecord {
    pub(crate) fn submit_attempted(&self) -> bool {
        !self.outcomes.is_empty() || !self.rejected.is_empty()
    }
}

/// What a chat adapter authenticated about a turn's message beyond its channel: where in the
/// chat it is (a thread), and what its binding chose. Empty for a chat with no such identity.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct TurnOrigin {
    /// The adapter's authenticated owner, when it is not the installation's.
    pub(crate) principal: Option<String>,
    /// The admission source id, when it is not `<channel>:<request id>`.
    pub(crate) source_message_id: Option<String>,
    /// The owner's own words of the thread root a reply was enriched with.
    pub(crate) original_body: Option<String>,
    /// The project the conversation's binding names; also the project of its scope.
    pub(crate) project_id: Option<String>,
    /// The chat and thread of a threaded conversation: its goals name the project, its questions
    /// are asked in it, and `conversation_id` finds them.
    pub(crate) thread: Option<(String, String)>,
    pub(crate) conversation_id: Option<String>,
}

impl TurnRegistry {
    pub(super) fn origin(&self, turn: Option<u64>) -> TurnOrigin {
        turn.and_then(|token| self.lock().live.get(&token).map(|live| live.origin.clone()))
            .unwrap_or_default()
    }

    /// Changes the record of the live turn `turn`.
    pub(super) fn update(&self, turn: Option<u64>, change: impl FnOnce(&mut TurnRecord)) {
        let Some(token) = turn else { return };
        if let Some(live) = self.lock().live.get_mut(&token) {
            change(&mut live.record);
        }
    }

    pub(crate) fn new(runtime: u64) -> Self {
        Self {
            runtime,
            turns: Mutex::new(Registry::default()),
        }
    }

    pub(super) fn lock(&self) -> MutexGuard<'_, Registry> {
        self.turns.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The sessions the live turn `turn` addressed with @; none without such a turn.
    pub(super) fn mentions(&self, turn: Option<u64>) -> Vec<SessionRef> {
        turn.and_then(|token| {
            self.lock()
                .live
                .get(&token)
                .map(|live| live.mentions.clone())
        })
        .unwrap_or_default()
    }

    /// Records one submit's outcome on the live turn `turn`.
    /// The goals the turn registered so far.
    pub(super) fn admitted(&self, turn: Option<u64>) -> Vec<String> {
        turn.and_then(|token| {
            self.lock()
                .live
                .get(&token)
                .map(|live| admission::admitted_goals(&live.record.outcomes))
        })
        .unwrap_or_default()
    }

    pub(super) fn push_outcome(&self, turn: Option<u64>, outcome: &SubmitOutcome) {
        self.update(turn, |record| record.outcomes.push(outcome.clone()));
    }
}

impl AppTurnGuard {
    /// `request_id` identifies the owner's message (it is the admission source id) and
    /// `owner_text` is what the owner wrote, verbatim.
    pub fn begin(turns: &Arc<TurnRegistry>, request_id: &str, owner_text: &str) -> Self {
        Self::begin_with_mentions(turns, request_id, owner_text, Vec::new())
    }

    pub fn begin_for_question(
        turns: &Arc<TurnRegistry>,
        request_id: &str,
        owner_text: &str,
        question_id: &str,
    ) -> Self {
        Self::register(
            turns,
            AppTurn {
                channel: APP_TURNS,
                binding_id: None,
                request_id: request_id.to_owned(),
                text: owner_text.to_owned(),
                question: Some(QuestionAnswer::Named(question_id.to_owned())),
                mentions: Vec::new(),
                record: TurnRecord::default(),
                origin: TurnOrigin::default(),
            },
        )
    }

    /// Registers one turn of `channel` whose message is `text`.
    pub(crate) fn begin_on(
        turns: &Arc<TurnRegistry>,
        channel: OwnerChannel,
        request_id: &str,
        text: &str,
    ) -> Self {
        Self::begin_bound(turns, channel, request_id, text, None)
    }

    /// [`Self::begin_on`] for a channel bound in `supervisor_channel_bindings`: the turn's
    /// actor carries `binding_id`.
    pub(crate) fn begin_bound(
        turns: &Arc<TurnRegistry>,
        channel: OwnerChannel,
        request_id: &str,
        text: &str,
        binding_id: Option<String>,
    ) -> Self {
        Self::begin_bound_for_question(turns, channel, request_id, text, binding_id, None)
    }

    /// [`Self::begin_bound`] for a message that answers the open question `question` the
    /// channel asked earlier: the turn's submit answers it instead of proposing new work.
    pub(crate) fn begin_bound_for_question(
        turns: &Arc<TurnRegistry>,
        channel: OwnerChannel,
        request_id: &str,
        text: &str,
        binding_id: Option<String>,
        question: Option<QuestionAnswer>,
    ) -> Self {
        Self::register(
            turns,
            AppTurn {
                channel,
                binding_id,
                request_id: request_id.to_owned(),
                text: text.to_owned(),
                question,
                mentions: Vec::new(),
                record: TurnRecord::default(),
                origin: TurnOrigin::default(),
            },
        )
    }

    pub(super) fn register(turns: &Arc<TurnRegistry>, turn: AppTurn) -> Self {
        let mut registry = turns.lock();
        registry.next += 1;
        let token = (turns.runtime << 32) | (registry.next & 0xffff_ffff);
        registry.live.insert(token, turn);
        Self {
            turns: Arc::clone(turns),
            token,
        }
    }

    /// Like [`Self::begin`], with the sessions the owner addressed with @ in this message.
    pub fn begin_with_mentions(
        turns: &Arc<TurnRegistry>,
        request_id: &str,
        owner_text: &str,
        mentions: Vec<SessionRef>,
    ) -> Self {
        Self::register(
            turns,
            AppTurn {
                channel: APP_TURNS,
                binding_id: None,
                request_id: request_id.to_owned(),
                text: owner_text.to_owned(),
                question: None,
                mentions,
                record: TurnRecord::default(),
                origin: TurnOrigin::default(),
            },
        )
    }

    /// The turn token to pass to `MhcSupervisor::converse_in_turn`.
    pub fn token(&self) -> u64 {
        self.token
    }

    /// Outcomes of the submits admission answered during this turn.
    pub fn outcomes(&self) -> Vec<SubmitOutcome> {
        self.turns
            .lock()
            .live
            .get(&self.token)
            .map(|turn| turn.record.outcomes.clone())
            .unwrap_or_default()
    }

    /// Everything the turn's work tools did.
    pub(crate) fn record(&self) -> TurnRecord {
        self.turns
            .lock()
            .live
            .get(&self.token)
            .map(|turn| turn.record.clone())
            .unwrap_or_default()
    }

    /// [`Self::begin_bound_for_question`] for a conversation with an [`TurnOrigin`].
    pub(crate) fn begin_from(
        turns: &Arc<TurnRegistry>,
        channel: OwnerChannel,
        request_id: &str,
        text: &str,
        binding_id: Option<String>,
        question: Option<QuestionAnswer>,
        origin: TurnOrigin,
    ) -> Self {
        Self::register(
            turns,
            AppTurn {
                channel,
                binding_id,
                request_id: request_id.to_owned(),
                text: text.to_owned(),
                question,
                mentions: Vec::new(),
                record: TurnRecord::default(),
                origin,
            },
        )
    }
}

impl Drop for AppTurnGuard {
    fn drop(&mut self) {
        self.turns.lock().live.remove(&self.token);
    }
}

/// One turn of the app conversation with its owner message registered, so the typed work
/// tools the turn calls can act for the owner. `request_id` is the app request's id and
/// `owner_text` the owner's own words; `message` is what the engine receives.
pub async fn converse(
    supervisor: &MhcSupervisor,
    request_id: &str,
    owner_text: &str,
    message: &str,
) -> Result<String, SupervisorFault> {
    let turn = AppTurnGuard::begin_with_mentions(
        &supervisor.turns(),
        request_id,
        owner_text,
        super::transcript::addressed_sessions(message),
    );
    supervisor
        .converse_in_turn(&app_scope(), Some(turn.token()), message)
        .await
}

/// Like [`converse`], with an explicit clarification question id from the owner.
pub async fn converse_for_question(
    supervisor: &MhcSupervisor,
    request_id: &str,
    owner_text: &str,
    question_id: &str,
    message: &str,
) -> Result<String, SupervisorFault> {
    let turn =
        AppTurnGuard::begin_for_question(&supervisor.turns(), request_id, owner_text, question_id);
    supervisor
        .converse_in_turn(&app_scope(), Some(turn.token()), message)
        .await
}

/// Whether `turn` may act: no token (an untracked caller) or the token of a live turn of
/// `channel`.
pub(super) fn turn_current(
    turns: &TurnRegistry,
    channel: &OwnerChannel,
    turn: Option<u64>,
) -> bool {
    match turn {
        None => true,
        Some(token) => turns
            .lock()
            .live
            .get(&token)
            .is_some_and(|live| live.channel == *channel),
    }
}

/// The channel of the live turn `turn`; `None` when no such turn is in flight. A connector
/// with more than one kind of turn on one channel key (a Telegram chat's own words and the
/// messages its owner forwards) reads which kind the request belongs to from here.
pub(crate) fn live_turn_channel(turns: &TurnRegistry, turn: Option<u64>) -> Option<OwnerChannel> {
    turns
        .lock()
        .live
        .get(&turn?)
        .map(|live| live.channel.clone())
}

/// The actor of the live `channel` turn `turn` acts in, for the installation's `owner`; `None`
/// without a live turn of that channel.
pub(super) fn turn_actor(
    turns: &TurnRegistry,
    channel: &OwnerChannel,
    owner: &str,
    turn: Option<u64>,
) -> Option<ActorContext> {
    let token = turn?;
    let registry = turns.lock();
    let live = registry
        .live
        .get(&token)
        .filter(|live| live.channel == *channel)?;
    let origin = &live.origin;
    let owner = origin.principal.as_deref().unwrap_or(owner);
    let mut actor = channel.actor(owner, &live.request_id, &live.text);
    actor.channel_binding_id = live.binding_id.clone();
    if let Some(source) = &origin.source_message_id {
        actor.source_message_id = source.clone();
    }
    actor.original_body = origin.original_body.clone();
    actor.choices.project_id = origin.project_id.clone();
    Some(actor)
}

/// The correction the worker reads for the owner's follow-up: the owner's own words verbatim,
/// then the supervisor's reading of them when it adds something. A turn without owner words (an
/// untracked caller) carries the supervisor's text alone.
pub(super) fn correction_text(model_text: &str, owner_words: &str) -> String {
    let owner = owner_words.trim();
    let model = model_text.trim();
    if owner.is_empty() || owner == model {
        model.to_owned()
    } else if model.is_empty() || owner.contains(model) {
        owner.to_owned()
    } else {
        format!("{owner}\n\nSupervisor's reading: {model}")
    }
}

/// An open goal as its owner reads it back from any of his channels.
#[derive(sqlx::FromRow, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OpenGoal {
    goal_id: String,
    title: String,
    run_state: String,
    state_detail: Option<String>,
    revision: i64,
}

/// What a status call without a goal id answers: this turn's own outcomes and, when there are
/// any, every goal of `owner` that is still open, whichever channel asked for it.
pub(crate) async fn status_reply(
    pool: &SqlitePool,
    owner: &str,
    outcomes: &[SubmitOutcome],
) -> Result<Value, WorkToolRejection> {
    let open: Vec<OpenGoal> = sqlx::query_as(
        "SELECT g.goal_id, l.title, g.run_state, g.state_detail, g.revision
           FROM supervisor_goals g JOIN lanes l ON l.key = g.lane_key
          WHERE g.owner_principal = ? AND g.run_state NOT IN ('completed','cancelled')
          ORDER BY g.created_at, g.goal_id",
    )
    .bind(owner)
    .fetch_all(pool)
    .await
    .map_err(|error| WorkToolRejection::new("SUPERVISOR_STORE", &error.to_string()))?;
    let mut reply = json!({ "outcomes": outcomes });
    if !open.is_empty() {
        reply["openGoals"] = json!(open);
    }
    Ok(reply)
}

/// The owner's whole message, besides the goal id, when he asks to stop that goal.
const STOP_GOAL_PHRASES: [&str; 6] = [
    "stop goal",
    "cancel goal",
    "stop the goal",
    "cancel the goal",
    "목표 중단",
    "목표 취소",
];

/// Whether the owner's own words are a request to stop `goal_id` and nothing else; a message
/// that says more is a correction.
fn asks_to_stop(owner_text: &str, goal_id: &str) -> bool {
    if !owner_text.contains(goal_id) {
        return false;
    }
    let rest = owner_text.replace(goal_id, " ").to_lowercase();
    let words: Vec<&str> = rest
        .split(|c: char| c.is_whitespace() || c.is_ascii_punctuation())
        .filter(|word| !word.is_empty())
        .collect();
    STOP_GOAL_PHRASES.contains(&words.join(" ").as_str())
}

/// The owner's follow-up to one open goal, for every conversation that has an authenticated
/// actor (the app, a Telegram chat, a Slack thread): one owner goal correction through the
/// request service ([`super::request`] `correct`) at the goal's current revision, with the
/// actor's principal, adapter and channel binding. Its revision fence, supersede of unsent
/// intents and claimed-send revoke are the request service's own; nothing here widens them. A
/// goal of another owner is `NOT_FOUND`; a closed one is refused by the request service.
///
/// When the owner's message only asks to stop the goal ([`asks_to_stop`]) the goal is cancelled
/// instead, and its live worker is stopped through `sessions`.
pub(crate) async fn correct_for_actor(
    pool: &SqlitePool,
    runtime: &Arc<SupervisorRuntime>,
    actor: &ActorContext,
    goal_id: &str,
    text: &str,
    sessions: Option<&SessionTools>,
) -> Result<Value, WorkToolRejection> {
    let goal = goal_of(pool, goal_id)
        .await
        .map_err(|error| WorkToolRejection::new(error.code(), &error.to_string()))?
        .filter(|goal| goal.owner_principal == actor.principal)
        .ok_or_else(|| WorkToolRejection::new("NOT_FOUND", "no such goal for this owner"))?;
    let context = super::request::RequestContext {
        principal: actor.principal.clone(),
        adapter: actor.source_adapter,
        channel_binding_id: actor.channel_binding_id.clone(),
        control: None,
        memory: None,
        runtime: Arc::clone(runtime),
    };
    let stop = asks_to_stop(&actor.source_body, goal_id);
    let (action, payload) = if stop {
        ("cancel", json!({}))
    } else {
        (
            "correct",
            json!({ "text": correction_text(text, &actor.source_body) }),
        )
    };
    let request_id: String = format!("{action}:{}:{goal_id}", actor.source_message_id)
        .chars()
        .filter(|c| !c.is_control())
        .take(256)
        .collect();
    let envelope = json!({
        "requestId": request_id.trim(),
        "goalId": goal.goal_id,
        "expectedRevision": goal.revision,
        "action": action,
        "payload": payload,
    });
    // Read before the cancel: the binding names the pane to stop.
    let binding = match stop {
        true => execution_binding_of(pool, goal_id)
            .await
            .map_err(|error| WorkToolRejection::new(error.code(), &error.to_string()))?,
        false => None,
    };
    let mut receipt = super::request::handle(pool, &context, envelope)
        .await
        .map_err(|failure| WorkToolRejection::new(&failure.code, &failure.message))?;
    // The request service has no agent control here, so it left a live worker to this call.
    if receipt["workerStop"]["state"] == "not_available" {
        let pane = binding.and_then(|b| Some((b.host_id, b.provider_session_id?)));
        if let (Some(sessions), Some((host, session))) = (sessions, pane) {
            let stopped = sessions
                .execute(WorkToolCall::StopSession {
                    session_ref: SessionRef::new(&host, &session),
                })
                .await;
            receipt["workerStop"] = match stopped {
                Ok(_) => json!({"state": "sent", "sessionId": session}),
                Err(error) => {
                    json!({"state": "failed", "sessionId": session, "detail": error.message})
                }
            };
        }
    }
    Ok(receipt)
}
