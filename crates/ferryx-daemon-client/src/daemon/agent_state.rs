use crate::daemon::protocol::{
    AgentBlockedKind, AgentOutcome, AgentProviderSession, AgentStateOrigin, AgentStateWireSource,
};
use ferryx_core::protocol_kernels::{
    resolve_agent_state, AgentActivity, AgentStateEffect, AgentStateInput, ProgramReport,
    ProgramReportState,
};
use ferryx_terminal::program_status::{BlockedKind, ProgramState, ProgramStatusSummary};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::broadcast;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentState {
    pub session_id: String,
    pub state: String,
    pub agent: Option<String>,
    pub provider_session: Option<AgentProviderSession>,
    /// What the agent is blocked on, when it can name it. Carried to the inbox so a waiting
    /// session can show the question instead of only a state word.
    pub detail: Option<String>,
    /// Who produced this state. `idle` from a running agent and `idle` from a daemon release are
    /// the same word with opposite meanings for screen inference, so the producer travels along.
    pub origin: AgentStateOrigin,
    /// How the turn behind an `idle` ended, when the producer said so (OSC 7501 done/error).
    pub outcome: Option<AgentOutcome>,
    /// What a `blocked` session needs from the user, when the producer said so.
    pub kind: Option<AgentBlockedKind>,
}

impl AgentState {
    /// A session state the daemon produced: `activity` from the kernel, the identity from the caller.
    fn produced(
        session_id: &str,
        activity: AgentActivity,
        agent: Option<String>,
        provider_session: Option<AgentProviderSession>,
        detail: Option<String>,
    ) -> Self {
        Self {
            session_id: session_id.to_string(),
            state: activity.word,
            agent,
            provider_session,
            detail,
            origin: activity.origin,
            outcome: activity.outcome,
            kind: activity.kind,
        }
    }

    fn activity(&self) -> AgentActivity {
        AgentActivity {
            word: self.state.clone(),
            origin: self.origin,
            outcome: self.outcome,
            kind: self.kind,
        }
    }

    fn with_activity(self, activity: AgentActivity) -> Self {
        Self {
            state: activity.word,
            origin: activity.origin,
            outcome: activity.outcome,
            kind: activity.kind,
            ..self
        }
    }
}

/// Every kernel decision a hub made, as `specs/AgentStateTrace.tla` records, for trace export.
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug, Clone)]
struct AgentStateDecision {
    input: AgentStateInput,
    incoming: Option<AgentActivity>,
    effect: AgentStateEffect,
    after: Option<AgentActivity>,
}

/// Whether a session's state word says its agent is mid-turn.
pub fn is_working(word: &str) -> bool {
    ferryx_core::protocol_kernels::AgentStateWord::parse(word)
        == Some(ferryx_core::protocol_kernels::AgentStateWord::Working)
}

/// The kernel's view of an OSC 7501 summary; `None` once its records are cleared.
fn program_report(summary: Option<&ProgramStatusSummary>) -> Option<ProgramReport> {
    let summary = summary?;
    let state = match summary.state {
        ProgramState::Clear => return None,
        ProgramState::Working => ProgramReportState::Working,
        ProgramState::Blocked => ProgramReportState::Blocked,
        ProgramState::Done => ProgramReportState::Done,
        ProgramState::Error => ProgramReportState::Error,
        ProgramState::Idle => ProgramReportState::Idle,
    };
    Some(ProgramReport {
        state,
        kind: summary.kind.map(|kind| match kind {
            BlockedKind::Permission => AgentBlockedKind::Permission,
            BlockedKind::Question => AgentBlockedKind::Question,
            BlockedKind::Auth => AgentBlockedKind::Auth,
        }),
    })
}

#[derive(Clone, Debug)]
pub struct AgentStateUpdate {
    pub state: AgentState,
    pub is_snapshot: bool,
    /// The newest action the session's agent reported (`AgentStateReport::last_action`), kept
    /// beside the state rather than in it so every `AgentState` literal stays unchanged.
    pub last_action: Option<String>,
    /// Whether the state's provider session is known only from the agent's launch arguments.
    pub launch_argv: bool,
}

pub struct AgentStateSubscription {
    pub snapshot: Option<AgentState>,
    /// The session's last reported action at the moment `snapshot` was read.
    pub snapshot_last_action: Option<String>,
    /// [`AgentStateUpdate::launch_argv`] for `snapshot`.
    pub snapshot_launch_argv: bool,
    pub receiver: broadcast::Receiver<AgentStateUpdate>,
    hub: Arc<AgentStateHub>,
}

/// The provider session and `stateSource` a state travels with. The marker has room for one source,
/// so a protocol report leaves out an identity it could not mark as read from the launch arguments.
pub fn wire_identity(
    state: &AgentState,
    launch_argv: bool,
) -> (Option<AgentProviderSession>, Option<AgentStateWireSource>) {
    match state.origin.wire_source() {
        Some(source) if launch_argv => (None, Some(source)),
        None if launch_argv => (
            state.provider_session.clone(),
            Some(AgentStateWireSource::LaunchArgv),
        ),
        source => (state.provider_session.clone(), source),
    }
}

/// An identity-only change: what the caller saw, and what it proved instead.
#[derive(Clone, Debug)]
pub struct IdentityCorrection {
    pub expected_agent: Option<String>,
    pub expected_provider: Option<AgentProviderSession>,
    pub agent: String,
    pub provider: Option<AgentProviderSession>,
}

/// A conversation learned from a session's agent, as a committing daemon hands it to its
/// successor (`HandoverTransaction::agent_conversations`). An agent that switched conversations and
/// is idle reports nothing until its next turn, and its launch arguments still name the old one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LearnedConversation {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    pub provider_session: AgentProviderSession,
    /// The agent had left the pane.
    #[serde(default)]
    pub released: bool,
    /// The state word the agent itself last reported to the predecessor (its extension's own
    /// report, never a screen guess). A reporter sends only changes, so without it a successor
    /// never learns that an agent idle since before the handover is idle, and every message
    /// to that pane waited as AGENT_BOOTING (sps-fix3-queue). Absent from older predecessors.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported_state: Option<String>,
}

pub struct AgentStateHub {
    retained: Mutex<HashMap<String, AgentState>>,
    /// Revision of the newest OSC 7501 summary seen per session. Locked only while `retained`
    /// is held, so the revision check and the state it guards change together.
    protocol_revisions: Mutex<HashMap<String, u64>>,
    /// Newest non-empty `last_action` each session's agent reported. Locked only while
    /// `retained` is held, so a broadcast always carries the action current at its state.
    last_actions: Mutex<HashMap<String, String>>,
    /// Provider id each session holds only because its agent's launch arguments name it. Locked
    /// only while `retained` is held, like `last_actions`.
    launch_argv_ids: Mutex<HashMap<String, String>>,
    tx: broadcast::Sender<AgentStateUpdate>,
    #[cfg(any(test, feature = "test-support"))]
    decisions: Mutex<Vec<AgentStateDecision>>,
}

impl Default for AgentStateHub {
    fn default() -> Self {
        Self::new(64)
    }
}

impl AgentStateHub {
    pub fn new(capacity: usize) -> Self {
        Self {
            retained: Mutex::new(HashMap::new()),
            protocol_revisions: Mutex::new(HashMap::new()),
            last_actions: Mutex::new(HashMap::new()),
            launch_argv_ids: Mutex::new(HashMap::new()),
            tx: broadcast::channel(capacity).0,
            #[cfg(any(test, feature = "test-support"))]
            decisions: Mutex::new(Vec::new()),
        }
    }

    /// Runs one input through the precedence kernel (`ferryx_core::protocol_kernels`) and returns
    /// what it does and the activity it leaves, or `None` when it changes nothing.
    fn decide(
        &self,
        previous: Option<&AgentState>,
        input: AgentStateInput,
        incoming: Option<&AgentState>,
    ) -> Option<(AgentStateEffect, AgentActivity)> {
        let previous = previous.map(AgentState::activity);
        let incoming = incoming.map(AgentState::activity);
        let effect = resolve_agent_state(previous.as_ref(), input);
        let after = effect.apply(previous.as_ref(), incoming.as_ref());
        #[cfg(any(test, feature = "test-support"))]
        self.decisions.lock().push(AgentStateDecision {
            input,
            incoming: incoming.clone(),
            effect: effect.clone(),
            after: after.clone(),
        });
        if effect == AgentStateEffect::Ignore {
            return None;
        }
        Some((effect, after?))
    }

    /// The decisions made since the last call, as `specs/AgentStateTrace.tla` records numbered
    /// from `first_step`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn take_trace_records(&self, first_step: u64) -> Vec<String> {
        std::mem::take(&mut *self.decisions.lock())
            .into_iter()
            .zip(first_step..)
            .map(|(decision, step)| {
                ferryx_core::protocol_kernels::agent_state_trace_record(
                    step,
                    decision.input,
                    decision.incoming.as_ref(),
                    &decision.effect,
                    decision.after.as_ref(),
                )
            })
            .collect()
    }

    /// Sends one update with the session's current last action. Callers hold `retained`.
    fn broadcast(&self, state: AgentState, is_snapshot: bool) {
        let last_action = self.last_actions.lock().get(&state.session_id).cloned();
        let launch_argv = self.names_launch_argv(&state);
        let _ = self.tx.send(AgentStateUpdate {
            state,
            is_snapshot,
            last_action,
            launch_argv,
        });
    }

    /// Whether `state` still names the conversation read from its agent's launch arguments.
    /// Callers hold `retained`.
    fn names_launch_argv(&self, state: &AgentState) -> bool {
        state.provider_session.as_ref().is_some_and(|provider| {
            self.launch_argv_ids.lock().get(&state.session_id) == Some(&provider.id)
        })
    }

    /// Whether `previous` holds a conversation of `state`'s agent that was learned otherwise, so
    /// an id read from the launch arguments must not replace it. Callers hold `retained`.
    fn holds_learned(&self, previous: Option<&AgentState>, state: &AgentState) -> bool {
        previous.is_some_and(|previous| {
            previous.provider_session.is_some()
                && !self.names_launch_argv(previous)
                && match (&previous.agent, &state.agent) {
                    (Some(held), Some(named)) => {
                        ferryx_terminal::foreground::same_agent_family(held, named)
                    }
                    _ => true,
                }
        })
    }

    pub fn publish_canonical(&self, state: AgentState) {
        self.publish_canonical_with_action(state, None);
    }

    /// [`Self::publish_canonical`] for a paired host's frame that marked its provider session as
    /// read from the launch arguments: the mark goes on to this hub's clients. A conversation
    /// learned here stays, and a frame that then changes nothing is not re-broadcast.
    pub fn publish_canonical_launch_argv(&self, state: AgentState) {
        self.publish_report(state, None, true);
    }

    /// Whether `state` is retained already with an identity that is not marked as read from the
    /// launch arguments. While it is marked, an unmarked report of the same state is still news:
    /// it confirms the conversation.
    pub fn retains_confirmed(&self, state: &AgentState) -> bool {
        let retained = self.retained.lock();
        retained.get(&state.session_id) == Some(state) && !self.names_launch_argv(state)
    }

    /// Publishes an agent's own report together with the action it named. `None` (or blank)
    /// keeps the previously reported action: a state change without one did not undo it.
    pub fn publish_canonical_with_action(&self, state: AgentState, last_action: Option<String>) {
        self.publish_report(state, last_action, false);
    }

    fn publish_report(
        &self,
        mut state: AgentState,
        last_action: Option<String>,
        mut launch_argv: bool,
    ) {
        let mut retained = self.retained.lock();
        self.note_last_action_locked(&state.session_id, last_action);
        let previous = retained.get(&state.session_id);
        if launch_argv {
            if self.holds_learned(previous, &state) {
                state.provider_session = previous.and_then(|held| held.provider_session.clone());
                launch_argv = false;
            }
            if previous == Some(&state) {
                return;
            }
        } else if let Some(held) = previous.filter(|held| {
            state.provider_session.is_none()
                && held.provider_session.is_some()
                && match (&held.agent, &state.agent) {
                    (Some(held), Some(named)) => {
                        ferryx_terminal::foreground::same_agent_family(held, named)
                    }
                    _ => false,
                }
        }) {
            // A report that names no conversation did not leave it: mhc reports a question it
            // waits on without one, and the pane's chat must keep reading the same transcript.
            state.provider_session = held.provider_session.clone();
            launch_argv = self.names_launch_argv(held);
        }
        let Some((_, activity)) = self.decide(previous, AgentStateInput::Report, Some(&state))
        else {
            return;
        };
        let state = state.with_activity(activity);
        if let Some(provider) = &state.provider_session {
            self.note_launch_argv_locked(&state.session_id, Some(provider).filter(|_| launch_argv));
        }
        retained.insert(state.session_id.clone(), state.clone());
        self.broadcast(state, false);
    }

    /// Records a reported action ahead of a publication that does not take one (a predecessor's
    /// frame through `publish_legacy`).
    pub fn note_last_action(&self, session_id: &str, last_action: Option<String>) {
        let _retained = self.retained.lock();
        self.note_last_action_locked(session_id, last_action);
    }

    fn note_last_action_locked(&self, session_id: &str, last_action: Option<String>) {
        if let Some(action) = last_action.filter(|action| !action.trim().is_empty()) {
            self.last_actions
                .lock()
                .insert(session_id.to_string(), action);
        }
    }

    /// Records, ahead of `publish_legacy`, whether a predecessor's frame marked its provider
    /// session as read from the launch arguments. `None` clears the mark.
    pub fn note_launch_argv(&self, session_id: &str, provider: Option<&AgentProviderSession>) {
        let retained = self.retained.lock();
        // A conversation learned here stays learned when a peer only read it from the arguments.
        let learned = retained.get(session_id).is_some_and(|state| {
            state.provider_session.is_some()
                && !self.names_launch_argv(state)
                && state.provider_session.as_ref().map(|held| &held.id)
                    == provider.map(|provider| &provider.id)
        });
        if !learned {
            self.note_launch_argv_locked(session_id, provider);
        }
    }

    fn note_launch_argv_locked(&self, session_id: &str, provider: Option<&AgentProviderSession>) {
        let mut ids = self.launch_argv_ids.lock();
        if let Some(provider) = provider {
            ids.insert(session_id.to_string(), provider.id.clone());
        } else {
            ids.remove(session_id);
        }
    }

    /// The newest action the session's agent reported, if any.
    #[cfg(any(test, feature = "test-support"))]
    pub fn last_action(&self, session_id: &str) -> Option<String> {
        let _retained = self.retained.lock();
        self.last_actions.lock().get(session_id).cloned()
    }

    /// Applies an identity-only correction iff the retained identity is still the one the process
    /// walk was taken against.
    ///
    /// A plain republication would overwrite whatever activity or provider landed during the
    /// blocking walk, and would resurrect a session the user had already removed. So the identity
    /// fields are compared and replaced under the publishers' lock, and only when they still match.
    ///
    /// Returns `false` for a removed session, a changed expectation, or a cleared publication; the
    /// caller then re-reads, because a correction is never applied to state it did not observe.
    pub fn correct_identity(&self, session_id: &str, correction: IdentityCorrection) -> bool {
        let mut retained = self.retained.lock();
        let Some(previous) = retained.get(session_id) else {
            return false;
        };
        if previous.agent != correction.expected_agent
            || previous.provider_session != correction.expected_provider
        {
            return false;
        }
        let mut state = previous.clone();
        state.agent = Some(correction.agent);
        state.provider_session = correction.provider;
        retained.insert(session_id.to_string(), state.clone());
        self.broadcast(state, false);
        true
    }

    /// Publishes a provider session the daemon discovered from the pane's agent process, unless
    /// the session already carries a live one. The check and the insert share the publishers'
    /// lock, so an identity the agent reported for itself is never replaced by a discovered one.
    ///
    /// `baseline` is the provider session the hub retained when this agent process was first
    /// seen. A release keeps the exited agent's identity, so that leftover (and only that one) may
    /// be replaced by the identity the next agent in the pane is discovered to hold.
    ///
    /// Discovery names the session only. The retained state word and detail are kept, and a
    /// session whose agent reports its own state (or whose activity the user reset) keeps that
    /// origin, so a discovered id never lifts the screen-inference suppression a self-report
    /// installed, nor undoes a manual reset.
    pub fn publish_discovered(
        &self,
        state: AgentState,
        baseline: Option<&AgentProviderSession>,
    ) -> bool {
        self.publish_discovered_from(state, baseline, false)
    }

    /// [`Self::publish_discovered`] for an id only the agent's launch arguments name: it reaches
    /// clients marked, because the agent may have switched conversations since it started, and it
    /// never replaces one learned from the agent.
    pub fn publish_launch_argv(
        &self,
        state: AgentState,
        baseline: Option<&AgentProviderSession>,
    ) -> bool {
        self.publish_discovered_from(state, baseline, true)
    }

    fn publish_discovered_from(
        &self,
        mut state: AgentState,
        baseline: Option<&AgentProviderSession>,
        launch_argv: bool,
    ) -> bool {
        let mut retained = self.retained.lock();
        let previous = retained.get(&state.session_id);
        if launch_argv && self.holds_learned(previous, &state) {
            return false;
        }
        let previous_confirmed = previous.map(|state| self.without_launch_argv(state));
        let input = AgentStateInput::Discovered {
            holds_live_provider: holds_live_provider(
                if launch_argv {
                    previous
                } else {
                    previous_confirmed.as_ref()
                },
                baseline,
            ),
        };
        let Some((_, activity)) = self.decide(previous, input, Some(&state)) else {
            return false;
        };
        if let Some(previous) = previous {
            state.detail = previous.detail.clone();
        }
        let state = state.with_activity(activity);
        let provider = state.provider_session.as_ref();
        self.note_launch_argv_locked(&state.session_id, provider.filter(|_| launch_argv));
        retained.insert(state.session_id.clone(), state.clone());
        self.broadcast(state, false);
        true
    }

    /// Publishes the pane program's OSC 7501 status (`None` once its records are cleared).
    ///
    /// `revision` orders the summaries of a session: the mirror numbers each change under its
    /// lock, but publication runs after the lock is released, so two changes can arrive here in
    /// the opposite order. One older than a revision already seen is dropped, and the mirror never
    /// re-reports its newer summary, so accepting it would pin the session to stale state.
    ///
    /// Returns whether anything was published. A session whose agent reports through the
    /// extension (`Agent` origin) is never touched: that report is authoritative while it lives.
    /// A clear only releases a state the protocol itself installed, so a terminal reset in a pane
    /// that never spoke OSC 7501 does not suppress screen inference. The release hands the
    /// session back to screen inference (an origin that claims no activity); an explicit `idle`
    /// report stays the program's own. An unchanged state is not re-broadcast.
    pub fn publish_protocol(
        &self,
        session_id: &str,
        revision: u64,
        summary: Option<&ProgramStatusSummary>,
    ) -> bool {
        let mut retained = self.retained.lock();
        {
            let mut revisions = self.protocol_revisions.lock();
            let newest = revisions.entry(session_id.to_string()).or_insert(0);
            if revision <= *newest {
                return false;
            }
            *newest = revision;
        }
        let previous = retained.get(session_id);
        let report = program_report(summary);
        let Some((_, activity)) = self.decide(previous, AgentStateInput::Protocol(report), None)
        else {
            return false;
        };
        // A report names its own program and question; a clear hands the session back to screen
        // inference with the identity it had.
        let reported = summary.filter(|_| report.is_some());
        let state = AgentState::produced(
            session_id,
            activity,
            reported
                .and_then(|summary| summary.app.clone())
                .or_else(|| previous.and_then(|state| state.agent.clone())),
            previous.and_then(|state| state.provider_session.clone()),
            reported
                .filter(|summary| summary.state == ProgramState::Blocked)
                .and_then(|summary| summary.message.clone()),
        );
        if previous == Some(&state) {
            return false;
        }
        retained.insert(session_id.to_string(), state.clone());
        self.broadcast(state, false);
        true
    }

    pub fn release_manual(&self, session_id: &str) {
        let mut retained = self.retained.lock();
        let previous = retained.get(session_id).cloned();
        let Some((_, activity)) =
            self.decide(previous.as_ref(), AgentStateInput::ManualReset, None)
        else {
            return;
        };
        let state = AgentState::produced(
            session_id,
            activity,
            previous.as_ref().and_then(|s| s.agent.clone()),
            previous.as_ref().and_then(|s| s.provider_session.clone()),
            None,
        );
        tracing::info!(session_id, reason = "manual_reset",
            previous_state = ?previous.as_ref().map(|s| &s.state),
            "agent activity released");
        retained.insert(session_id.to_string(), state.clone());
        self.broadcast(state, false);
    }

    pub fn release_remote(&self, session_id: &str) {
        let mut retained = self.retained.lock();
        let Some(previous) = retained.get(session_id).cloned() else {
            return;
        };
        let Some((_, activity)) =
            self.decide(Some(&previous), AgentStateInput::RemoteRelease, None)
        else {
            return;
        };
        let state = AgentState::produced(
            session_id,
            activity,
            previous.agent,
            previous.provider_session,
            None,
        );
        tracing::info!(
            session_id,
            reason = "remote_session_released",
            previous_state = %previous.state,
            "remote agent activity released"
        );
        retained.insert(session_id.to_string(), state.clone());
        self.broadcast(state, false);
    }

    pub fn release_foreground(&self, session_id: &str) {
        let mut retained = self.retained.lock();
        let previous = retained.get(session_id).cloned();
        // An agent that left the foreground while its own report still said `working` never
        // finished its turn: a finished or stopped turn reports `idle` first. The kernel carries
        // that killed or crashed agent's telemetry as `Error` on the released frame.
        let Some((_, activity)) =
            self.decide(previous.as_ref(), AgentStateInput::ForegroundRelease, None)
        else {
            return;
        };
        let state = AgentState::produced(
            session_id,
            activity,
            previous.as_ref().and_then(|s| s.agent.clone()),
            previous.as_ref().and_then(|s| s.provider_session.clone()),
            None,
        );
        tracing::info!(session_id, reason = "foreground_agent_to_shell",
            previous_state = ?previous.as_ref().map(|s| &s.state),
            "agent activity released");
        retained.insert(session_id.to_string(), state.clone());
        self.broadcast(state, false);
    }

    /// Publishes the positive evidence that an agent process owns this PTY (again).
    ///
    /// This carries no activity of its own. It does two things:
    /// - a released session needs it to undo the inference lockout the release installed;
    /// - it names the agent the process table proved. A pane is not bound to the first agent it
    ///   ever ran: `claude` can quit and `codex` start in the same pane, and keeping the retained
    ///   name meant the identity (and the provider session that resumes it) stayed the exited
    ///   agent's forever, because the self-report wins over the screen everywhere downstream.
    ///   When the sighted agent is a different program, the identity becomes the sighted one and
    ///   the previous agent's provider session is dropped: it names the old agent's conversation.
    ///
    /// `sighted` is the canonical agent the listing proved. `replaced` says the observer saw one
    /// agent take over from another (the caller has already released the previous one).
    ///
    /// A session whose agent reports its own state keeps that report: a sighting never overwrites
    /// a live self-report, because the report comes from the very process being sighted.
    pub fn observe_foreground_agent(
        &self,
        session_id: &str,
        sighted: Option<&'static str>,
        replaced: bool,
    ) {
        let mut retained = self.retained.lock();
        let previous = retained.get(session_id).cloned();
        let sighted_id = sighted.map(ferryx_terminal::foreground::published_agent_id);
        let other_agent = sighted_id.as_deref().is_some_and(|sighted| {
            previous
                .as_ref()
                .and_then(|previous| previous.agent.as_deref())
                .is_none_or(|retained| {
                    !ferryx_terminal::foreground::same_agent_family(retained, sighted)
                })
        });
        let input = AgentStateInput::ForegroundObserved {
            sighted: sighted_id.is_some(),
            other_agent,
            replaced,
        };
        let Some((effect, activity)) = self.decide(previous.as_ref(), input, None) else {
            return;
        };
        let state = match (effect, previous) {
            // The same agent owns the pane again: its identity and detail stay.
            (AgentStateEffect::Relabel { .. }, Some(previous)) => previous.with_activity(activity),
            // A first sighting or a different program: the sighted agent is the identity now, and
            // the previous agent's provider session named the old agent's conversation.
            _ => AgentState::produced(session_id, activity, sighted_id, None, None),
        };
        tracing::info!(
            session_id,
            reason = if replaced { "foreground_agent_replaced" } else { "foreground_shell_to_agent" },
            agent = ?state.agent,
            "agent process observed; screen inference re-armed"
        );
        retained.insert(session_id.to_string(), state.clone());
        self.broadcast(state, false);
    }

    /// Publishes a frame read from a predecessor's attach stream.
    ///
    /// A predecessor that kept SSH/paired sessions across an upgrade is still the only producer
    /// of their state: their agents report through its remote runtime, never through this
    /// daemon's report socket. Its live frames are therefore live edges here. Only its replay
    /// is quiet: the first state seen for a session is a baseline, and a snapshot (what every
    /// new attach starts with) never replaces a state already retained, so re-attaching cannot
    /// mint a completion. A frame equal to the retained state (the same edge delivered by a
    /// second attach stream) is not re-broadcast.
    pub fn publish_legacy(&self, mut state: AgentState, is_snapshot: bool) -> bool {
        let mut retained = self.retained.lock();
        let previous = retained.get(&state.session_id);
        if self.names_launch_argv(&state) && self.holds_learned(previous, &state) {
            state.provider_session = previous.and_then(|held| held.provider_session.clone());
        }
        let input = AgentStateInput::Legacy {
            is_snapshot,
            unchanged: previous == Some(&state),
        };
        let Some((effect, activity)) = self.decide(previous, input, Some(&state)) else {
            return false;
        };
        let baseline = effect == AgentStateEffect::PublishIncoming { baseline: true };
        let state = state.with_activity(activity);
        retained.insert(state.session_id.clone(), state.clone());
        self.broadcast(state, baseline);
        true
    }

    /// Subscribes while holding the same lock used by publishers, then reads the snapshot. A
    /// publication is therefore either represented by the snapshot or queued on the receiver.
    pub fn subscribe(self: &Arc<Self>, session_id: &str) -> AgentStateSubscription {
        let retained = self.retained.lock();
        let receiver = self.tx.subscribe();
        let snapshot = retained.get(session_id).cloned();
        let snapshot_last_action = self.last_actions.lock().get(session_id).cloned();
        let snapshot_launch_argv = snapshot
            .as_ref()
            .is_some_and(|state| self.names_launch_argv(state));
        AgentStateSubscription {
            snapshot,
            snapshot_last_action,
            snapshot_launch_argv,
            receiver,
            hub: Arc::clone(self),
        }
    }

    /// The updates of every session from now on.
    pub fn subscribe_updates(&self) -> broadcast::Receiver<AgentStateUpdate> {
        self.tx.subscribe()
    }

    /// `state` without an identity known only from the launch arguments. Callers hold `retained`.
    fn without_launch_argv(&self, state: &AgentState) -> AgentState {
        let mut state = state.clone();
        if self.names_launch_argv(&state) {
            state.provider_session = None;
        }
        state
    }

    /// Every session's updates, for a daemon-wide reader that keeps no snapshot.
    pub fn subscribe_all(&self) -> broadcast::Receiver<AgentStateUpdate> {
        self.tx.subscribe()
    }

    /// The session's state as readers may act on it. An identity known only from the launch
    /// arguments is left out: the agent may have left that conversation, and a client can hold
    /// the newer one. [`Self::launch_argv_session`] and subscribers get it as what it is.
    pub fn current(&self, session_id: &str) -> Option<AgentState> {
        let retained = self.retained.lock();
        let state = retained.get(session_id)?;
        Some(self.without_launch_argv(state))
    }

    /// The conversation only the agent's launch arguments name, for a reader that shows one when
    /// nothing better is known.
    pub fn launch_argv_session(&self, session_id: &str) -> Option<AgentProviderSession> {
        let retained = self.retained.lock();
        let state = retained
            .get(session_id)
            .filter(|state| self.names_launch_argv(state))?;
        state.provider_session.clone()
    }

    /// The retained state itself, for publishers that compare or replace its identity.
    pub fn retained_state(&self, session_id: &str) -> Option<AgentState> {
        self.retained.lock().get(session_id).cloned()
    }

    /// The conversations a successor cannot find out by itself: all but those read only from the
    /// launch arguments.
    pub fn learned_conversations(&self) -> Vec<LearnedConversation> {
        let retained = self.retained.lock();
        retained
            .values()
            .filter(|state| !self.names_launch_argv(state))
            .filter_map(|state| {
                Some(LearnedConversation {
                    session_id: state.session_id.clone(),
                    agent: state.agent.clone(),
                    provider_session: state.provider_session.clone()?,
                    released: state.origin == AgentStateOrigin::ProcessReleased,
                    reported_state: (state.origin == AgentStateOrigin::Agent)
                        .then(|| state.state.clone()),
                })
            })
            .collect()
    }

    /// Successor side of [`Self::learned_conversations`]. It names the conversation only: the
    /// activity stays the screen's to infer, or what this daemon already knows. An identity this
    /// daemon has, or another agent's state, is newer and stays. Returns whether it was taken.
    pub fn adopt_learned(&self, learned: LearnedConversation) -> bool {
        let mut retained = self.retained.lock();
        let previous = retained.get(&learned.session_id);
        // The agent's own last report carries over as its report; otherwise the activity is the
        // screen's to infer.
        let reported = learned.reported_state.filter(|_| !learned.released);
        let incoming = AgentState {
            session_id: learned.session_id,
            state: reported.clone().unwrap_or_else(|| {
                ferryx_core::protocol_kernels::AgentStateWord::Idle
                    .as_str()
                    .to_string()
            }),
            agent: learned.agent,
            provider_session: Some(learned.provider_session),
            detail: None,
            origin: if learned.released {
                AgentStateOrigin::ProcessReleased
            } else if reported.is_some() {
                AgentStateOrigin::Agent
            } else {
                AgentStateOrigin::ProcessObserved
            },
            outcome: None,
            kind: None,
        };
        let state = if let Some(previous) = previous {
            let other_agent = match (&previous.agent, &incoming.agent) {
                (Some(held), Some(named)) => {
                    !ferryx_terminal::foreground::same_agent_family(held, named)
                }
                _ => false,
            };
            if previous.provider_session.is_some() || other_agent {
                return false;
            }
            AgentState {
                agent: previous.agent.clone().or(incoming.agent),
                provider_session: incoming.provider_session,
                ..previous.clone()
            }
        } else {
            let input = AgentStateInput::Legacy {
                is_snapshot: true,
                unchanged: false,
            };
            let Some((_, activity)) = self.decide(None, input, Some(&incoming)) else {
                return false;
            };
            incoming.with_activity(activity)
        };
        retained.insert(state.session_id.clone(), state.clone());
        self.broadcast(state, true);
        true
    }

    /// Every session's state, for deciding whether a conversation may be continued elsewhere. An
    /// agent that still runs may be writing the conversation it was started with, so that one
    /// counts too; once the agent left the pane, only a conversation learned from it does.
    pub fn continue_sources(&self) -> Vec<AgentState> {
        let retained = self.retained.lock();
        retained
            .values()
            .map(|state| match state.origin {
                AgentStateOrigin::ProcessReleased => self.without_launch_argv(state),
                _ => state.clone(),
            })
            .collect()
    }

    pub fn remove(&self, session_id: &str) {
        let mut retained = self.retained.lock();
        retained.remove(session_id);
        self.protocol_revisions.lock().remove(session_id);
        self.last_actions.lock().remove(session_id);
        self.launch_argv_ids.lock().remove(session_id);
    }
}

/// Whether `current` carries a provider identity discovery must leave alone: one the agent
/// reported itself, or any identity published since `baseline` (the one retained when the
/// current agent process was first seen) was taken.
pub fn holds_live_provider(
    current: Option<&AgentState>,
    baseline: Option<&AgentProviderSession>,
) -> bool {
    current.is_some_and(|state| {
        state.provider_session.as_ref().is_some_and(|provider| {
            state.origin == AgentStateOrigin::Agent || !same_provider_binding(provider, baseline)
        })
    })
}

/// Do these two provider sessions name the same conversation?
///
/// The launcher is ignored: it says which program hosts the conversation, never that a different
/// one started. Without this, enriching a released leftover with `launcher = Mhc` would make it
/// differ from its own baseline and permanently suppress discovery of the next conversation.
fn same_provider_binding(
    provider: &AgentProviderSession,
    baseline: Option<&AgentProviderSession>,
) -> bool {
    let Some(baseline) = baseline else {
        return false;
    };
    provider.key == baseline.key
        && provider.id == baseline.id
        && provider.transcript_path == baseline.transcript_path
}

impl AgentStateSubscription {
    pub fn resynchronize(&mut self, session_id: &str) -> Option<AgentState> {
        let fresh = self.hub.subscribe(session_id);
        self.receiver = fresh.receiver;
        self.snapshot = fresh.snapshot;
        self.snapshot_last_action = fresh.snapshot_last_action;
        self.snapshot_launch_argv = fresh.snapshot_launch_argv;
        self.snapshot.clone()
    }
}

pub trait AgentStateSink: Send + Sync {
    /// Synchronously accept an agent state update. Returns true if accepted (or already in that state).
    fn accept(&self, state: AgentState) -> bool;
    /// [`Self::accept`] for a state whose provider session the host read only from the agent's
    /// launch arguments, so it may not name the current conversation.
    fn accept_launch_argv(&self, state: AgentState) -> bool {
        self.accept(state)
    }
    /// Release retained remote agent activity when the remote target exits or disconnects permanently.
    fn release(&self, _session_id: &str) {}
}

impl AgentStateSink for AgentStateHub {
    fn accept(&self, state: AgentState) -> bool {
        if !self.retains_confirmed(&state) {
            self.publish_canonical(state);
        }
        true
    }

    fn accept_launch_argv(&self, state: AgentState) -> bool {
        self.publish_canonical_launch_argv(state);
        true
    }

    fn release(&self, session_id: &str) {
        self.release_remote(session_id);
    }
}

impl ferryx_terminal::program_status_ingest::ProgramStatusPublisher for AgentStateHub {
    fn publish(
        &self,
        session_id: &str,
        change: &ferryx_terminal::program_status_ingest::ProgramStatusChange,
    ) {
        self.publish_protocol(session_id, change.revision, change.summary.as_ref());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(session_id: &str, value: &str) -> AgentState {
        AgentState {
            session_id: session_id.to_string(),
            state: value.to_string(),
            agent: Some("omo".to_string()),
            provider_session: None,
            detail: None,
            origin: AgentStateOrigin::Agent,
            outcome: None,
            kind: None,
        }
    }

    fn provider(id: &str) -> AgentProviderSession {
        AgentProviderSession {
            launcher: None,
            key: crate::daemon::protocol::AgentProviderSessionKey::SessionId,
            id: id.to_string(),
            transcript_path: None,
        }
    }

    /// The identity a proven `mhc` pane carries: same conversation, launcher now named.
    fn mhc_claimed(id: &str) -> AgentProviderSession {
        AgentProviderSession {
            launcher: Some(crate::daemon::protocol::AgentLauncher::Mhc),
            ..provider(id)
        }
    }

    fn discovered(session_id: &str, agent: &str, id: &str) -> AgentState {
        AgentState {
            session_id: session_id.to_string(),
            state: "idle".to_string(),
            agent: Some(agent.to_string()),
            provider_session: Some(provider(id)),
            detail: None,
            origin: AgentStateOrigin::ProcessDiscovered,
            outcome: None,
            kind: None,
        }
    }

    // Re-explore-4 G2: a discovered identity fills a gap and never overwrites what an agent
    // reported for itself.
    #[test]
    fn a_discovered_identity_never_replaces_one_the_agent_reported() {
        let hub = AgentStateHub::new(8);
        hub.publish_canonical(AgentState {
            provider_session: Some(provider("self-reported")),
            ..state("s1", "working")
        });
        assert!(!hub.publish_discovered(discovered("s1", "omo", "discovered"), None));
        let current = hub.current("s1").unwrap();
        assert_eq!(current.provider_session, Some(provider("self-reported")));
        assert_eq!(current.origin, AgentStateOrigin::Agent);
        // Even when it equals the baseline: the agent's own report is authoritative.
        let own = provider("self-reported");
        assert!(!hub.publish_discovered(discovered("s1", "omo", "x"), Some(&own)));
    }

    #[test]
    fn a_discovered_identity_fills_a_pane_without_one_and_keeps_its_state() {
        let hub = AgentStateHub::new(8);
        for agent in ["kimi", "copilot", "gjc"] {
            let session = format!("pane-{agent}");
            assert!(hub.publish_discovered(discovered(&session, agent, "id-1"), None));
            let current = hub.current(&session).unwrap();
            assert_eq!(current.provider_session, Some(provider("id-1")));
            assert_eq!(current.origin, AgentStateOrigin::ProcessDiscovered);
            // A second discovery does not overwrite the first.
            assert!(!hub.publish_discovered(discovered(&session, agent, "id-2"), None));
            assert_eq!(
                hub.current(&session).unwrap().provider_session,
                Some(provider("id-1"))
            );
        }
        // A retained activity word and detail survive the discovery.
        hub.publish_canonical(AgentState {
            detail: Some("approve?".into()),
            agent: Some("kimi".into()),
            ..state("s2", "blocked")
        });
        assert!(hub.publish_discovered(discovered("s2", "kimi", "id-3"), None));
        let current = hub.current("s2").unwrap();
        assert_eq!(current.state, "blocked");
        assert_eq!(current.detail.as_deref(), Some("approve?"));
        // The self-reported origin is kept, so inference stays suppressed for that pane.
        assert_eq!(current.origin, AgentStateOrigin::Agent);
    }

    #[test]
    fn an_identity_from_the_launch_arguments_stays_marked_until_the_agent_names_one() {
        let hub = Arc::new(AgentStateHub::new(8));
        let mut updates = hub.subscribe("s1").receiver;
        assert!(hub.publish_launch_argv(discovered("s1", "claude", "old"), None));
        let update = updates.try_recv().unwrap();
        let source = Some(AgentStateWireSource::LaunchArgv);
        let marked = (Some(provider("old")), source);
        assert_eq!(wire_identity(&update.state, update.launch_argv), marked);
        // The chat's target check gets none, one that only shows a conversation asks for the hint,
        // and a continue elsewhere is checked against it while the agent runs.
        assert_eq!(hub.current("s1").unwrap().provider_session, None);
        let continued = || hub.continue_sources()[0].provider_session.clone();
        assert_eq!(continued(), Some(provider("old")));
        assert_eq!(hub.launch_argv_session("s1"), Some(provider("old")));
        assert_eq!(
            hub.retained_state("s1").unwrap().provider_session,
            Some(provider("old"))
        );

        // Launching the agent again with the same id makes it current.
        assert!(hub.publish_launch_argv(discovered("s4", "claude", "old"), None));
        assert!(hub.publish_discovered(discovered("s4", "claude", "old"), Some(&provider("old"))));
        assert_eq!(
            hub.current("s4").unwrap().provider_session,
            Some(provider("old"))
        );

        // A live discovery for the same process (baseline None) promotes or replaces a provisional
        // launch-argv / CWD-fallback guess and clears the launch_argv mark.
        assert!(hub.publish_launch_argv(discovered("s5", "antigravity", "guess"), None));
        assert_eq!(hub.current("s5").unwrap().provider_session, None);
        assert!(hub.publish_discovered(discovered("s5", "antigravity", "live-real"), None));
        assert_eq!(
            hub.current("s5").unwrap().provider_session,
            Some(provider("live-real"))
        );
        assert_eq!(hub.launch_argv_session("s5"), None);

        // A release keeps the identity, and what is known about it.
        hub.release_foreground("s1");
        assert!(hub
            .continue_sources()
            .iter()
            .all(|state| state.session_id != "s1" || state.provider_session.is_none()));
        let attached = hub.subscribe("s1");
        let snapshot = attached.snapshot.unwrap();
        assert_eq!(
            wire_identity(&snapshot, attached.snapshot_launch_argv),
            marked
        );
        let protocol = AgentState {
            origin: AgentStateOrigin::Protocol,
            ..snapshot
        };
        assert_eq!(
            wire_identity(&protocol, true),
            (None, Some(AgentStateWireSource::Protocol))
        );

        // The agent's own report settles the conversation, even when it is the same one.
        hub.publish_canonical(AgentState {
            provider_session: Some(provider("old")),
            ..state("s1", "idle")
        });
        let attached = hub.subscribe("s1");
        assert_eq!(
            wire_identity(&attached.snapshot.unwrap(), attached.snapshot_launch_argv),
            (Some(provider("old")), None)
        );
        // A predecessor's frame keeps its mark across the proxy.
        hub.note_launch_argv("s3", Some(&provider("old")));
        assert!(hub.publish_legacy(discovered("s3", "claude", "old"), true));
        assert!(hub.subscribe("s3").snapshot_launch_argv);

        // An id read from the running agent is not marked.
        assert!(hub.publish_discovered(discovered("s2", "claude", "live"), None));
        assert!(!hub.subscribe("s2").snapshot_launch_argv);
    }

    #[test]
    fn an_id_from_the_launch_arguments_never_replaces_a_learned_one() {
        let hub = Arc::new(AgentStateHub::new(8));
        let learned = |session: &str| {
            hub.publish_canonical(AgentState {
                agent: Some("claude".into()),
                provider_session: Some(provider("switched")),
                ..state(session, "idle")
            });
        };
        let kept = |session: &str| {
            assert_eq!(
                hub.current(session).unwrap().provider_session,
                Some(provider("switched")),
                "{session}"
            );
            assert_eq!(hub.launch_argv_session(session), None, "{session}");
        };

        // `claude --resume old`, `/clear`, Ctrl+Z, `fg`: the same process owns the pane again.
        learned("resumed");
        hub.release_foreground("resumed");
        hub.observe_foreground_agent("resumed", Some("claude"), false);
        let baseline = Some(provider("switched"));
        let argv = discovered("resumed", "claude", "old");
        assert!(!hub.publish_launch_argv(argv, baseline.as_ref()));
        kept("resumed");

        // A paired host whose daemon was replaced repeats what the launch arguments say.
        learned("paired");
        let mut updates = hub.subscribe("paired").receiver;
        let frame = AgentState {
            agent: Some("claude".into()),
            provider_session: Some(provider("old")),
            ..state("paired", "idle")
        };
        assert!(hub.accept_launch_argv(frame));
        assert!(updates.try_recv().is_err(), "nothing changed");
        kept("paired");

        // So does a predecessor's attach stream.
        learned("legacy");
        hub.note_launch_argv("legacy", Some(&provider("switched")));
        kept("legacy");
        hub.note_launch_argv("legacy", Some(&provider("old")));
        hub.publish_legacy(
            AgentState {
                state: "working".into(),
                ..discovered("legacy", "claude", "old")
            },
            false,
        );
        kept("legacy");

        // Another agent's conversation is no answer for this one, and a real relaunch is news.
        let other = discovered("resumed", "codex", "codex-id");
        assert!(hub.publish_launch_argv(other, baseline.as_ref()));
        assert_eq!(
            hub.launch_argv_session("resumed"),
            Some(provider("codex-id"))
        );
        hub.release_foreground("paired");
        let relaunched = discovered("paired", "claude", "new");
        assert!(hub.publish_discovered(relaunched, baseline.as_ref()));
        assert_eq!(
            hub.current("paired").unwrap().provider_session,
            Some(provider("new"))
        );
    }

    /// sps-fix3-queue: an agent idle since before a handover reports nothing more (its reporter
    /// sends only changes). The successor takes the agent's own last report with the
    /// conversation; a predecessor that sends no report leaves the activity to the screen.
    #[test]
    fn a_successor_takes_the_state_the_agent_last_reported() {
        let predecessor = AgentStateHub::new(8);
        predecessor.publish_canonical(AgentState {
            agent: Some("omo".into()),
            provider_session: Some(provider("maho")),
            ..state("pane", "idle")
        });
        let learned = predecessor.learned_conversations();
        assert_eq!(learned[0].reported_state.as_deref(), Some("idle"));

        let successor = AgentStateHub::new(8);
        let wire = serde_json::to_string(&learned).unwrap();
        for one in serde_json::from_str::<Vec<LearnedConversation>>(&wire).unwrap() {
            assert!(successor.adopt_learned(one));
        }
        let held = successor.current("pane").unwrap();
        assert_eq!(held.state, "idle");
        assert_eq!(held.origin, AgentStateOrigin::Agent);

        // An older predecessor's record has no reportedState.
        let mut older = serde_json::to_value(&learned).unwrap();
        older[0].as_object_mut().unwrap().remove("reportedState");
        older[0]["sessionId"] = serde_json::json!("old");
        let older: Vec<LearnedConversation> = serde_json::from_value(older).unwrap();
        let successor = AgentStateHub::new(8);
        assert!(successor.adopt_learned(older.into_iter().next().unwrap()));
        assert_eq!(
            successor.current("old").unwrap().origin,
            AgentStateOrigin::ProcessObserved
        );
    }

    #[test]
    fn a_successor_keeps_the_conversations_its_predecessor_learned() {
        let predecessor = AgentStateHub::new(8);
        let claude = |session: &str, id: Option<&str>| AgentState {
            agent: Some("claude".into()),
            provider_session: id.map(provider),
            ..state(session, "idle")
        };
        for session in ["switched", "reported", "statusless", "codex", "left"] {
            predecessor.publish_canonical(claude(session, Some("new")));
        }
        predecessor.release_foreground("left");
        predecessor.publish_canonical(claude("plain", None));
        assert!(predecessor.publish_launch_argv(discovered("argv", "claude", "old"), None));

        let learned = serde_json::to_string(&predecessor.learned_conversations()).unwrap();
        let mut learned: Vec<LearnedConversation> = serde_json::from_str(&learned).unwrap();
        learned.sort_by(|a, b| a.session_id.cmp(&b.session_id));
        let sessions: Vec<_> = learned.iter().map(|one| one.session_id.as_str()).collect();
        assert_eq!(
            sessions,
            ["codex", "left", "reported", "statusless", "switched"]
        );

        let successor = AgentStateHub::new(8);
        successor.publish_canonical(claude("reported", Some("newest")));
        successor.publish_canonical(claude("statusless", None));
        successor.observe_foreground_agent("codex", Some("codex"), false);
        let taken: Vec<_> = learned
            .into_iter()
            .map(|one| successor.adopt_learned(one))
            .collect();
        assert_eq!(taken, [false, true, false, true, true]);

        // The idle agent is seen again and its launch arguments name what it left.
        successor.observe_foreground_agent("switched", Some("claude"), false);
        let argv = discovered("switched", "claude", "old");
        assert!(!successor.publish_launch_argv(argv, Some(&provider("new"))));
        let held = |session: &str| successor.current(session).unwrap();
        assert_eq!(held("switched").provider_session, Some(provider("new")));
        // Its own last report (idle) crossed the handover with the conversation.
        assert_eq!(held("switched").origin, AgentStateOrigin::Agent);
        assert_eq!(held("left").provider_session, Some(provider("new")));
        assert_eq!(held("left").origin, AgentStateOrigin::ProcessReleased);
        assert_eq!(held("reported").provider_session, Some(provider("newest")));
        assert_eq!(held("statusless").provider_session, Some(provider("new")));
        assert_eq!(held("statusless").origin, AgentStateOrigin::Agent);
        assert_eq!(held("codex").provider_session, None);
    }

    #[test]
    fn a_paired_hosts_launch_argument_mark_lasts_until_an_unmarked_frame_confirms_the_id() {
        let hub = Arc::new(AgentStateHub::new(8));
        let mut updates = hub.subscribe("s1").receiver;
        let frame = AgentState {
            provider_session: Some(provider("same")),
            ..state("s1", "idle")
        };
        assert!(hub.accept_launch_argv(frame.clone()));
        assert!(updates.try_recv().unwrap().launch_argv);
        assert!(hub.subscribe("s1").snapshot_launch_argv);
        // A reattach replays the same frame; it is not news.
        assert!(hub.accept_launch_argv(frame.clone()));
        assert!(updates.try_recv().is_err());

        // The agent's own report of the same id is, because clients may now store it.
        assert!(hub.accept(frame.clone()));
        let confirmed = updates.try_recv().unwrap();
        assert_eq!(confirmed.state, frame);
        assert!(!confirmed.launch_argv);

        // Neither producer has anything to add after that.
        assert!(hub.accept(frame.clone()));
        assert!(hub.accept_launch_argv(frame));
        assert!(updates.try_recv().is_err());
        assert!(!hub.subscribe("s1").snapshot_launch_argv);
    }

    #[test]
    fn a_released_agents_leftover_identity_yields_to_the_next_agents_discovery() {
        let hub = AgentStateHub::new(8);
        hub.publish_discovered(discovered("s3", "kimi", "old"), None);
        hub.release_foreground("s3");
        let leftover = hub.current("s3").unwrap().provider_session;
        assert_eq!(leftover, Some(provider("old")));
        // A new agent process starts with the leftover as its baseline: that one may be replaced.
        assert!(!holds_live_provider(
            hub.current("s3").as_ref(),
            leftover.as_ref()
        ));
        assert!(hub.publish_discovered(discovered("s3", "gjc", "new"), leftover.as_ref()));
        assert_eq!(
            hub.current("s3").unwrap().provider_session,
            Some(provider("new"))
        );
        // Anything published since the baseline is live.
        assert!(holds_live_provider(
            hub.current("s3").as_ref(),
            leftover.as_ref()
        ));
        assert!(!hub.publish_discovered(discovered("s3", "gjc", "newer"), leftover.as_ref()));
        assert!(!holds_live_provider(None, None));
    }

    #[test]
    fn a_binding_differs_on_the_conversation_and_never_on_the_launcher() {
        // What makes two provider sessions the same conversation: the key, the id, and the path.
        let base = provider("same");
        let with_path = AgentProviderSession {
            transcript_path: Some("/stores/a.jsonl".into()),
            ..base.clone()
        };
        assert!(same_provider_binding(&base, Some(&base)));
        assert!(same_provider_binding(&with_path, Some(&with_path)));
        // The launcher says which program hosts it, not that it is another conversation.
        assert!(same_provider_binding(
            &AgentProviderSession {
                launcher: Some(crate::daemon::protocol::AgentLauncher::Mhc),
                ..base.clone()
            },
            Some(&base)
        ));
        // A different id, key or path is a different conversation.
        assert!(!same_provider_binding(&provider("other"), Some(&base)));
        assert!(!same_provider_binding(
            &AgentProviderSession {
                key: crate::daemon::protocol::AgentProviderSessionKey::ConversationId,
                ..base.clone()
            },
            Some(&base)
        ));
        assert!(!same_provider_binding(&with_path, Some(&base)));
        assert!(!same_provider_binding(&base, None));
    }

    #[test]
    fn enriching_a_leftover_with_a_launcher_does_not_suppress_the_next_discovery() {
        // A released leftover carries no launcher. Correcting its agent must be able to add one
        // without the enrichment making it look like a newer claim than its own baseline - that
        // would suppress discovery of the next conversation for the rest of the pane's life.
        let hub = AgentStateHub::new(8);
        hub.publish_discovered(discovered("s4", "omo", "old"), None);
        hub.release_foreground("s4");
        let leftover = hub.current("s4").unwrap().provider_session;
        let corrected = AgentProviderSession {
            launcher: Some(crate::daemon::protocol::AgentLauncher::Mhc),
            ..provider("old")
        };
        assert!(hub.correct_identity(
            "s4",
            IdentityCorrection {
                expected_agent: Some("omo".into()),
                expected_provider: leftover.clone(),
                agent: "maho".into(),
                provider: Some(corrected),
            }
        ));
        // Same conversation, different hosting program: still the baseline, still replaceable.
        assert!(!holds_live_provider(
            hub.current("s4").as_ref(),
            leftover.as_ref()
        ));
        assert!(hub.publish_discovered(discovered("s4", "maho", "new"), leftover.as_ref()));
        assert_eq!(
            hub.current("s4").unwrap().provider_session,
            Some(provider("new"))
        );
    }

    #[test]
    fn an_identity_correction_replaces_only_the_identity() {
        let hub = AgentStateHub::new(8);
        hub.publish_canonical(AgentState {
            detail: Some("approve?".into()),
            outcome: Some(crate::daemon::protocol::AgentOutcome::Done),
            origin: AgentStateOrigin::Protocol,
            ..state("s5", "blocked")
        });
        let before = hub.current("s5").unwrap();
        assert!(hub.correct_identity(
            "s5",
            IdentityCorrection {
                expected_agent: before.agent.clone(),
                expected_provider: before.provider_session.clone(),
                agent: "maho".into(),
                provider: Some(provider("kept")),
            }
        ));
        let after = hub.current("s5").unwrap();
        assert_eq!(after.agent.as_deref(), Some("maho"));
        assert_eq!(after.provider_session, Some(provider("kept")));
        // Everything that is not identity is untouched.
        assert_eq!(after.state, before.state);
        assert_eq!(after.detail, before.detail);
        assert_eq!(after.outcome, before.outcome);
        assert_eq!(after.origin, before.origin);
    }

    #[test]
    fn a_correction_against_a_moved_identity_or_absent_session_does_nothing() {
        let hub = AgentStateHub::new(8);
        hub.publish_canonical(AgentState {
            provider_session: Some(provider("current")),
            ..state("s6", "idle")
        });
        let stale = IdentityCorrection {
            expected_agent: Some("omo".into()),
            expected_provider: Some(provider("previous")),
            agent: "maho".into(),
            provider: None,
        };
        assert!(!hub.correct_identity("s6", stale));
        // Unchanged: a rejected correction publishes nothing at all.
        assert_eq!(hub.current("s6").unwrap().agent.as_deref(), Some("omo"));
        assert!(!hub.correct_identity(
            "absent",
            IdentityCorrection {
                expected_agent: Some("omo".into()),
                expected_provider: None,
                agent: "maho".into(),
                provider: None,
            }
        ));
        assert!(hub.current("absent").is_none());
    }

    #[test]
    fn a_correction_is_a_compare_and_swap_not_a_blind_write() {
        // The reconciler runs off a snapshot taken earlier; the live state may have moved on since.
        // The expected identity is the whole guarantee that it never overwrites a newer report.
        let hub = AgentStateHub::new(8);
        hub.publish_canonical(AgentState {
            provider_session: Some(provider("first")),
            ..state("s7", "idle")
        });
        let snapshot = hub.current("s7").unwrap();
        // A newer report lands before the correction does.
        hub.publish_canonical(AgentState {
            provider_session: Some(provider("second")),
            ..state("s7", "working")
        });
        assert!(!hub.correct_identity(
            "s7",
            IdentityCorrection {
                expected_agent: snapshot.agent.clone(),
                expected_provider: snapshot.provider_session.clone(),
                agent: "maho".into(),
                provider: Some(provider("first")),
            }
        ));
        let after = hub.current("s7").unwrap();
        assert_eq!(after.agent.as_deref(), Some("omo"));
        assert_eq!(after.provider_session, Some(provider("second")));
        assert_eq!(after.state, "working");
    }

    #[test]
    fn a_correction_survives_an_activity_only_change_and_keeps_the_newer_activity() {
        // An identity-only CAS is *supposed* to tolerate a newer activity word: the reconciler's
        // proof is about who the pane is, not about what it is doing right now.
        let hub = Arc::new(AgentStateHub::new(8));
        hub.publish_canonical(AgentState {
            provider_session: Some(provider("first")),
            ..state("s8", "idle")
        });
        let snapshot = hub.current("s8").unwrap();
        hub.publish_canonical(AgentState {
            detail: Some("awaiting input".into()),
            provider_session: Some(provider("first")),
            ..state("s8", "blocked")
        });
        assert!(hub.correct_identity(
            "s8",
            IdentityCorrection {
                expected_agent: snapshot.agent.clone(),
                expected_provider: snapshot.provider_session.clone(),
                agent: "maho".into(),
                provider: Some(mhc_claimed("first")),
            }
        ));
        let after = hub.current("s8").unwrap();
        assert_eq!(after.agent.as_deref(), Some("maho"));
        // The activity that landed during the walk is the pane's, not the correction's.
        assert_eq!(after.state, "blocked");
        assert_eq!(after.detail.as_deref(), Some("awaiting input"));
    }

    #[test]
    fn a_correction_is_refused_when_the_identity_it_observed_is_gone() {
        // Cases 3 and 4 need a publisher that can actually move the provider: both protocol
        // branches carry it forward, so asserting through them would test nothing.
        for (label, landed) in [
            (
                "different agent",
                AgentState {
                    agent: Some("claude".into()),
                    ..state("s9", "idle")
                },
            ),
            (
                "moved provider",
                AgentState {
                    provider_session: Some(provider("second")),
                    ..state("s9", "idle")
                },
            ),
            (
                "cleared identity",
                AgentState {
                    agent: None,
                    provider_session: None,
                    ..state("s9", "idle")
                },
            ),
            (
                "removed session",
                AgentState {
                    session_id: "elsewhere".into(),
                    ..state("s9", "idle")
                },
            ),
        ] {
            let hub = Arc::new(AgentStateHub::new(8));
            hub.publish_canonical(AgentState {
                provider_session: Some(provider("first")),
                ..state("s9", "idle")
            });
            let snapshot = hub.current("s9").unwrap();
            if label == "removed session" {
                hub.remove("s9");
            } else {
                hub.publish_canonical(landed.clone());
            }
            assert!(
                !hub.correct_identity(
                    "s9",
                    IdentityCorrection {
                        expected_agent: snapshot.agent.clone(),
                        expected_provider: snapshot.provider_session.clone(),
                        agent: "maho".into(),
                        provider: Some(mhc_claimed("first")),
                    }
                ),
                "{label}: a correction never applies to state it did not observe"
            );
            // And a refusal emits nothing at all.
            let mut subscription = hub.subscribe("s9");
            assert!(subscription.receiver.try_recv().is_err(), "{label}: silent");
        }
    }

    #[test]
    fn a_correction_keeps_every_non_identity_field() {
        let hub = Arc::new(AgentStateHub::new(8));
        let original = AgentState {
            provider_session: Some(provider("first")),
            state: "blocked".into(),
            detail: Some("pick a branch".into()),
            outcome: Some(AgentOutcome::Done),
            kind: Some(AgentBlockedKind::Question),
            ..state("s10", "blocked")
        };
        hub.publish_canonical(original.clone());
        assert!(hub.correct_identity(
            "s10",
            IdentityCorrection {
                expected_agent: original.agent.clone(),
                expected_provider: original.provider_session.clone(),
                agent: "maho".into(),
                provider: Some(mhc_claimed("first")),
            }
        ));
        let after = hub.current("s10").unwrap();
        assert_eq!(
            (after.state, after.detail, after.outcome, after.kind),
            (
                original.state,
                original.detail,
                original.outcome,
                original.kind
            )
        );
        assert!(matches!(after.origin, AgentStateOrigin::Agent));
    }

    #[tokio::test]
    async fn manual_reset_clears_state_and_recovers_on_next_transition() {
        let hub = Arc::new(AgentStateHub::new(8));
        hub.publish_canonical(state("s1", "working"));
        let mut subscription = hub.subscribe("s1");
        assert_eq!(hub.current("s1").unwrap().state, "working");

        hub.release_manual("s1");

        let update = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            subscription.receiver.recv(),
        )
        .await
        .expect("manual reset event")
        .expect("state stream");
        assert_eq!(update.state.state, "idle");
        assert!(!update.is_snapshot);
        assert_eq!(hub.current("s1").unwrap().state, "idle");

        hub.publish_canonical(state("s1", "working"));
        let next_update = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            subscription.receiver.recv(),
        )
        .await
        .expect("next transition event")
        .expect("state stream");
        assert_eq!(next_update.state.state, "working");
        assert_eq!(hub.current("s1").unwrap().state, "working");
    }

    #[tokio::test]
    async fn agent_to_shell_transition_releases_state() {
        use ferryx_terminal::foreground::{AgentProcessEdge, Foreground, ProcessTransition};
        let hub = Arc::new(AgentStateHub::new(8));
        hub.publish_canonical(state("s1", "working"));
        let mut subscription = hub.subscribe("s1");
        let mut transition = ProcessTransition::default();
        assert_eq!(
            transition.observe(Some(Foreground::Agent {
                pid: 42,
                agent: "omo"
            })),
            Some(AgentProcessEdge::Observed)
        );
        if transition.observe(Some(Foreground::Shell)) == Some(AgentProcessEdge::Released) {
            hub.release_foreground("s1");
        }
        let update = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            subscription.receiver.recv(),
        )
        .await
        .expect("release event")
        .expect("state stream");
        assert_eq!(update.state.state, "idle");
        assert!(!update.is_snapshot);
        assert_eq!(hub.current("s1").unwrap().state, "idle");
        assert_eq!(
            transition.observe(Some(Foreground::Shell)),
            None,
            "one release per edge"
        );
    }

    #[test]
    fn released_state_is_distinguishable_from_an_agents_own_idle_report() {
        // Screen inference must stay disarmed after a process release: the exited agent's last
        // frame (spinner, "esc to interrupt" footer) is still on screen and would otherwise
        // re-promote the pane to working with no agent alive. An agent reporting idle between
        // turns is the opposite case and must keep its own ownership.
        let hub = Arc::new(AgentStateHub::new(8));
        hub.publish_canonical(state("s1", "working"));
        hub.release_foreground("s1");
        let released = hub.current("s1").expect("released state retained");
        assert_eq!(released.state, "idle");
        assert_eq!(released.origin, AgentStateOrigin::ProcessReleased);

        hub.publish_canonical(state("s2", "idle"));
        assert_eq!(hub.current("s2").unwrap().origin, AgentStateOrigin::Agent);

        hub.publish_canonical(state("s3", "working"));
        hub.release_manual("s3");
        assert_eq!(
            hub.current("s3").unwrap().origin,
            AgentStateOrigin::ManualReset
        );
    }

    #[tokio::test]
    async fn a_new_agent_process_re_arms_a_released_session() {
        // A release disarms screen inference; without a re-arm edge the next agent started in
        // that same pane would never show activity again.
        let hub = Arc::new(AgentStateHub::new(8));
        hub.publish_canonical(state("s1", "working"));
        hub.release_foreground("s1");
        let mut subscription = hub.subscribe("s1");

        hub.observe_foreground_agent("s1", Some("omo"), false);
        let update = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            subscription.receiver.recv(),
        )
        .await
        .expect("re-arm event")
        .expect("state stream");
        assert_eq!(update.state.origin, AgentStateOrigin::ProcessObserved);
        assert_eq!(
            update.state.state, "idle",
            "a process sighting carries no activity of its own"
        );

        // A session the agent itself owns must not be disturbed by a process sighting.
        hub.publish_canonical(state("s2", "working"));
        let mut owned = hub.subscribe("s2");
        hub.observe_foreground_agent("s2", Some("omo"), false);
        assert_eq!(hub.current("s2"), Some(state("s2", "working")));
        assert!(matches!(
            owned.receiver.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
    }

    #[test]
    fn a_report_that_names_no_conversation_keeps_the_one_the_same_agent_named() {
        let hub = Arc::new(AgentStateHub::new(8));
        hub.publish_canonical(AgentState {
            provider_session: Some(provider("asked-here")),
            ..state("s1", "working")
        });
        hub.publish_canonical(state("s1", "blocked"));
        let current = hub.current("s1").unwrap();
        assert_eq!(current.state, "blocked");
        assert_eq!(current.provider_session, Some(provider("asked-here")));

        // Another agent's report never takes it over.
        hub.publish_canonical(AgentState {
            agent: Some("claude".into()),
            ..state("s1", "working")
        });
        assert_eq!(hub.current("s1").unwrap().provider_session, None);

        // An id known only from the launch arguments stays marked as that.
        assert!(hub.publish_launch_argv(discovered("s2", "claude", "old"), None));
        hub.publish_canonical(AgentState {
            agent: Some("claude".into()),
            ..state("s2", "blocked")
        });
        assert_eq!(hub.launch_argv_session("s2"), Some(provider("old")));
    }

    #[test]
    fn a_different_agent_in_the_same_pane_replaces_the_identity() {
        // `claude` quit and `codex` started in the same pane: keeping the exited agent's name
        // (and its conversation id) made every consumer keep reporting and resuming `claude`.
        let hub = Arc::new(AgentStateHub::new(8));
        hub.publish_canonical(AgentState {
            agent: Some("claude".into()),
            provider_session: Some(provider("claude-conversation")),
            ..state("s1", "working")
        });
        hub.release_foreground("s1");
        hub.observe_foreground_agent("s1", Some("codex"), false);
        let current = hub.current("s1").unwrap();
        assert_eq!(current.agent.as_deref(), Some("codex"));
        assert_eq!(
            current.provider_session, None,
            "the old conversation is not codex's"
        );
        assert_eq!(current.origin, AgentStateOrigin::ProcessObserved);
        assert_eq!(current.state, "idle");

        // The same agent coming back keeps the retained identity and its conversation.
        hub.publish_canonical(AgentState {
            agent: Some("claude".into()),
            provider_session: Some(provider("kept")),
            ..state("s2", "working")
        });
        hub.release_foreground("s2");
        hub.observe_foreground_agent("s2", Some("claude"), false);
        let current = hub.current("s2").unwrap();
        assert_eq!(current.agent.as_deref(), Some("claude"));
        assert_eq!(current.provider_session, Some(provider("kept")));
    }

    #[test]
    fn a_direct_agent_switch_is_renamed_even_over_a_self_report() {
        // The observer saw one agent take over from another; the caller released the old one.
        let hub = Arc::new(AgentStateHub::new(8));
        hub.publish_canonical(AgentState {
            agent: Some("claude".into()),
            provider_session: Some(provider("old")),
            ..state("s1", "working")
        });
        hub.release_foreground("s1");
        hub.observe_foreground_agent("s1", Some("gjc"), true);
        assert_eq!(hub.current("s1").unwrap().agent.as_deref(), Some("gjc"));

        // A first sighting (no release) of a different program than the live self-report does not
        // fight the report: the report is the sighted process speaking.
        hub.publish_canonical(AgentState {
            agent: Some("claude".into()),
            ..state("s2", "working")
        });
        hub.observe_foreground_agent("s2", Some("gjc"), false);
        assert_eq!(hub.current("s2").unwrap().agent.as_deref(), Some("claude"));
        assert_eq!(hub.current("s2").unwrap().state, "working");
    }

    #[test]
    fn a_first_sighting_names_a_pane_that_never_reported() {
        let hub = Arc::new(AgentStateHub::new(8));
        hub.observe_foreground_agent("s1", Some("agent"), false);
        let current = hub.current("s1").unwrap();
        assert_eq!(current.agent.as_deref(), Some("cursor"));
        assert_eq!(current.origin, AgentStateOrigin::ProcessObserved);
        // No sighting, no state.
        hub.observe_foreground_agent("s2", None, false);
        assert_eq!(hub.current("s2"), None);
        // The omo/maho split is one family: a sighting never undoes the relabel.
        hub.publish_canonical(AgentState {
            agent: Some("maho".into()),
            origin: AgentStateOrigin::ProcessReleased,
            ..state("s3", "idle")
        });
        hub.observe_foreground_agent("s3", Some("omo"), false);
        assert_eq!(hub.current("s3").unwrap().agent.as_deref(), Some("maho"));
    }

    #[test]
    fn quiet_agent_with_no_output_and_live_process_is_not_released() {
        use ferryx_terminal::foreground::{AgentProcessEdge, Foreground, ProcessTransition};
        let hub = Arc::new(AgentStateHub::new(8));
        hub.publish_canonical(state("s1", "working"));
        let mut subscription = hub.subscribe("s1");
        let mut transition = ProcessTransition::default();
        for observation in [
            Some(Foreground::Agent {
                pid: 42,
                agent: "omo",
            }),
            None,
            Some(Foreground::Agent {
                pid: 42,
                agent: "omo",
            }),
        ] {
            if transition.observe(observation) == Some(AgentProcessEdge::Released) {
                hub.release_foreground("s1");
            }
        }
        assert_eq!(hub.current("s1"), Some(state("s1", "working")));
        assert!(matches!(
            subscription.receiver.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
    }

    fn summary(state: ProgramState) -> ProgramStatusSummary {
        ProgramStatusSummary {
            state,
            kind: Some(BlockedKind::Permission),
            app: Some("claude".into()),
            title: None,
            message: Some("Allow edit?".into()),
            progress: None,
        }
    }

    /// Publishes under a fresh revision, as the screen mirror numbers each change.
    fn protocol(
        hub: &AgentStateHub,
        session_id: &str,
        summary: Option<&ProgramStatusSummary>,
    ) -> bool {
        hub.publish_protocol(
            session_id,
            ferryx_terminal::program_status_ingest::next_revision(),
            summary,
        )
    }

    #[test]
    fn protocol_states_map_to_state_words_outcomes_and_kinds() {
        let hub = AgentStateHub::new(16);
        assert!(protocol(&hub, "p", Some(&summary(ProgramState::Working))));
        let working = hub.current("p").unwrap();
        assert_eq!(
            (working.state.as_str(), working.origin),
            ("working", AgentStateOrigin::Protocol)
        );
        assert_eq!(
            (working.detail, working.kind, working.outcome),
            (None, None, None)
        );
        assert_eq!(working.agent.as_deref(), Some("claude"));

        assert!(protocol(&hub, "p", Some(&summary(ProgramState::Blocked))));
        let blocked = hub.current("p").unwrap();
        assert_eq!(blocked.state, "blocked");
        assert_eq!(blocked.detail.as_deref(), Some("Allow edit?"));
        assert_eq!(blocked.kind, Some(AgentBlockedKind::Permission));

        assert!(protocol(&hub, "p", Some(&summary(ProgramState::Done))));
        let done = hub.current("p").unwrap();
        assert_eq!(
            (done.state.as_str(), done.outcome),
            ("idle", Some(AgentOutcome::Done))
        );
        assert_eq!((done.detail, done.kind), (None, None));

        assert!(protocol(&hub, "p", Some(&summary(ProgramState::Error))));
        assert_eq!(hub.current("p").unwrap().outcome, Some(AgentOutcome::Error));

        assert!(protocol(&hub, "p", Some(&summary(ProgramState::Idle))));
        let idle = hub.current("p").unwrap();
        assert_eq!((idle.state.as_str(), idle.outcome), ("idle", None));
        // An explicit idle report is the program's own: it keeps claiming the activity.
        assert_eq!(idle.origin, AgentStateOrigin::Protocol);
        // The same report again is not a new edge.
        assert!(!protocol(&hub, "p", Some(&summary(ProgramState::Idle))));
    }

    /// Finding 2: once no record is left the program claims nothing; the release must hand the
    /// session back to screen inference instead of keeping a `Protocol` claim forever.
    #[test]
    fn a_protocol_clear_releases_only_what_the_protocol_installed() {
        let hub = AgentStateHub::new(16);
        assert!(!protocol(&hub, "fresh", None), "nothing to release");
        assert!(hub.current("fresh").is_none());

        assert!(protocol(&hub, "p", Some(&summary(ProgramState::Working))));
        assert!(protocol(&hub, "p", None));
        let released = hub.current("p").unwrap();
        assert_eq!(released.state, "idle");
        assert!(!released.origin.claims_activity(), "{:?}", released.origin);
        assert!(!released.origin.is_provider_report());
        assert_eq!(released.agent.as_deref(), Some("claude"));
        assert_eq!(
            (released.detail, released.outcome, released.kind),
            (None, None, None)
        );
        assert!(
            !protocol(&hub, "p", None),
            "a second clear is not a new edge"
        );
        // A later report claims the session again.
        assert!(protocol(&hub, "p", Some(&summary(ProgramState::Working))));
        assert_eq!(hub.current("p").unwrap().origin, AgentStateOrigin::Protocol);

        hub.release_foreground("r");
        assert!(!protocol(&hub, "r", None));
        assert_eq!(
            hub.current("r").unwrap().origin,
            AgentStateOrigin::ProcessReleased
        );
    }

    #[test]
    fn a_protocol_release_keeps_the_provider_session_and_never_touches_an_agent_origin() {
        let hub = AgentStateHub::new(16);
        assert!(protocol(&hub, "p", Some(&summary(ProgramState::Blocked))));
        assert!(hub.publish_discovered(discovered("p", "claude", "id-1"), None));
        assert!(protocol(&hub, "p", None));
        assert_eq!(
            hub.current("p").unwrap().provider_session,
            Some(provider("id-1"))
        );

        // An extension report that took the session over is never released by the protocol.
        hub.publish_canonical(state("p", "working"));
        assert!(!protocol(&hub, "p", None));
        assert_eq!(hub.current("p"), Some(state("p", "working")));
    }

    /// Finding 3: an older revision arriving after a newer one is dropped, also across a
    /// release, and a removed session starts its ordering afresh.
    #[test]
    fn protocol_publications_older_than_the_newest_revision_are_dropped() {
        let hub = AgentStateHub::new(16);
        assert!(hub.publish_protocol("p", 10, Some(&summary(ProgramState::Working))));
        assert!(!hub.publish_protocol("p", 9, None), "stale clear");
        assert_eq!(hub.current("p").unwrap().state, "working");
        assert!(
            !hub.publish_protocol("p", 10, Some(&summary(ProgramState::Done))),
            "same revision"
        );
        assert!(hub.publish_protocol("p", 12, None));
        assert!(
            !hub.publish_protocol("p", 11, Some(&summary(ProgramState::Working))),
            "stale working"
        );
        assert!(!hub.current("p").unwrap().origin.claims_activity());

        // A replacement session under the same id is not held back by the old one's revisions.
        hub.remove("p");
        assert!(hub.publish_protocol("p", 13, Some(&summary(ProgramState::Working))));
        assert_eq!(hub.current("p").unwrap().state, "working");
    }

    #[test]
    fn a_protocol_report_never_overwrites_a_live_extension_report() {
        let hub = Arc::new(AgentStateHub::new(16));
        hub.publish_canonical(state("s1", "working"));
        let mut subscription = hub.subscribe("s1");
        assert!(!protocol(&hub, "s1", Some(&summary(ProgramState::Done))));
        assert!(!protocol(&hub, "s1", None));
        assert_eq!(hub.current("s1"), Some(state("s1", "working")));
        assert!(matches!(
            subscription.receiver.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
        // Once the extension's agent is released, the protocol may report again.
        hub.release_foreground("s1");
        assert!(protocol(&hub, "s1", Some(&summary(ProgramState::Working))));
        assert_eq!(
            hub.current("s1").unwrap().origin,
            AgentStateOrigin::Protocol
        );
        // And an extension report takes the session back.
        hub.publish_canonical(state("s1", "idle"));
        assert!(!protocol(&hub, "s1", Some(&summary(ProgramState::Working))));
    }

    #[test]
    fn a_discovered_identity_keeps_a_protocol_origin_and_outcome() {
        let hub = AgentStateHub::new(16);
        assert!(protocol(&hub, "p", Some(&summary(ProgramState::Done))));
        assert!(hub.publish_discovered(discovered("p", "claude", "id-1"), None));
        let current = hub.current("p").unwrap();
        assert_eq!(current.origin, AgentStateOrigin::Protocol);
        assert_eq!(current.outcome, Some(AgentOutcome::Done));
        assert_eq!(current.provider_session, Some(provider("id-1")));
    }

    #[test]
    fn legacy_snapshots_and_duplicates_never_replace_the_retained_state() {
        let hub = Arc::new(AgentStateHub::new(8));
        assert!(hub.publish_legacy(state("s1", "blocked"), false));
        hub.publish_canonical(state("s1", "working"));
        assert!(!hub.publish_legacy(state("s1", "blocked"), true));
        assert!(!hub.publish_legacy(state("s1", "working"), false));
        assert_eq!(hub.current("s1"), Some(state("s1", "working")));
    }

    #[test]
    fn predecessor_snapshot_does_not_overwrite_newer_predecessor_transition() {
        let hub = Arc::new(AgentStateHub::new(8));
        assert!(hub.publish_legacy(state("s1", "working"), false));
        assert!(!hub.publish_legacy(state("s1", "idle"), true));
        assert_eq!(hub.current("s1"), Some(state("s1", "working")));
    }

    #[tokio::test]
    async fn legacy_working_blocked_idle_edges_are_not_coalesced() {
        let hub = Arc::new(AgentStateHub::new(8));
        hub.publish_legacy(state("s1", "idle"), true);
        let mut subscription = hub.subscribe("s1");
        for value in ["working", "blocked", "idle"] {
            hub.publish_canonical(state("s1", value));
        }
        for expected in ["working", "blocked", "idle"] {
            let update = subscription.receiver.recv().await.unwrap();
            assert_eq!(update.state.state, expected);
            assert!(!update.is_snapshot);
        }
    }

    #[test]
    fn removing_session_clears_retained_snapshot() {
        let hub = Arc::new(AgentStateHub::new(8));
        hub.publish_canonical(state("s1", "working"));
        hub.remove("s1");
        assert!(hub.subscribe("s1").snapshot.is_none());
    }

    #[test]
    fn predecessor_first_frame_is_a_quiet_baseline_and_later_frames_are_live_edges() {
        let hub = Arc::new(AgentStateHub::new(8));
        let mut subscription = hub.subscribe("s1");
        hub.publish_legacy(state("s1", "idle"), false);
        assert!(subscription.receiver.try_recv().unwrap().is_snapshot);
        // A session the predecessor kept across an upgrade has no other producer: its agent's
        // next turns must reach this daemon's subscribers as live edges, or the session's
        // status freezes at the baseline until the pane is reopened.
        for value in ["working", "blocked", "idle"] {
            assert!(hub.publish_legacy(state("s1", value), false));
            let update = subscription.receiver.try_recv().unwrap();
            assert_eq!(update.state.state, value);
            assert!(!update.is_snapshot);
        }
        assert_eq!(hub.current("s1"), Some(state("s1", "idle")));
    }

    #[test]
    fn lag_resynchronization_discards_queued_states_older_than_snapshot() {
        let hub = Arc::new(AgentStateHub::new(2));
        let mut subscription = hub.subscribe("s1");
        for value in ["working", "blocked", "idle"] {
            hub.publish_canonical(state("s1", value));
        }
        assert!(matches!(
            subscription.receiver.try_recv(),
            Err(broadcast::error::TryRecvError::Lagged(_))
        ));
        // A lagged subscriber recovers from the retained state, which holds the newest value.
        assert_eq!(hub.current("s1"), Some(state("s1", "idle")));
        assert_eq!(subscription.resynchronize("s1"), Some(state("s1", "idle")));
        assert!(matches!(
            subscription.receiver.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
    }

    #[test]
    fn release_remote_clears_stuck_working_state_idempotently() {
        let hub = Arc::new(AgentStateHub::new(8));
        let mut subscription = hub.subscribe("ssh-1");
        hub.publish_canonical(state("ssh-1", "working"));
        let _ = subscription.receiver.try_recv().unwrap();

        hub.release_remote("ssh-1");
        let released = subscription.receiver.try_recv().unwrap();
        assert_eq!(released.state.state, "idle");
        assert_eq!(released.state.origin, AgentStateOrigin::ProcessReleased);
        assert_eq!(released.state.outcome, None);

        // Calling again when already released is a no-op and emits no duplicate frame.
        hub.release_remote("ssh-1");
        assert!(matches!(
            subscription.receiver.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
    }

    #[test]
    fn a_reported_last_action_travels_with_every_update_until_the_session_is_removed() {
        let hub = Arc::new(AgentStateHub::default());
        let mut subscription = hub.subscribe("pty-1");
        assert_eq!(subscription.snapshot_last_action, None);

        hub.publish_canonical_with_action(state("pty-1", "working"), Some("Edited auth.rs".into()));
        let first = subscription.receiver.try_recv().unwrap();
        assert_eq!(first.last_action.as_deref(), Some("Edited auth.rs"));

        // A later report without an action (or a blank one) keeps the newest named action.
        hub.publish_canonical_with_action(state("pty-1", "idle"), Some("  ".into()));
        assert_eq!(
            subscription
                .receiver
                .try_recv()
                .unwrap()
                .last_action
                .as_deref(),
            Some("Edited auth.rs")
        );
        hub.release_manual("pty-1");
        assert_eq!(
            subscription
                .receiver
                .try_recv()
                .unwrap()
                .last_action
                .as_deref(),
            Some("Edited auth.rs")
        );

        // A new attach reads the action with its snapshot; other sessions have none.
        assert_eq!(
            hub.subscribe("pty-1").snapshot_last_action.as_deref(),
            Some("Edited auth.rs")
        );
        assert_eq!(hub.last_action("pty-2"), None);

        hub.note_last_action("pty-1", Some("Ran cargo test".into()));
        assert_eq!(hub.last_action("pty-1").as_deref(), Some("Ran cargo test"));
        hub.remove("pty-1");
        assert_eq!(hub.last_action("pty-1"), None);
    }

    #[test]
    fn a_discovered_identity_never_undoes_a_manual_reset() {
        let hub = AgentStateHub::new(8);
        hub.publish_canonical(state("s1", "working"));
        hub.release_manual("s1");
        assert!(hub.publish_discovered(discovered("s1", "omo", "id-1"), None));
        let current = hub.current("s1").unwrap();
        assert_eq!(current.provider_session, Some(provider("id-1")));
        assert_eq!(current.origin, AgentStateOrigin::ManualReset);
        assert_eq!(current.state, "idle");
    }

    /// Writes one NDJSON trace for `specs/AgentStateTrace.tla` into `$FERRYX_TRACE_OUT_DIR`.
    fn write_trace(name: &str, lines: &[String]) {
        let dir = std::env::var_os("FERRYX_TRACE_OUT_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::env::temp_dir().join("ferryx-t5-traces"));
        std::fs::create_dir_all(&dir).expect("create trace output dir");
        let mut content = lines.join("\n");
        content.push('\n');
        std::fs::write(dir.join(name), content).expect("write ndjson trace");
    }

    #[test]
    fn a_remote_release_re_releases_a_predecessors_differently_spelled_release() {
        let hub = Arc::new(AgentStateHub::new(8));
        hub.publish_legacy(
            AgentState {
                origin: AgentStateOrigin::ProcessReleased,
                ..state("s1", "IDLE")
            },
            false,
        );
        let mut subscription = hub.subscribe("s1");
        hub.release_remote("s1");
        let update = subscription
            .receiver
            .try_recv()
            .expect("a re-release broadcast");
        assert_eq!(update.state.state, "idle");
        assert_eq!(update.state.origin, AgentStateOrigin::ProcessReleased);
        hub.release_remote("s1");
        assert!(matches!(
            subscription.receiver.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
    }

    /// Drives every producer through the hub's real publication methods. The records are the
    /// decisions the hub itself made (input, effect, resulting state), so TLC checks the daemon,
    /// not a copy of its rules, against the model.
    #[test]
    fn trace_export_agent_state_hub() {
        const ID: &str = "trace";
        fn step(hub: &AgentStateHub, lines: &mut Vec<String>) {
            let records = hub.take_trace_records(lines.len() as u64 + 1);
            assert_eq!(records.len(), 1, "one kernel decision per publication");
            lines.extend(records);
        }
        fn discover(hub: &AgentStateHub, agent: &str, provider_id: &str, own_baseline: bool) {
            let baseline = hub
                .current(ID)
                .and_then(|state| state.provider_session)
                .filter(|_| own_baseline);
            hub.publish_discovered(discovered(ID, agent, provider_id), baseline.as_ref());
        }

        let hub = AgentStateHub::new(64);
        let mut lines = Vec::new();
        let claude = AgentState {
            agent: Some("claude".into()),
            ..state(ID, "working")
        };
        hub.publish_legacy(claude.clone(), true);
        step(&hub, &mut lines);
        hub.publish_legacy(claude.clone(), true);
        step(&hub, &mut lines);
        let protocol_over_agent = lines.len();
        protocol(&hub, ID, Some(&summary(ProgramState::Working)));
        step(&hub, &mut lines);
        hub.observe_foreground_agent(ID, Some("claude"), false);
        step(&hub, &mut lines);
        discover(&hub, "claude", "id-1", false);
        step(&hub, &mut lines);
        hub.release_foreground(ID);
        step(&hub, &mut lines);
        hub.release_remote(ID);
        step(&hub, &mut lines);
        hub.observe_foreground_agent(ID, Some("claude"), false);
        step(&hub, &mut lines);
        protocol(&hub, ID, Some(&summary(ProgramState::Blocked)));
        step(&hub, &mut lines);
        protocol(&hub, ID, Some(&summary(ProgramState::Done)));
        step(&hub, &mut lines);
        discover(&hub, "claude", "id-1", true);
        step(&hub, &mut lines);
        protocol(&hub, ID, None);
        step(&hub, &mut lines);
        let manual_reset = lines.len();
        hub.release_manual(ID);
        step(&hub, &mut lines);
        discover(&hub, "claude", "id-1", true);
        step(&hub, &mut lines);
        hub.observe_foreground_agent(ID, Some("codex"), false);
        step(&hub, &mut lines);
        hub.publish_canonical(AgentState {
            agent: Some("codex".into()),
            ..state(ID, "working")
        });
        step(&hub, &mut lines);
        hub.release_remote(ID);
        step(&hub, &mut lines);
        discover(&hub, "codex", "id-2", false);
        step(&hub, &mut lines);

        let current = hub.current(ID).unwrap();
        assert_eq!(current.origin, AgentStateOrigin::ProcessDiscovered);
        assert_eq!(current.provider_session, Some(provider("id-2")));
        for (index, expected) in [
            (0, "baseline"),
            (1, "ignore"),
            (protocol_over_agent, "ignore"),
            (manual_reset, "replace"),
        ] {
            assert!(
                lines[index].contains(&format!("\"effect\":\"{expected}\"")),
                "{}",
                lines[index]
            );
        }
        write_trace("agent_state.hub.ndjson", &lines);

        let rewrite = |index: usize, effect: AgentStateEffect, after: Option<AgentActivity>| {
            let mut value: serde_json::Value = serde_json::from_str(&lines[index]).unwrap();
            let record = ferryx_core::protocol_kernels::agent_state_trace_record(
                0,
                AgentStateInput::Report,
                None,
                &effect,
                after.as_ref(),
            );
            let replacement: serde_json::Value = serde_json::from_str(&record).unwrap();
            for field in ["effect", "present", "origin", "word", "outcome", "kind"] {
                value[field] = replacement[field].clone();
            }
            let mut negative = lines.clone();
            negative[index] = value.to_string();
            assert_ne!(negative, lines);
            negative
        };
        // Negative: the OSC 7501 report is recorded as replacing the live extension report.
        let protocol_working = AgentState {
            origin: AgentStateOrigin::Protocol,
            ..state(ID, "working")
        }
        .activity();
        write_trace(
            "agent_state.hub.negative.ndjson",
            &rewrite(
                protocol_over_agent,
                AgentStateEffect::Replace(protocol_working.clone()),
                Some(protocol_working),
            ),
        );
        // Negative: the manual reset is recorded as ignored.
        let before: serde_json::Value = serde_json::from_str(&lines[manual_reset - 1]).unwrap();
        let kept = AgentActivity {
            word: before["word"].as_str().unwrap().to_string(),
            origin: AgentStateOrigin::ProcessObserved,
            outcome: None,
            kind: None,
        };
        assert_eq!(before["origin"], "ProcessObserved");
        write_trace(
            "agent_state.hub.negative_manual_reset.ndjson",
            &rewrite(manual_reset, AgentStateEffect::Ignore, Some(kept)),
        );
    }
}
