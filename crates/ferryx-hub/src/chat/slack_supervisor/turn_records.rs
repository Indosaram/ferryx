use super::*;

/// What one Slack turn did through the typed work tools. The reply is rendered from this
/// record, never from the model's wording alone ([`render_reply`]).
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
    pub(super) fn note(&self) -> String {
        let retry = match self.retry {
            RetryStatus::Automatic => "It will retry automatically",
            RetryStatus::UsedUp => "Retries are used up; tell me to retry or correct it",
            RetryStatus::OwnerOnly => "It will not retry by itself; tell me to retry or correct it",
        };
        format!("This work is not running: {}. {retry}.", self.detail)
    }
}

impl TurnRecord {
    pub(super) fn submit_attempted(&self) -> bool {
        !self.outcomes.is_empty() || !self.rejected.is_empty()
    }
}

pub(super) type Registry = (u64, HashMap<String, TurnActor>);

pub(super) fn turns() -> &'static Mutex<Registry> {
    static TURNS: OnceLock<Mutex<Registry>> = OnceLock::new();
    TURNS.get_or_init(Default::default)
}

pub(super) fn turns_lock() -> std::sync::MutexGuard<'static, Registry> {
    turns().lock().unwrap_or_else(PoisonError::into_inner)
}

impl TurnGuard {
    pub(super) fn register(
        scope: &ConversationScope,
        actor: ActorContext,
        reply_reference: Option<String>,
    ) -> Self {
        let key = scope.key();
        let mut registry = turns_lock();
        registry.0 += 1;
        let generation = registry.0;
        registry.1.insert(
            key.clone(),
            TurnActor {
                actor,
                generation,
                record: TurnRecord::default(),
                reply_reference,
            },
        );
        Self { key, generation }
    }

    pub(super) fn record(&self) -> TurnRecord {
        turns_lock()
            .1
            .get(&self.key)
            .filter(|turn| turn.generation == self.generation)
            .map(|turn| turn.record.clone())
            .unwrap_or_default()
    }
}

impl Drop for TurnGuard {
    fn drop(&mut self) {
        let mut registry = turns_lock();
        if registry
            .1
            .get(&self.key)
            .is_some_and(|turn| turn.generation == self.generation)
        {
            registry.1.remove(&self.key);
        }
    }
}

/// The actor of the Slack turn `turn` in `scope`. A call from an earlier turn (one aborted
/// while its tool call was queued) finds nothing, so it never acts for the next turn.
pub(super) fn actor_for(scope: &ConversationScope, turn: Option<u64>) -> Option<ActorContext> {
    turns_lock()
        .1
        .get(&scope.key())
        .filter(|live| Some(live.generation) == turn)
        .map(|turn| turn.actor.clone())
}

pub(super) fn reply_reference_for(scope: &ConversationScope, turn: Option<u64>) -> Option<String> {
    turns_lock()
        .1
        .get(&scope.key())
        .filter(|live| Some(live.generation) == turn)
        .and_then(|live| live.reply_reference.clone())
}

pub(super) fn update_record(
    scope: &ConversationScope,
    turn: Option<u64>,
    update: impl FnOnce(&mut TurnRecord),
) {
    if let Some(live) = turns_lock()
        .1
        .get_mut(&scope.key())
        .filter(|live| Some(live.generation) == turn)
    {
        update(&mut live.record);
    }
}

pub(super) async fn referenced_question(
    pool: &SqlitePool,
    actor: &ActorContext,
    scope: &ConversationScope,
    reference: &str,
) -> Result<Option<(String, String)>, WorkToolRejection> {
    let rows: Vec<(String, String, String, String, String)> = sqlx::query_as(
        "SELECT question_id, channel_id, conversation_id, thread_id, status FROM supervisor_questions
         WHERE owner_principal = ? AND adapter = 'slack'
           AND question_message_ts = ? ORDER BY created_at",
    )
    .bind(&actor.principal)
    .bind(reference)
    .fetch_all(pool)
    .await
    .map_err(|error| WorkToolRejection::new("SUPERVISOR_STORE", &error.to_string()))?;
    if rows.len() > 1 {
        return Ok(None);
    }
    let Some((question_id, channel, _conversation, _thread, status)) = rows.into_iter().next()
    else {
        return Ok(None);
    };
    let scope_channel = scope.channel_key.split(':').nth(3).unwrap_or_default();
    if !channel.is_empty() && !scope_channel.is_empty() && channel != scope_channel {
        return Ok(None);
    }
    if status != "open" {
        return Err(WorkToolRejection::new(
            "SUPERVISOR_QUESTION_INVALID",
            "That clarification is stale or the answer is invalid.",
        ));
    }
    Ok(Some((question_id, actor.source_body.trim().to_owned())))
}
