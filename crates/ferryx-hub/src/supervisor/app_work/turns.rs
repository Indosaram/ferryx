use super::*;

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

impl TurnRegistry {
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
                .map(|live| admission::admitted_goals(&live.outcomes))
        })
        .unwrap_or_default()
    }

    pub(super) fn push_outcome(&self, turn: Option<u64>, outcome: &SubmitOutcome) {
        let Some(token) = turn else { return };
        if let Some(live) = self.lock().live.get_mut(&token) {
            live.outcomes.push(outcome.clone());
        }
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
                outcomes: Vec::new(),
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
                outcomes: Vec::new(),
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
                outcomes: Vec::new(),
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
            .map(|turn| turn.outcomes.clone())
            .unwrap_or_default()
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
    let mut actor = channel.actor(owner, &live.request_id, &live.text);
    actor.channel_binding_id = live.binding_id.clone();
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

/// The owner's follow-up to one open goal, for every conversation that has an authenticated
/// actor (the app, a Telegram chat, a Slack thread): one owner goal correction through the
/// request service ([`super::request`] `correct`) at the goal's current revision, with the
/// actor's principal, adapter and channel binding. Its revision fence, supersede of unsent
/// intents and claimed-send revoke are the request service's own; nothing here widens them. A
/// goal of another owner is `NOT_FOUND`; a closed one is refused by the request service.
pub(crate) async fn correct_for_actor(
    pool: &SqlitePool,
    runtime: &Arc<SupervisorRuntime>,
    actor: &ActorContext,
    goal_id: &str,
    text: &str,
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
    let request_id: String = format!("correct:{}:{goal_id}", actor.source_message_id)
        .chars()
        .filter(|c| !c.is_control())
        .take(256)
        .collect();
    let envelope = json!({
        "requestId": request_id.trim(),
        "goalId": goal.goal_id,
        "expectedRevision": goal.revision,
        "action": "correct",
        "payload": { "text": correction_text(text, &actor.source_body) },
    });
    super::request::handle(pool, &context, envelope)
        .await
        .map_err(|failure| WorkToolRejection::new(&failure.code, &failure.message))
}
