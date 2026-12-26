//! Typed work tools for the owner's app conversation (plan todo 6, finding H2).
//!
//! The app's supervisor conversation (channel `"app"`) has no Slack actor, so the Slack work
//! handler refuses every call from it. [`AppWorkTools`] serves that one scope without
//! widening authorization:
//!
//! - The actor is never taken from the model or the call. It is the installation's owner,
//!   resolved on every call ([`admission::installation_owner`]); no identity, or several, and
//!   the call is refused `UNAUTHORIZED`. The app conversation itself is reachable only after
//!   the hub authenticated the owner (the panel composer's owner gate).
//! - `submit` needs the owner message in flight: the caller registers it with
//!   [`AppTurnGuard::begin`] and passes [`AppTurnGuard::token`] as the turn of the
//!   conversation turn ([`converse`] does both). A call without it, or with the token of a
//!   turn that ended, is refused `SUPERVISOR_WORK_SCOPE`: there is no source text to admit and
//!   nothing runs.
//! - The session tools (list, read, answer, send, stop) need no message text; they are
//!   owner-only like the rest and refuse the token of a turn that ended.
//! - A scope other than the app's goes to the optional fallback handler (the Slack handler)
//!   and is refused without one. The app scope never reaches the fallback.
//!
//! This module does not depend on `hub-slack`, so the app path works with Slack compiled out.
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use serde_json::{json, Value};
use sqlx::SqlitePool;

use super::admission::{
    self, ActorContext, AdmissionError, OperationClass, OwnerChoices, SubmitOutcome, SubmitWork,
};
use super::discovery;
use super::panel_contract::SessionRef;
use super::{
    goal_of, handover, identity_of, ownership, questions, request, transcript, AdmitRequest,
    BoundSession, ChannelProvider, ExecutionKind, ExecutionTarget, SupervisorRuntime,
};
use crate::goals::contract::RequirementSpec;
use crate::lanes::signals::DoneSignal;
use crate::meta::mhc_fault::SupervisorFault;
use crate::meta::mhc_profile::ConversationScope;
use crate::meta::mhc_supervisor::{
    MhcSupervisor, SessionTools, WorkToolCall, WorkToolHandler, WorkToolRejection, WorkToolRequest,
    WorkerPreference,
};

mod owner_commands;
mod project;
mod requirements;
mod submit;
mod turns;

pub use owner_commands::*;
pub use project::*;
pub use requirements::*;
pub use turns::*;

pub(crate) use submit::*;

/// The conversation channel of the app.
pub const APP_CHANNEL: &str = "app";

/// An owner conversation the hub authenticates itself: its scope and how admission names the
/// source of a turn's work. The app and the hub's own events ([`super::system_work`]) share one
/// handler path ([`AppWorkTools`]); only the channel differs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OwnerChannel {
    /// A fixed key (`app`, `system`) or one per chat (`telegram:<chat id>`).
    pub(crate) channel_key: std::borrow::Cow<'static, str>,
    pub(crate) adapter: ChannelProvider,
    /// The turn text is the owner's own words: it may hand over, pause or resume a session and
    /// answer a project question. Hub event text is not, so it never does any of that, and
    /// (owner 2026-12-09) its turn only reads and reports status ([`hub_event_tool`]): it never
    /// types into, answers or stops a pane, and the work it submits waits for the owner.
    pub(crate) owner_authored: bool,
}

/// Rejection code of a tool a hub-event turn may not use.
pub const SUPERVISOR_TOOL_NOT_ALLOWED: &str = "SUPERVISOR_TOOL_NOT_ALLOWED";

/// The `state_detail` of a goal a hub-event turn submitted: it waits for the owner's approval.
pub const HUB_EVENT_NEEDS_OWNER: &str =
    "OWNER_APPROVAL_REQUIRED: work proposed for a hub event waits for the owner";

/// Whether a turn the owner did not write (a hub event) may make `call`: reads, status, and a
/// submit that admission holds for the owner. Every other tool, and any tool added later, is
/// refused.
fn hub_event_tool(call: &WorkToolCall) -> bool {
    matches!(
        call,
        WorkToolCall::Submit { .. }
            | WorkToolCall::Status { .. }
            | WorkToolCall::ListSessions
            | WorkToolCall::ReadSession { .. }
    )
}

/// The app conversation's channel.
pub(crate) const APP_TURNS: OwnerChannel = OwnerChannel {
    channel_key: std::borrow::Cow::Borrowed(APP_CHANNEL),
    adapter: ChannelProvider::Desktop,
    owner_authored: true,
};

impl OwnerChannel {
    /// The conversation scope of every turn of this channel: no project, its channel key.
    pub(crate) fn scope(&self) -> ConversationScope {
        ConversationScope {
            project_id: None,
            channel_key: self.channel_key.clone().into_owned(),
        }
    }

    /// The `channel_id` a question this channel asks is recorded under: the chat after the
    /// channel's prefix (`telegram:<chat id>` records `<chat id>`), or the fixed key (`app`).
    pub(crate) fn question_channel_id(&self) -> &str {
        self.channel_key
            .split_once(':')
            .map_or(self.channel_key.as_ref(), |(_, chat)| chat)
    }

    /// The actor of one turn: the installation's `owner`, never the model, with the turn's
    /// text as the source body and `<channel>:<request_id>` as its admission source id.
    pub(crate) fn actor(&self, owner: &str, request_id: &str, body: &str) -> ActorContext {
        ActorContext {
            principal: owner.to_owned(),
            source_adapter: self.adapter,
            source_message_id: format!("{}:{request_id}", self.channel_key),
            source_body: body.to_owned(),
            original_body: None,
            channel_binding_id: None,
            choices: OwnerChoices::default(),
        }
    }
}

/// The conversation scope of every app turn: no project, channel `"app"`.
pub fn app_scope() -> ConversationScope {
    APP_TURNS.scope()
}

/// A turn in flight: its channel, the message, the sessions it addressed and what its submits
/// did.
struct AppTurn {
    channel: OwnerChannel,
    /// The chat's channel binding, when the channel has one (a Telegram chat): admission reads
    /// the bound project from it and a goal report goes back to that chat.
    binding_id: Option<String>,
    request_id: String,
    text: String,
    question: Option<QuestionAnswer>,
    mentions: Vec<SessionRef>,
    outcomes: Vec<SubmitOutcome>,
}

#[derive(Default)]
struct Registry {
    next: u64,
    live: HashMap<u64, AppTurn>,
}

/// The live owner-conversation turns of one hub generation (its [`SupervisorRuntime`]). A turn
/// token carries the generation's runtime id in its high 32 bits, so a token another generation
/// issued names no turn here, whatever its sequence number: the work tools of a later generation
/// refuse it.
pub struct TurnRegistry {
    runtime: u64,
    turns: Mutex<Registry>,
}

/// Registers one owner message of the app conversation for the turn that answers it, in the
/// turns of the generation `turns` belongs to; dropped with the turn, from those same turns.
/// Turns are kept apart by token, so a turn queued behind another never displaces it.
pub struct AppTurnGuard {
    turns: Arc<TurnRegistry>,
    token: u64,
}

/// The work tools of the app conversation. Other scopes are refused, never delegated.
pub struct AppWorkTools {
    pool: SqlitePool,
    /// The hub generation the tools act in: a request's turn token is looked up in its turns
    /// only, and admissions write through it.
    runtime: Arc<SupervisorRuntime>,
    channel: OwnerChannel,
    sessions: Option<Arc<SessionTools>>,
}

impl AppWorkTools {
    pub fn new(pool: SqlitePool, runtime: Arc<SupervisorRuntime>) -> Self {
        Self::on(pool, runtime, APP_TURNS)
    }

    /// The same tools serving `channel`'s scope instead of the app's.
    pub(crate) fn on(
        pool: SqlitePool,
        runtime: Arc<SupervisorRuntime>,
        channel: OwnerChannel,
    ) -> Self {
        Self {
            pool,
            runtime,
            channel,
            sessions: None,
        }
    }

    /// Serves the session tools (list, read, answer, send, stop) too.
    pub fn with_sessions(mut self, sessions: Arc<SessionTools>) -> Self {
        self.sessions = Some(sessions);
        self
    }

    /// Admits a turn's work: the owner's own turn through admission's rules, a hub event's
    /// held for the owner whatever its scope ([`HUB_EVENT_NEEDS_OWNER`]). `engine_corrects` is
    /// [`WorkToolRequest::engine_corrects`], `answers` the question the work answers
    /// ([`super::AdmitTerms::answers`]).
    async fn admit(
        &self,
        actor: &ActorContext,
        work: &SubmitWork,
        engine_corrects: bool,
        answers: Option<&str>,
    ) -> Result<SubmitOutcome, admission::AdmissionError> {
        let owner_authored = self.channel.owner_authored;
        admission::submit_scoped(
            &self.pool,
            &self.runtime,
            actor,
            work,
            (!owner_authored).then(|| HUB_EVENT_NEEDS_OWNER.to_owned()),
            owner_authored && engine_corrects,
            answers,
        )
        .await
    }

    /// Answers `question` with `actor`'s message and admits the work it held. `None` when a bare
    /// number picks none of the options: it answers nothing, and the model's own submit stands.
    async fn answer(
        &self,
        actor: &ActorContext,
        turn: Option<u64>,
        question: &QuestionAnswer,
        engine_corrects: bool,
    ) -> Result<Option<SubmitOutcome>, WorkToolRejection> {
        let question_id = question.id();
        // A chat answer may repeat the question id the question told it to name.
        let answer = actor.source_body.replace(question_id, " ");
        let answer = answer.trim().trim_start_matches([':', '-', ',']).trim();
        let answered = questions::answer_question(&self.pool, actor, question_id, answer)
            .await
            .map_err(|error| refused(&error))?;
        let questions::Answered {
            mut draft,
            selected,
            by_typo,
        } = match (answered, question) {
            (Some(answered), _) => answered,
            (None, QuestionAnswer::Bare(_)) => return Ok(None),
            (None, QuestionAnswer::Named(_)) => {
                return Err(WorkToolRejection::new(
                    "SUPERVISOR_QUESTION_INVALID",
                    "That clarification is stale or the answer is invalid.",
                ));
            }
        };
        // The turn may have been stopped before the answer was recorded.
        if !turn_current(self.runtime.turns(), &self.channel, turn) {
            let ended = questions::withdraw(&self.pool, actor, None).await;
            return Err(refused(&ended));
        }
        let work = &mut draft.work;
        let typo_project = if by_typo && draft.missing == "project" {
            Some(selected.clone())
        } else {
            None
        };
        match draft.missing.as_str() {
            "project" => {
                work.project_id = Some(selected.clone());
                if work.host_id.is_none() {
                    if let Ok(Some(host_id)) = single_host(&self.pool, &selected).await {
                        work.host_id = Some(host_id);
                    }
                }
            }
            "host" => work.host_id = Some(selected),
            _ => {
                return Err(WorkToolRejection::new(
                    "SUPERVISOR_QUESTION_INVALID",
                    "Unsupported clarification.",
                ))
            }
        }
        let mut outcome = self
            .admit(actor, &draft.work, engine_corrects, Some(question_id))
            .await
            .map_err(|error| refused(&error))?;
        // A typo the hub read as a project name is named in the reply.
        if let Some(project_id) = &typo_project {
            let named = announce_inferred(&self.pool, project_id, &mut outcome);
            if let Err(error) = named.await {
                tracing::warn!(%error, "the typo-matched project was not named in the reply");
            }
        }
        // The work still needs a choice: the owner's next number answers that question.
        if let SubmitOutcome::NeedsChoice { missing, detail } = &outcome {
            let next = next_question(&self.pool, draft, missing)
                .await
                .map_err(|error| refused(&error))?;
            if let Some(next) = next {
                let next = questions::QuestionDraft {
                    adapter: self.channel.adapter,
                    conversation_id: actor.source_message_id.clone(),
                    channel_id: self.channel.question_channel_id().to_owned(),
                    thread_id: String::new(),
                    ..next
                };
                let missing = next.missing.clone();
                // His message is an answer, not a request that narrows the list.
                let asked = self.ask_owner(actor, turn, next, "", None).await?;
                let detail = format!("{detail}\n{asked}");
                outcome = SubmitOutcome::NeedsChoice { missing, detail };
            }
        }
        self.mark_project_choice(actor, &outcome).await;
        Ok(Some(outcome))
    }

    /// Asks the owner the question `draft` misses an answer to, in place of one this message asked
    /// before ([`ask_choice`]), and returns its text. A turn that ended meanwhile asks nothing.
    async fn ask_owner(
        &self,
        actor: &ActorContext,
        turn: Option<u64>,
        draft: questions::QuestionDraft,
        owner_text: &str,
        confirming: Option<&str>,
    ) -> Result<String, WorkToolRejection> {
        sqlx::query("UPDATE supervisor_questions SET status = 'superseded' WHERE owner_principal = ? AND adapter = ? AND conversation_id = ? AND status = 'open'")
            .bind(&draft.owner_principal)
            .bind(draft.adapter.as_str())
            .bind(&draft.conversation_id)
            .execute(&self.pool)
            .await
            .map_err(|error| WorkToolRejection::new("SUPERVISOR_STORE", &error.to_string()))?;
        let asked = ask_choice(&self.pool, &draft, owner_text, confirming).await;
        let (question_id, question) = asked.map_err(|error| refused(&error))?;
        if !turn_current(self.runtime.turns(), &self.channel, turn) {
            let ended = questions::withdraw(&self.pool, actor, Some(&question_id)).await;
            return Err(refused(&ended));
        }
        Ok(format!(
            "{question}\nAnswer with question id {question_id} and an option number or name."
        ))
    }

    /// Records whether `actor`'s message ended in a project question, which the owner's next
    /// message may answer ([`record_project_choice`]).
    async fn mark_project_choice(&self, actor: &ActorContext, outcome: &SubmitOutcome) {
        let owner = &actor.principal;
        let asked = match outcome {
            SubmitOutcome::NeedsChoice { missing, .. } if missing == "project" => {
                Some(actor.source_message_id.as_str())
            }
            _ => None,
        };
        if let Err(error) = record_project_choice(&self.pool, owner, asked).await {
            tracing::warn!(%error, owner = %owner, "the project question was not recorded");
        }
    }

    /// Finishes the answer the live turn `turn`'s message recorded for a question, when none of
    /// the turn's tool calls did: the owner answered, whatever the model called.
    async fn finish_answer(&self, turn: u64) -> Result<(), WorkToolRejection> {
        let turns = self.runtime.turns();
        let unfinished = turns
            .lock()
            .live
            .get(&turn)
            .is_some_and(|live| live.channel == self.channel && live.outcomes.is_empty());
        if !unfinished {
            return Ok(());
        }
        let owner = admission::installation_owner(&self.pool)
            .await
            .map_err(|error| refused(&error))?;
        let Some(actor) = turn_actor(turns, &self.channel, &owner, Some(turn)) else {
            return Ok(());
        };
        let Some(question_id) = questions::answered_by(&self.pool, &actor)
            .await
            .map_err(|error| refused(&error))?
        else {
            return Ok(());
        };
        let admitted = admission::admitted_before(&self.pool, &actor)
            .await
            .map_err(|error| refused(&error))?;
        let outcome = match admitted {
            Some(outcome) => Some(outcome),
            None => {
                let question = QuestionAnswer::Named(question_id);
                self.answer(&actor, Some(turn), &question, false).await?
            }
        };
        if let Some(outcome) = &outcome {
            turns.push_outcome(Some(turn), outcome);
        }
        Ok(())
    }
}

#[async_trait]
impl WorkToolHandler for AppWorkTools {
    async fn handle(&self, request: WorkToolRequest) -> Result<Value, WorkToolRejection> {
        if request.scope != self.channel.scope() {
            return Err(no_turn());
        }
        if !self.channel.owner_authored && !hub_event_tool(&request.call) {
            return Err(WorkToolRejection::new(
                SUPERVISOR_TOOL_NOT_ALLOWED,
                "a hub-event turn only reads and reports status; submit work for the owner to approve or tell the owner",
            ));
        }
        let owner = admission::installation_owner(&self.pool)
            .await
            .map_err(|error| refused(&error))?;
        let turn = request.turn;
        let turns = self.runtime.turns();
        match request.call {
            WorkToolCall::Submit {
                title,
                requirements,
                worker,
                project,
                cwd,
                checks,
            } => {
                let actor = turn_actor(turns, &self.channel, &owner, turn).ok_or_else(no_turn)?;
                let mut work = submit_from_call(&title, &requirements, &checks, worker, &actor)?;
                // A turn run again gets the goal its first run admitted, whatever else that run
                // had already settled (an answered question, a confirmation).
                if let Some(outcome) = admission::admitted_before(&self.pool, &actor)
                    .await
                    .map_err(|error| refused(&error))?
                {
                    turns.push_outcome(turn, &outcome);
                    return serde_json::to_value(outcome).map_err(|error| {
                        WorkToolRejection::new("SUPERVISOR_WORK_INVALID", &error.to_string())
                    });
                }
                if let Some(identity) = identity_of(&self.pool, &owner)
                    .await
                    .map_err(|error| WorkToolRejection::new(error.code(), &error.to_string()))?
                {
                    if let Some(hinted) = project_of_hints(
                        &self.pool,
                        &identity.supervisor_id,
                        project.as_deref(),
                        cwd.as_deref(),
                    )
                    .await
                    .map_err(|error| refused(&error))?
                    {
                        work.project_id = Some(hinted);
                        work.cwd = cwd;
                    }
                }
                let (asked, first_submit) = turn
                    .and_then(|token| {
                        let turns = turns.lock();
                        let live = turns.live.get(&token)?;
                        Some((live.question.clone(), live.outcomes.is_empty()))
                    })
                    .unwrap_or_default();
                // A question this message answered before it admitted anything is finished by the
                // first submit of its next run; a later submit of the turn is the model's own.
                let question = match super::questions::answered_by(&self.pool, &actor)
                    .await
                    .map_err(|error| refused(&error))?
                {
                    Some(id) => first_submit.then_some(QuestionAnswer::Named(id)),
                    None => asked,
                };
                if let Some(question) = &question {
                    let answered = self
                        .answer(&actor, turn, question, request.engine_corrects)
                        .await?;
                    if let Some(outcome) = answered {
                        turns.push_outcome(turn, &outcome);
                        return serde_json::to_value(outcome).map_err(|error| {
                            WorkToolRejection::new("SUPERVISOR_WORK_INVALID", &error.to_string())
                        });
                    }
                }
                // The owner's own words pause or resume the ownership loop of a session the
                // supervisor already owns; nothing is admitted and no text reaches the pane.
                if let Some(command) =
                    OwnershipCommand::of(&actor.source_body).filter(|_| self.channel.owner_authored)
                {
                    let outcome = ownership_turn(&self.pool, &self.runtime, &owner, command, turn)
                        .await
                        .map_err(|error| refused(&error))?;
                    turns.push_outcome(turn, &outcome);
                    return serde_json::to_value(&outcome).map_err(|error| {
                        WorkToolRejection::new("SUPERVISOR_WORK_INVALID", &error.to_string())
                    });
                }
                // The owner hands an already running session over in its own words, for exactly
                // one addressed session; admission observes it and types nothing into it.
                if self.channel.owner_authored && asks_for_handover(&actor.source_body) {
                    let outcome = handover_turn(
                        &self.pool,
                        &self.runtime,
                        &owner,
                        &actor,
                        &work,
                        turn,
                        self.sessions.as_deref(),
                    )
                    .await
                    .map_err(|error| refused(&error))?;
                    // A handover that needs a project leaves the project question open for the
                    // next submit; one that needs a session does not.
                    self.mark_project_choice(&actor, &outcome).await;
                    turns.push_outcome(turn, &outcome);
                    return serde_json::to_value(&outcome).map_err(|error| {
                        WorkToolRejection::new("SUPERVISOR_WORK_INVALID", &error.to_string())
                    });
                }
                let (mut work, inferred, answers) = match resolve_for_turn(
                    &self.pool,
                    turns,
                    &self.channel,
                    &owner,
                    &actor,
                    &work,
                    turn,
                    self.sessions.as_deref(),
                )
                .await
                {
                    Ok(resolved) => resolved,
                    Err(error) => return Err(refused(&error)),
                };
                // The turn may have been stopped before its number was recorded as the answer.
                if answers.is_some() && !turn_current(turns, &self.channel, turn) {
                    let ended = questions::withdraw(&self.pool, &actor, None).await;
                    return Err(refused(&ended));
                }
                let confirm = if inferred {
                    inferred_needs_confirmation(&actor.source_body, &work)
                } else {
                    None
                };
                // The project the owner confirms first: option 1 of the question it asks.
                let mut confirming = None;
                let outcome = match (confirm, work.project_id.clone()) {
                    // A destructive or external request waits for the owner to confirm the
                    // project the hub chose; nothing is admitted yet.
                    (Some(why), Some(project_id)) => {
                        work.project_id = None;
                        work.host_id = None;
                        let outcome = confirm_inferred(&self.pool, &project_id, why).await;
                        confirming = Some(project_id);
                        outcome
                    }
                    _ => {
                        let mut outcome = self
                            .admit(&actor, &work, request.engine_corrects, answers.as_deref())
                            .await;
                        if let (true, Ok(admitted), Some(project_id)) =
                            (inferred, outcome.as_mut(), work.project_id.as_deref())
                        {
                            if let Err(error) =
                                announce_inferred(&self.pool, project_id, admitted).await
                            {
                                tracing::warn!(%error, "the inferred project was not named in the reply");
                            }
                        }
                        outcome
                    }
                };
                let outcome = match outcome {
                    // Only the owner can answer a question; a hub event's choice stays open.
                    Ok(SubmitOutcome::NeedsChoice { missing, detail })
                        if self.channel.owner_authored
                            && (missing == "project" || missing == "host") =>
                    {
                        let identity = identity_of(&self.pool, &owner)
                            .await
                            .map_err(|error| {
                                WorkToolRejection::new(error.code(), &error.to_string())
                            })?
                            .ok_or_else(|| {
                                WorkToolRejection::new(
                                    "SUPERVISOR_IDENTITY_MISSING",
                                    "no supervisor identity for this owner",
                                )
                            })?;
                        let draft = questions::QuestionDraft {
                            work: work.clone(),
                            supervisor_id: identity.supervisor_id,
                            owner_principal: owner.clone(),
                            // Asked where the turn came from, so the owner answers there: a
                            // Telegram chat's question is that chat's.
                            adapter: self.channel.adapter,
                            conversation_id: actor.source_message_id.clone(),
                            channel_id: self.channel.question_channel_id().to_owned(),
                            thread_id: String::new(),
                            missing: missing.clone(),
                        };
                        let text = &actor.source_body;
                        let asked = self
                            .ask_owner(&actor, turn, draft, text, confirming.as_deref())
                            .await?;
                        let detail = format!("{detail}\n{asked}");
                        SubmitOutcome::NeedsChoice { missing, detail }
                    }
                    result => result.map_err(|error| refused(&error))?,
                };
                if self.channel.owner_authored {
                    self.mark_project_choice(&actor, &outcome).await;
                }
                turns.push_outcome(turn, &outcome);
                serde_json::to_value(&outcome).map_err(|error| {
                    WorkToolRejection::new("SUPERVISOR_WORK_INVALID", &error.to_string())
                })
            }
            WorkToolCall::RecommendOption {
                question_id,
                option_index,
                reason,
            } => {
                // Only the owner's own live turn recommends: a hub event never asks him.
                turn_actor(turns, &self.channel, &owner, turn).ok_or_else(no_turn)?;
                let (shown, now) = super::questions::recommend(
                    &self.pool,
                    &owner,
                    &question_id,
                    option_index,
                    &reason,
                )
                .await
                .map_err(|error| WorkToolRejection::new(error.code(), &error.to_string()))?;
                if let Some(token) = turn {
                    if let Some(live) = turns.lock().live.get_mut(&token) {
                        super::questions::show_recommendation(&mut live.outcomes, &shown, &now);
                    }
                }
                Ok(
                    json!({ "questionId": question_id, "recommended": option_index, "question": now }),
                )
            }
            WorkToolCall::Correct { goal_id, text } => {
                // Only the owner's own live turn corrects: a hub event or a forwarded message
                // was refused above.
                let actor = turn_actor(turns, &self.channel, &owner, turn).ok_or_else(no_turn)?;
                let corrected =
                    correct_for_actor(&self.pool, &self.runtime, &actor, &goal_id, &text).await?;
                questions::supersede_unfinished(&self.pool, &actor)
                    .await
                    .map_err(|error| refused(&error))?;
                Ok(corrected)
            }
            WorkToolCall::Secretary(call) => {
                // The owner's own live turn only: a hub event or a forwarded message was refused
                // above.
                let actor = turn_actor(turns, &self.channel, &owner, turn).ok_or_else(no_turn)?;
                crate::secretary::handle_installed(&self.pool, &actor, call).await
            }
            WorkToolCall::Directive { text, effect } => {
                // A setting is the owner's to change: his own live turn only.
                turn_actor(turns, &self.channel, &owner, turn).ok_or_else(no_turn)?;
                crate::owner_directives::apply_work_directive(&self.pool, &text, effect).await
            }
            WorkToolCall::Status { goal_id: None } => {
                // This turn's own outcomes: not a statement about earlier work.
                let outcomes: Vec<SubmitOutcome> = match turn {
                    None => Vec::new(),
                    Some(token) => turns
                        .lock()
                        .live
                        .get(&token)
                        .map(|live| live.outcomes.clone())
                        .ok_or_else(no_turn)?,
                };
                Ok(json!({ "outcomes": outcomes }))
            }
            WorkToolCall::Status {
                goal_id: Some(goal_id),
            } => {
                if !turn_current(turns, &self.channel, turn) {
                    return Err(no_turn());
                }
                let goal = goal_of(&self.pool, &goal_id)
                    .await
                    .map_err(|error| WorkToolRejection::new(error.code(), &error.to_string()))?;
                match goal {
                    Some(goal) if goal.owner_principal == owner => serde_json::to_value(&goal)
                        .map_err(|error| {
                            WorkToolRejection::new("SUPERVISOR_WORK_INVALID", &error.to_string())
                        }),
                    _ => Err(WorkToolRejection::new(
                        "NOT_FOUND",
                        "no such goal for this owner",
                    )),
                }
            }
            call => {
                if !turn_current(turns, &self.channel, turn) {
                    return Err(no_turn());
                }
                match &self.sessions {
                    Some(sessions) => sessions.execute(call).await,
                    None => Err(WorkToolRejection::new(
                        "SUPERVISOR_SESSIONS_UNAVAILABLE",
                        "the session tools are not installed",
                    )),
                }
            }
        }
    }

    async fn finish_turn(&self, scope: &ConversationScope, turn: u64) {
        if *scope != self.channel.scope() || !self.channel.owner_authored {
            return;
        }
        if let Err(rejection) = self.finish_answer(turn).await {
            tracing::warn!(code = %rejection.code, message = %rejection.message, "an answered question was not finished");
        }
    }
}

/// The typed work tools of `supervisor_chat` conversations (`chat:<thread_id>`).
///
/// Fail-closed: a request is served only when its scope has `project_id: None`, a `chat:`
/// channel key, and a live registered turn (`request.turn`) whose [`OwnerChannel::channel_key`]
/// matches `request.scope.channel_key`. Untracked (`request.turn: None`), stale, or mismatched
/// requests are always refused (`no_turn()`), preserving `owner_authored = false` restrictions
/// on tainted turns.
pub struct SupervisorChatWorkTools {
    pool: SqlitePool,
    runtime: Arc<SupervisorRuntime>,
    sessions: Option<Arc<SessionTools>>,
}

impl SupervisorChatWorkTools {
    pub fn new(pool: SqlitePool, runtime: Arc<SupervisorRuntime>) -> Self {
        Self {
            pool,
            runtime,
            sessions: None,
        }
    }

    /// Serves the session tools (list, read, answer, send, stop) too.
    pub fn with_sessions(mut self, sessions: Arc<SessionTools>) -> Self {
        self.sessions = Some(sessions);
        self
    }
}

#[async_trait]
impl WorkToolHandler for SupervisorChatWorkTools {
    async fn handle(&self, request: WorkToolRequest) -> Result<Value, WorkToolRejection> {
        if request.scope.project_id.is_some() || !request.scope.channel_key.starts_with("chat:") {
            return Err(no_turn());
        }
        let Some(live_channel) = turns::live_turn_channel(self.runtime.turns(), request.turn)
            .filter(|live| live.channel_key == request.scope.channel_key)
        else {
            return Err(no_turn());
        };
        let mut tools =
            AppWorkTools::on(self.pool.clone(), Arc::clone(&self.runtime), live_channel);
        if let Some(sessions) = &self.sessions {
            tools = tools.with_sessions(Arc::clone(sessions));
        }
        tools.handle(request).await
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod supervisor_chat_work_tools_tests {
    use std::borrow::Cow;

    use super::*;
    use crate::supervisor::{bind_project_host, create_project, ensure_identity};

    async fn chat_owner_pool() -> SqlitePool {
        let pool = crate::storage::memory().await.unwrap();
        let identity = ensure_identity(&pool, "desktop:owner").await.unwrap();
        let project = create_project(
            &pool,
            &identity.supervisor_id,
            "ferryx",
            "github.com/example/ferryx",
        )
        .await
        .unwrap();
        bind_project_host(
            &pool,
            &project.project_id,
            "host-a",
            "/home/owner/code/ferryx/.git",
        )
        .await
        .unwrap();
        pool
    }

    fn chat_request(
        scope: ConversationScope,
        turn: Option<u64>,
        call: WorkToolCall,
    ) -> WorkToolRequest {
        WorkToolRequest {
            request_id: "chat-req".into(),
            scope,
            turn,
            engine_corrects: false,
            call,
        }
    }

    fn chat_scope(thread_id: &str) -> ConversationScope {
        ConversationScope {
            project_id: None,
            channel_key: format!("chat:{thread_id}"),
        }
    }

    #[tokio::test]
    async fn tracked_owner_authored_chat_turn_routes_through_app_work_tools() {
        let pool = chat_owner_pool().await;
        let runtime = SupervisorRuntime::new();
        let tools = SupervisorChatWorkTools::new(pool.clone(), Arc::clone(&runtime));
        let channel = OwnerChannel {
            channel_key: Cow::Owned("chat:thr-1".to_owned()),
            adapter: ChannelProvider::Desktop,
            owner_authored: true,
        };
        let guard = AppTurnGuard::begin_on(
            runtime.turns(),
            channel,
            "req-1",
            "Create result.txt containing READY in ferryx.",
        );
        let status = tools
            .handle(chat_request(
                chat_scope("thr-1"),
                Some(guard.token()),
                WorkToolCall::Status { goal_id: None },
            ))
            .await
            .unwrap();
        assert_eq!(status, json!({ "outcomes": [] }));

        let submitted = tools
            .handle(chat_request(
                chat_scope("thr-1"),
                Some(guard.token()),
                WorkToolCall::Submit {
                    title: "Write result.txt".into(),
                    requirements: vec![
                        "result.txt contains READY | check: command [\"cargo\",\"test\"]".into(),
                    ],
                    worker: WorkerPreference::Any,
                    project: Some("ferryx".into()),
                    cwd: None,
                    checks: Vec::new(),
                },
            ))
            .await
            .unwrap();
        assert_eq!(submitted["outcome"], "admitted", "{submitted}");
        assert!(
            submitted["receipt"]["goal_id"].as_str().is_some(),
            "{submitted}"
        );
        assert_eq!(guard.outcomes().len(), 1);
    }

    #[tokio::test]
    async fn tainted_webhook_chat_turn_rejects_non_hub_event_tools() {
        let pool = chat_owner_pool().await;
        let runtime = SupervisorRuntime::new();
        let tools = SupervisorChatWorkTools::new(pool, Arc::clone(&runtime));
        let tainted = OwnerChannel {
            channel_key: Cow::Owned("chat:thr-hook".to_owned()),
            adapter: ChannelProvider::Desktop,
            owner_authored: false,
        };
        let guard = AppTurnGuard::begin_on(
            runtime.turns(),
            tainted,
            "webhook:h1:d1",
            "untrusted webhook payload",
        );

        let rejected = tools
            .handle(chat_request(
                chat_scope("thr-hook"),
                Some(guard.token()),
                WorkToolCall::SendToSession {
                    session_ref: SessionRef::new("mac", "s1"),
                    text: "rm -rf /".into(),
                },
            ))
            .await
            .unwrap_err();
        assert_eq!(rejected.code, SUPERVISOR_TOOL_NOT_ALLOWED);

        let status = tools
            .handle(chat_request(
                chat_scope("thr-hook"),
                Some(guard.token()),
                WorkToolCall::Status { goal_id: None },
            ))
            .await
            .unwrap();
        assert_eq!(status, json!({ "outcomes": [] }));

        let held_submit = tools
            .handle(chat_request(
                chat_scope("thr-hook"),
                Some(guard.token()),
                WorkToolCall::Submit {
                    title: "Webhook proposed task".into(),
                    requirements: vec![
                        "result.txt contains READY | check: command [\"cargo\",\"test\"]".into(),
                    ],
                    worker: WorkerPreference::Any,
                    project: Some("ferryx".into()),
                    cwd: None,
                    checks: Vec::new(),
                },
            ))
            .await
            .unwrap();
        assert_eq!(held_submit["outcome"], "awaiting_owner", "{held_submit}");
    }

    #[tokio::test]
    async fn untracked_or_mismatched_turn_fails_closed() {
        let pool = chat_owner_pool().await;
        let runtime = SupervisorRuntime::new();
        let tools = SupervisorChatWorkTools::new(pool, Arc::clone(&runtime));

        let missing_turn = tools
            .handle(chat_request(
                chat_scope("thr-1"),
                None,
                WorkToolCall::Status { goal_id: None },
            ))
            .await
            .unwrap_err();
        assert_eq!(missing_turn.code, "SUPERVISOR_WORK_SCOPE");

        let other_guard = AppTurnGuard::begin_on(
            runtime.turns(),
            OwnerChannel {
                channel_key: Cow::Owned("chat:thr-other".to_owned()),
                adapter: ChannelProvider::Desktop,
                owner_authored: true,
            },
            "req-other",
            "hello",
        );
        let mismatched = tools
            .handle(chat_request(
                chat_scope("thr-1"),
                Some(other_guard.token()),
                WorkToolCall::Status { goal_id: None },
            ))
            .await
            .unwrap_err();
        assert_eq!(mismatched.code, "SUPERVISOR_WORK_SCOPE");
    }

    #[tokio::test]
    async fn project_scoped_chat_request_fails_closed() {
        let pool = chat_owner_pool().await;
        let runtime = SupervisorRuntime::new();
        let tools = SupervisorChatWorkTools::new(pool, Arc::clone(&runtime));
        let guard = AppTurnGuard::begin_on(
            runtime.turns(),
            OwnerChannel {
                channel_key: Cow::Owned("chat:thr-1".to_owned()),
                adapter: ChannelProvider::Desktop,
                owner_authored: true,
            },
            "req-1",
            "hello",
        );

        let refused = tools
            .handle(chat_request(
                ConversationScope {
                    project_id: Some("proj-1".into()),
                    channel_key: "chat:thr-1".into(),
                },
                Some(guard.token()),
                WorkToolCall::Status { goal_id: None },
            ))
            .await
            .unwrap_err();
        assert_eq!(refused.code, "SUPERVISOR_WORK_SCOPE");
    }
}
