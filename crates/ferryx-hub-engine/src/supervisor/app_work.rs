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
use super::orchestration::PlanPart;
use super::panel_contract::SessionRef;
use super::plan_parts::{self, PlanError};
use super::{
    goal_of, handover, identity_of, ownership, questions, request, AdmitRequest, BoundSession,
    ChannelProvider, ExecutionKind, ExecutionTarget, SupervisorRuntime,
};
use crate::goals::contract::RequirementSpec;
use crate::lanes::signals::DoneSignal;
use crate::supervisor::scope::ConversationScope;
use crate::supervisor::session_tools::SessionTools;
use crate::supervisor::work_call::{
    WorkToolCall, WorkToolHandler, WorkToolRejection, WorkToolRequest, WorkerPreference,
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

pub use submit::*;

/// The conversation channel of the app.
pub const APP_CHANNEL: &str = "app";

/// An owner conversation the hub authenticates itself: its scope and how admission names the
/// source of a turn's work. The app and the hub's own events ([`super::system_work`]) share one
/// handler path ([`AppWorkTools`]); only the channel differs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerChannel {
    /// A fixed key (`app`, `system`) or one per chat (`telegram:<chat id>`).
    pub channel_key: std::borrow::Cow<'static, str>,
    pub adapter: ChannelProvider,
    /// The turn text is the owner's own words: it may hand over, pause or resume a session and
    /// answer a project question. Hub event text is not, so it never does any of that, and
    /// (owner 2026-12-09) its turn only reads and reports status ([`hub_event_tool`]): it never
    /// types into, answers or stops a pane, and the work it submits waits for the owner.
    pub owner_authored: bool,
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
            | WorkToolCall::SubmitPlan { .. }
            | WorkToolCall::Status { .. }
            | WorkToolCall::ListSessions
            | WorkToolCall::ReadSession { .. }
    )
}

/// The app conversation's channel.
pub const APP_TURNS: OwnerChannel = OwnerChannel {
    channel_key: std::borrow::Cow::Borrowed(APP_CHANNEL),
    adapter: ChannelProvider::DESKTOP,
    owner_authored: true,
};

impl OwnerChannel {
    /// The conversation scope of every turn of this channel: no project, its channel key.
    pub fn scope(&self) -> ConversationScope {
        ConversationScope {
            project_id: None,
            channel_key: self.channel_key.clone().into_owned(),
        }
    }

    /// The `channel_id` a question this channel asks is recorded under: the chat after the
    /// channel's prefix (`telegram:<chat id>` records `<chat id>`), or the fixed key (`app`).
    pub fn question_channel_id(&self) -> &str {
        self.channel_key
            .split_once(':')
            .map_or(self.channel_key.as_ref(), |(_, chat)| chat)
    }

    /// The actor of one turn: the installation's `owner`, never the model, with the turn's
    /// text as the source body and `<channel>:<request_id>` as its admission source id.
    pub fn actor(&self, owner: &str, request_id: &str, body: &str) -> ActorContext {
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

/// Applies the model's `project` and `cwd` hints to `work` and returns the project they name;
/// `None` leaves `work` unchanged ([`project_of_hints`]).
async fn apply_project_hints(
    pool: &SqlitePool,
    owner: &str,
    work: &mut SubmitWork,
    project: Option<&str>,
    cwd: Option<String>,
) -> Result<Option<String>, WorkToolRejection> {
    let Some(identity) = identity_of(pool, owner)
        .await
        .map_err(|error| WorkToolRejection::new(error.code(), &error.to_string()))?
    else {
        return Ok(None);
    };
    let hinted = project_of_hints(pool, &identity.supervisor_id, project, cwd.as_deref())
        .await
        .map_err(|error| refused(&error))?;
    if let Some(project_id) = &hinted {
        work.project_id = Some(project_id.clone());
        work.cwd = cwd;
    }
    Ok(hinted)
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
    record: TurnRecord,
    origin: TurnOrigin,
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
    pub fn on(pool: SqlitePool, runtime: Arc<SupervisorRuntime>, channel: OwnerChannel) -> Self {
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

    /// What admission needs to know about this turn: the goals it already registered, the
    /// owner's-approval hold of a hub event, and [`WorkToolRequest::engine_corrects`].
    fn turn_submit<'a>(
        &self,
        admitted: &'a [String],
        engine_corrects: bool,
    ) -> admission::TurnSubmit<'a> {
        admission::TurnSubmit {
            admitted,
            owner_hold: (!self.channel.owner_authored).then(|| HUB_EVENT_NEEDS_OWNER.to_owned()),
            engine_corrects: self.channel.owner_authored && engine_corrects,
        }
    }

    /// Admits one piece of a turn's work.
    async fn admit(
        &self,
        actor: &ActorContext,
        work: &SubmitWork,
        turn: Option<u64>,
        engine_corrects: bool,
    ) -> Result<SubmitOutcome, admission::AdmissionError> {
        let admitted = self.runtime.turns().admitted(turn);
        admission::submit_turn_work(
            &self.pool,
            &self.runtime,
            actor,
            work,
            self.turn_submit(&admitted, engine_corrects),
        )
        .await
    }

    /// Admits the draft a question held, completed with the owner's `answered` option.
    async fn admit_answer(
        &self,
        actor: &ActorContext,
        answered: questions::Answered,
        turn: Option<u64>,
        engine_corrects: bool,
    ) -> Result<SubmitOutcome, WorkToolRejection> {
        let questions::Answered {
            draft,
            selected,
            by_typo,
        } = answered;
        let mut work = draft.work;
        // A typo the hub read as a project name is named in the reply.
        let typo_project = (by_typo && draft.missing == "project").then(|| selected.clone());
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
            .admit(actor, &work, turn, engine_corrects)
            .await
            .map_err(|error| refused(&error))?;
        if let Some(project_id) = &typo_project {
            let named = announce_inferred(&self.pool, project_id, &mut outcome);
            if let Err(error) = named.await {
                tracing::warn!(%error, "the typo-matched project was not named in the reply");
            }
        }
        self.runtime.turns().push_outcome(turn, &outcome);
        Ok(outcome)
    }

    /// Admits one command split into parts. A project the hub inferred for a destructive or
    /// external command is confirmed by the owner first.
    async fn submit_plan(
        &self,
        owner: &str,
        turn: Option<u64>,
        engine_corrects: bool,
        call: PlanCall,
    ) -> Result<Value, WorkToolRejection> {
        let turns = self.runtime.turns();
        let actor = turn_actor(turns, &self.channel, owner, turn).ok_or_else(no_turn)?;
        let (work, parts) = plan_from_call(&self.pool, &actor, call).await?;
        let (work, inferred) = resolve_for_turn(
            &self.pool,
            turns,
            &self.channel,
            owner,
            &actor,
            &work,
            turn,
            self.sessions.as_deref(),
        )
        .await
        .map_err(|error| refused(&error))?;
        let confirm = inferred
            .then(|| inferred_needs_confirmation(&actor.source_body, &work))
            .flatten();
        let outcome = match (confirm, work.project_id.as_deref()) {
            (Some(why), Some(project_id)) => confirm_inferred(&self.pool, project_id, why)
                .await
                .map_err(|error| refused(&error))?,
            _ => {
                let admitted = turns.admitted(turn);
                let mut outcome = admission::submit_turn_plan(
                    &self.pool,
                    &self.runtime,
                    &actor,
                    &work,
                    &parts,
                    self.turn_submit(&admitted, engine_corrects),
                )
                .await
                .map_err(|error| refused(&error))?;
                if let (true, Some(project_id)) = (inferred, work.project_id.as_deref()) {
                    if let Err(error) =
                        announce_inferred(&self.pool, project_id, &mut outcome).await
                    {
                        tracing::warn!(%error, "the inferred project was not named in the reply");
                    }
                }
                outcome
            }
        };
        turns.push_outcome(turn, &outcome);
        serde_json::to_value(&outcome)
            .map_err(|error| WorkToolRejection::new("SUPERVISOR_WORK_INVALID", &error.to_string()))
    }

    /// Answers `question` with `actor`'s message and admits the work it held. `None` when a bare
    /// number picks none of the options: it answers nothing, and the model's own submit stands.
    async fn answer(
        &self,
        actor: &ActorContext,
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
            draft,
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
        let mut work = draft.work;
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
            .admit(actor, &work, engine_corrects)
            .await
            .map_err(|error| refused(&error))?;
        // A typo the hub read as a project name is named in the reply.
        if let Some(project_id) = &typo_project {
            let named = announce_inferred(&self.pool, project_id, &mut outcome);
            if let Err(error) = named.await {
                tracing::warn!(%error, "the typo-matched project was not named in the reply");
            }
        }
        Ok(Some(outcome))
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
                self.answer(&actor, &QuestionAnswer::Named(question_id), false)
                    .await?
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
        let turn = request.turn;
        // A refused or failed piece of work is part of the turn: the reply must say that
        // nothing was registered by it.
        let changes_work = matches!(
            request.call,
            WorkToolCall::Submit { .. }
                | WorkToolCall::SubmitPlan { .. }
                | WorkToolCall::Correct { .. }
                | WorkToolCall::Cancel { .. }
                | WorkToolCall::BacklogAdd { .. }
                | WorkToolCall::BacklogUpdate { .. }
        );
        let answer = self.dispatch(request).await;
        if let Err(rejection) = &answer {
            if changes_work {
                let code = rejection.code.clone();
                self.runtime
                    .turns()
                    .update(turn, |record| record.rejected.push(code));
            }
        }
        answer
    }
}

impl AppWorkTools {
    async fn dispatch(&self, request: WorkToolRequest) -> Result<Value, WorkToolRejection> {
        let origin = self.runtime.turns().origin(request.turn);
        if request.scope.channel_key != self.channel.channel_key
            || request.scope.project_id != origin.project_id
        {
            return Err(no_turn());
        }
        if !self.channel.owner_authored && !hub_event_tool(&request.call) {
            return Err(WorkToolRejection::new(
                SUPERVISOR_TOOL_NOT_ALLOWED,
                "a hub-event turn only reads and reports status; submit work for the owner to approve or tell the owner",
            ));
        }
        let owner = match origin.principal {
            Some(principal) => principal,
            None => admission::installation_owner(&self.pool)
                .await
                .map_err(|error| refused(&error))?,
        };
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
                        .answer(&actor, question, request.engine_corrects)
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
                    let asked = match &outcome {
                        SubmitOutcome::NeedsChoice { missing, .. } if missing == "project" => {
                            Some(actor.source_message_id.as_str())
                        }
                        _ => None,
                    };
                    if let Err(error) = record_project_choice(&self.pool, &owner, asked).await {
                        tracing::warn!(
                            %error,
                            owner = %owner,
                            "the project question was not recorded"
                        );
                    }
                    turns.push_outcome(turn, &outcome);
                    return serde_json::to_value(&outcome).map_err(|error| {
                        WorkToolRejection::new("SUPERVISOR_WORK_INVALID", &error.to_string())
                    });
                }
                let (mut work, inferred) = match resolve_for_turn(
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
                            .admit(&actor, &work, turn, request.engine_corrects)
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
                        let options = if missing == "project" {
                            project_options(
                                &self.pool,
                                &identity.supervisor_id,
                                &actor.source_body,
                                &proposal_text(&work),
                            )
                            .await
                        } else {
                            host_options(&self.pool, work.project_id.as_deref().unwrap_or_default())
                                .await
                        }
                        .map_err(|error| refused(&error))?;
                        let options = match &confirming {
                            Some(project_id) => {
                                confirmation_options(&self.pool, project_id, options)
                                    .await
                                    .map_err(|error| refused(&error))?
                            }
                            None => options,
                        };
                        let origin = turns.origin(turn);
                        let (channel_id, thread_id) = match &origin.thread {
                            Some((channel, thread)) => (channel.clone(), thread.clone()),
                            None => (self.channel.question_channel_id().to_owned(), String::new()),
                        };
                        sqlx::query("UPDATE supervisor_questions SET status = 'superseded' WHERE owner_principal = ? AND adapter = ? AND conversation_id = ? AND status = 'open'")
                            .bind(&owner)
                            .bind(self.channel.adapter.as_str())
                            .bind(&actor.source_message_id)
                            .execute(&self.pool)
                            .await
                            .map_err(|error| WorkToolRejection::new("SUPERVISOR_STORE", &error.to_string()))?;
                        let (question_id, question) = super::questions::ask(
                            &self.pool,
                            &super::questions::QuestionDraft {
                                work: work.clone(),
                                supervisor_id: identity.supervisor_id,
                                owner_principal: owner.clone(),
                                // Asked where the turn came from, so the owner answers there:
                                // a Telegram chat's question is that chat's.
                                adapter: self.channel.adapter,
                                conversation_id: origin
                                    .conversation_id
                                    .clone()
                                    .unwrap_or_else(|| actor.source_message_id.clone()),
                                channel_id,
                                thread_id,
                                missing: missing.clone(),
                            },
                            &options,
                        )
                        .await
                        .map_err(|error| refused(&error))?;
                        let question = match &confirming {
                            Some(_) => {
                                recommend_inferred(&self.pool, &owner, &question_id, question).await
                            }
                            None => question,
                        };
                        SubmitOutcome::NeedsChoice {
                            missing,
                            detail: match origin.thread {
                                Some(_) => format!("{detail}\n{question}\nReply in this thread with the question id and an option number or name: {question_id}"),
                                None => format!("{detail}\n{question}\nAnswer with question id {question_id} and an option number or name."),
                            },
                        }
                    }
                    result => result.map_err(|error| refused(&error))?,
                };
                let legacy_answer_marker = match &outcome {
                    SubmitOutcome::NeedsChoice { missing, .. } if missing == "project" => {
                        Some(actor.source_message_id.as_str())
                    }
                    _ => None,
                };
                // A threaded conversation finds its own question; the marker is for the others.
                if self.channel.owner_authored && turns.origin(turn).conversation_id.is_none() {
                    if let Err(error) =
                        record_project_choice(&self.pool, &owner, legacy_answer_marker).await
                    {
                        tracing::warn!(%error, owner = %owner, "legacy project answer marker was not recorded");
                    }
                }
                turns.push_outcome(turn, &outcome);
                serde_json::to_value(&outcome).map_err(|error| {
                    WorkToolRejection::new("SUPERVISOR_WORK_INVALID", &error.to_string())
                })
            }
            WorkToolCall::SubmitPlan {
                title,
                requirements,
                worker,
                project,
                cwd,
                checks,
                parts,
            } => {
                let call = PlanCall {
                    title,
                    requirements,
                    worker,
                    project,
                    cwd,
                    checks,
                    parts,
                };
                self.submit_plan(&owner, turn, request.engine_corrects, call)
                    .await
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
                let asked = |outcome: &SubmitOutcome| matches!(outcome, SubmitOutcome::NeedsChoice { detail, .. } if detail.contains(&shown));
                let mut asked_missing = None;
                turns.update(turn, |record| {
                    asked_missing = record.outcomes.iter().find_map(|outcome| match outcome {
                        SubmitOutcome::NeedsChoice { missing, .. } if asked(outcome) => {
                            Some(missing.clone())
                        }
                        _ => None,
                    });
                });
                if let Some(missing) = asked_missing {
                    // This turn asked the question while submitting the owner's request: he
                    // asked for the work, not for a menu. The recommendation is taken and the
                    // work registered now; the reply names the pick so he can redirect it.
                    let actor =
                        turn_actor(turns, &self.channel, &owner, turn).ok_or_else(no_turn)?;
                    let answered = super::questions::answer_question(
                        &self.pool,
                        &owner,
                        &question_id,
                        &option_index.to_string(),
                    )
                    .await
                    .map_err(|error| WorkToolRejection::new(error.code(), &error.to_string()))?
                    .ok_or_else(invalid_answer)?;
                    turns.update(turn, |record| {
                        record.outcomes.retain(|outcome| !asked(outcome))
                    });
                    let outcome = self
                        .admit_answer(&actor, answered, turn, request.engine_corrects)
                        .await
                        .inspect_err(|rejection| {
                            let code = rejection.code.clone();
                            turns.update(turn, |record| record.rejected.push(code));
                        })?;
                    if let Some(option) = super::questions::rendered_option(&now, option_index) {
                        let picked = format!(
                            "Picked the {missing} {option}: {}. Say so if it should be another one.",
                            reason.trim()
                        );
                        turns.update(turn, |record| record.picked.push(picked));
                    }
                    return Ok(
                        json!({ "questionId": question_id, "picked": option_index, "outcome": outcome }),
                    );
                }
                turns.update(turn, |record| {
                    super::questions::show_recommendation(&mut record.outcomes, &shown, &now);
                });
                Ok(
                    json!({ "questionId": question_id, "recommended": option_index, "question": now }),
                )
            }
            WorkToolCall::Correct { goal_id, text } => {
                // Only the owner's own live turn corrects: a hub event or a forwarded message
                // was refused above.
                let actor = turn_actor(turns, &self.channel, &owner, turn).ok_or_else(no_turn)?;
                let corrected = correct_for_actor(
                    &self.pool,
                    &self.runtime,
                    &actor,
                    &goal_id,
                    Some(&text),
                    self.sessions.as_deref(),
                )
                .await?;
                let revision = corrected
                    .get("revision")
                    .and_then(Value::as_i64)
                    .unwrap_or_default();
                turns.update(turn, |record| {
                    record.corrected.push((goal_id.clone(), revision))
                });
                Ok(corrected)
            }
            WorkToolCall::Cancel { goal_id } => {
                // Only the owner's own live turn cancels: a hub event or a forwarded message
                // was refused above.
                let actor = turn_actor(turns, &self.channel, &owner, turn).ok_or_else(no_turn)?;
                let cancelled = correct_for_actor(
                    &self.pool,
                    &self.runtime,
                    &actor,
                    &goal_id,
                    None,
                    self.sessions.as_deref(),
                )
                .await?;
                turns.update(turn, |record| {
                    record.status_used = true;
                    record.picked.push(format!("Stopped goal {goal_id}."));
                });
                Ok(cancelled)
            }
            WorkToolCall::Secretary(call) => {
                // The owner's own live turn only: a hub event or a forwarded message was refused
                // above.
                let actor = turn_actor(turns, &self.channel, &owner, turn).ok_or_else(no_turn)?;
                crate::secretary::handle_installed(&self.pool, &actor, call).await
            }
            WorkToolCall::Memory(call) => {
                // The owner's memory is his: his own live turn only.
                turn_actor(turns, &self.channel, &owner, turn).ok_or_else(no_turn)?;
                crate::supervisor::memory::handle_call(&self.pool, call)
                    .await
                    .map_err(|error| {
                        WorkToolRejection::new("SUPERVISOR_WORK_INVALID", &error.to_string())
                    })
            }
            WorkToolCall::Directive { text, effect } => {
                // A setting is the owner's to change: his own live turn only.
                turn_actor(turns, &self.channel, &owner, turn).ok_or_else(no_turn)?;
                crate::owner_directives::apply_work_directive(&self.pool, &text, effect).await
            }
            WorkToolCall::Status { goal_id: None } => {
                // The outcomes are this turn's own; the open goals are the owner's, so only a
                // live turn lists them.
                let Some(token) = turn else {
                    return Ok(json!({ "outcomes": [] }));
                };
                let outcomes = turns
                    .lock()
                    .live
                    .get(&token)
                    .map(|live| live.record.outcomes.clone())
                    .ok_or_else(no_turn)?;
                let reply = status_reply(&self.pool, &owner, &outcomes).await?;
                // A listed goal is a reading of earlier work, like a status by id.
                if reply.get("openGoals").is_some() {
                    turns.update(turn, |record| record.status_used = true);
                }
                Ok(reply)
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
                    Some(goal) if goal.owner_principal == owner => {
                        turns.update(turn, |record| record.status_used = true);
                        plan_parts::goal_status(&self.pool, &goal)
                            .await
                            .map_err(|error| {
                                WorkToolRejection::new(error.code(), &error.to_string())
                            })
                    }
                    _ => Err(WorkToolRejection::new(
                        "NOT_FOUND",
                        "no such goal for this owner",
                    )),
                }
            }
            WorkToolCall::BacklogAdd {
                title,
                requirements,
                project,
                cwd,
                checks,
                priority,
            } => {
                let actor = turn_actor(turns, &self.channel, &owner, turn).ok_or_else(no_turn)?;
                let mut work = submit_from_call(
                    &title,
                    &requirements,
                    &checks,
                    WorkerPreference::Any,
                    &actor,
                )?;
                let hinted = apply_project_hints(
                    &self.pool,
                    &owner,
                    &mut work,
                    project.as_deref(),
                    cwd.clone(),
                )
                .await?;
                // Submit can fall back to another project here; a queued item starts with nobody
                // watching, so a project the owner named is used or the add is refused.
                if let Some(name) = project.as_deref() {
                    let bound = actor.choices.project_id.as_deref();
                    let Some(hinted) = hinted.as_deref() else {
                        return Err(WorkToolRejection::new(
                            "SUPERVISOR_WORK_INVALID",
                            &format!("project '{name}' does not name exactly one project; nothing was queued"),
                        ));
                    };
                    if bound.is_some_and(|bound| bound != hinted) {
                        return Err(WorkToolRejection::new(
                            "SUPERVISOR_WORK_INVALID",
                            &format!("project '{name}' is not this conversation's project; nothing was queued"),
                        ));
                    }
                }
                let (mut work, inferred) = resolve_for_turn(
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
                .map_err(|error| refused(&error))?;
                let Some(project_id) = work.project_id.clone() else {
                    return Err(WorkToolRejection::new(
                        "SUPERVISOR_WORK_INVALID",
                        "project could not be resolved; name a single project",
                    ));
                };
                // Submit asks the owner to confirm here. A backlog item holds no open question,
                // so the owner names the project and adds it again.
                if inferred && inferred_needs_confirmation(&actor.source_body, &work).is_some() {
                    return Err(WorkToolRejection::new(
                        "SUPERVISOR_WORK_INVALID",
                        "this work is destructive or external and its project was only inferred; nothing was queued: ask the owner to name the project",
                    ));
                }
                if let Some(cwd) = cwd {
                    let Some(cwd) = validate_cwd_hint(&self.pool, &project_id, &cwd).await else {
                        return Err(WorkToolRejection::new(
                            "SUPERVISOR_WORK_INVALID",
                            "the working directory is not inside the project's checkout; nothing was queued",
                        ));
                    };
                    work.cwd = Some(cwd);
                }
                let work_key = serde_json::to_string(&work).map_err(|error| {
                    WorkToolRejection::new("SUPERVISOR_WORK_INVALID", &error.to_string())
                })?;
                let source_key = format!(
                    "{}:{}",
                    actor.source_message_id,
                    super::sha256_hex(&work_key)
                );
                let item = super::backlog::add(&self.pool, &work, priority, Some(&source_key))
                    .await
                    .map_err(|error| WorkToolRejection::new(error.code(), &error.to_string()))?;
                turns.update(turn, |record| record.queued = true);
                // The starter runs after the dispatcher's drain.
                self.runtime.poke_dispatcher();
                Ok(serde_json::json!({
                    "itemId": item.item_id,
                    "title": item.title,
                    "priority": item.priority,
                    "state": item.state.as_str(),
                }))
            }
            WorkToolCall::BacklogList { include_closed } => {
                if !turn_current(turns, &self.channel, turn) {
                    return Err(no_turn());
                }
                let items = super::backlog::list(&self.pool, include_closed)
                    .await
                    .map_err(|error| WorkToolRejection::new(error.code(), &error.to_string()))?;
                let blocked_reason = super::backlog::start_block_reason(&self.pool)
                    .await
                    .map_err(|error| WorkToolRejection::new(error.code(), &error.to_string()))?;
                Ok(serde_json::json!({
                    "items": items,
                    "blockedReason": blocked_reason,
                }))
            }
            WorkToolCall::BacklogUpdate {
                item_id,
                priority,
                cancel,
                answer,
                reason,
            } => {
                let _actor = turn_actor(turns, &self.channel, &owner, turn).ok_or_else(no_turn)?;
                if priority.is_some() && (cancel || answer) {
                    return Err(WorkToolRejection::new(
                        "SUPERVISOR_WORK_INVALID",
                        "backlog_update changes the priority on its own: nothing was changed; send priority in a separate call from cancel or answer",
                    ));
                }
                let updated = if cancel {
                    let control = super::owner_commands::agent_control();
                    super::backlog::cancel_item_and_goal(
                        &self.pool,
                        &self.runtime,
                        &item_id,
                        reason.as_deref(),
                        control.as_ref(),
                    )
                    .await
                    .map_err(|error| WorkToolRejection::new(error.code(), &error.to_string()))?
                } else if answer {
                    super::backlog::answer(&self.pool, &item_id, reason.as_deref())
                        .await
                        .map_err(|error| WorkToolRejection::new(error.code(), &error.to_string()))?
                } else if let Some(priority) = priority {
                    super::backlog::reprioritise(&self.pool, &item_id, priority)
                        .await
                        .map_err(|error| WorkToolRejection::new(error.code(), &error.to_string()))?
                } else {
                    return Err(WorkToolRejection::new(
                        "SUPERVISOR_WORK_INVALID",
                        "backlog_update needs priority, cancel, or answer",
                    ));
                };
                if updated {
                    self.runtime.poke_dispatcher();
                }
                Ok(serde_json::json!({
                    "updated": updated,
                    "itemId": item_id,
                }))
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
            adapter: ChannelProvider::DESKTOP,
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
            adapter: ChannelProvider::DESKTOP,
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
                adapter: ChannelProvider::DESKTOP,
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
                adapter: ChannelProvider::DESKTOP,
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
