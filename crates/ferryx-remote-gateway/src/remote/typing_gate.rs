//! The typing gate: the one place that decides whether text may be typed into a pane now.
//!
//! Every path that types into a pane - a person's chat send, the send queue's drain and its
//! "Send now", a spawn's launch prompt, parent notices and hub `Send`/`Deliver`, inbox mail and
//! scheduled sends - reaches the pane through the per-pane input queue, and the queue asks
//! [`admit`] under the pane's step, right before the first byte. [`admit`] judges the pane with
//! the shared [`pane_verdict`] (who holds it, whether its agent finished starting, whether a
//! prompt is open, whether it is idle), reads the screen for an open prompt, and judges again
//! after that read, so a prompt or a turn that started during it is still seen.

use super::*;

use crate::agent_control::delivery::{
    pane_verdict, GateRefusal, PaneOccupant, PaneVerdict, TypingMode,
};
use crate::daemon::protocol::AgentStateOrigin;
use ferryx_agent_control::delivery::Rederived;
use ferryx_terminal::session_lifecycle::SessionProcessState;

/// Who holds `session_id` now, as this daemon knows it. `named_registry` is the agent a caller
/// names for a pane whose agent this host cannot see in its process table (an agent run over
/// SSH from the pane); it stands for the agent unless the daemon saw an agent leave the pane.
pub fn occupant(
    state: &RemoteGatewayState,
    session_id: &str,
    named_registry: Option<&str>,
) -> PaneOccupant {
    let Some(services) = state.machine_services.as_ref() else {
        return PaneOccupant::Unverified;
    };
    if ferryx_agent_control::resume_hold::is_held(session_id) {
        return PaneOccupant::Resuming;
    }
    if state.terminal_service.remote().contains(session_id)
        || state
            .terminal_service
            .paired()
            .descriptor(session_id)
            .is_some()
    {
        return PaneOccupant::Unverified;
    }
    let sessions = &services.sessions;
    // A pane the writer serves but this daemon's session table does not hold (another backend
    // serves it) has no process this host can judge: what its agent states say still counts,
    // and without them only its readings decide.
    let held = sessions.session_is_held(session_id);
    if held && !sessions.session_is_live(session_id) {
        return PaneOccupant::Exited;
    }
    let stopped = matches!(
        state.terminal_service.process_state(session_id),
        Some(SessionProcessState::Suspended | SessionProcessState::Hibernated)
    ) || state
        .terminal_service
        .get_session(session_id)
        .is_some_and(|session| session.process_stopped());
    if stopped {
        return PaneOccupant::Suspended;
    }
    match sessions.session_agent_type(session_id) {
        Some(registry) => PaneOccupant::Agent {
            registry,
            reported: sessions
                .agent_state_hub()
                .current(session_id)
                .is_some_and(|current| current.origin == AgentStateOrigin::Agent),
        },
        None => match named_registry
            .map(str::trim)
            .filter(|id| !id.is_empty() && !id.eq_ignore_ascii_case("shell"))
        {
            // The caller vouches for the agent, as chat always let it; the pane still has to
            // have been read, and a pane the daemon saw its agent leave is a shell.
            Some(named) if !sessions.session_agent_released(session_id) => PaneOccupant::Named {
                registry: named.to_string(),
            },
            _ if !held && !sessions.session_agent_released(session_id) => PaneOccupant::Unverified,
            _ => PaneOccupant::Shell,
        },
    }
}

/// The pane verdict of `session_id`.
pub fn verdict(
    state: &RemoteGatewayState,
    session_id: &str,
    named_registry: Option<&str>,
) -> PaneVerdict {
    pane_verdict(
        &state.agent_events,
        session_id,
        &occupant(state, session_id, named_registry),
    )
}

/// Whether the pane holds an open prompt, working or idle alike: the screen detector the chat
/// uses. The pane verdict already refuses a prompt the observer reported; this is the screen
/// read for the prompts it cannot report (a permission menu shown while the agent says it is
/// working, a question with no card).
pub async fn prompt_open(
    state: &Arc<RemoteGatewayState>,
    target: &reference_types::ReferenceTargetRef,
    registry_id: Option<&str>,
) -> reference_input::ReferencePromptProbe {
    reference_chat_blocked_prompt(state, target, registry_id).await
}

/// Asked under the pane's input step, right before the first byte: whether a send in `mode` may
/// be typed into the pane now. Anything but [`ReferencePromptProbe::Clear`] types nothing.
///
/// [`ReferencePromptProbe::Clear`]: reference_input::ReferencePromptProbe::Clear
pub async fn admit(
    state: &Arc<RemoteGatewayState>,
    target: &reference_types::ReferenceTargetRef,
    session_id: &str,
    named_registry: Option<&str>,
    mode: TypingMode,
) -> reference_input::ReferencePromptProbe {
    let judged = verdict(state, session_id, named_registry);
    if let Some(refusal) = judged.refusal(mode) {
        // Waiting text held on a pane that reads busy is re-derived from the pane's own evidence
        // after a bound, in this one place: no hold outlives the reading a pane never published.
        if mode != TypingMode::WhenIdle || refusal != GateRefusal::Busy {
            return refused(&refusal);
        }
        let registry = match &judged {
            PaneVerdict::Agent { registry, .. } => registry.clone(),
            _ => None,
        }
        .or_else(|| named_registry.map(str::to_string));
        match turns::rederive_busy(state, session_id, registry.as_deref()).await {
            Rederived::Held => return refused(&refusal),
            Rederived::Unreadable => return refused(&GateRefusal::Unrecognized),
            Rederived::Ready => {}
        }
        if let Some(refusal) = verdict(state, session_id, named_registry).refusal(mode) {
            return refused(&refusal);
        }
    }
    let registry = match &judged {
        PaneVerdict::Agent { registry, .. } => registry.clone(),
        _ => None,
    }
    .or_else(|| named_registry.map(str::to_string));
    let seen = prompt_open(state, target, registry.as_deref()).await;
    if !matches!(seen, reference_input::ReferencePromptProbe::Clear) {
        return seen;
    }
    // The screen read awaited: a reading or an input that arrived during it still counts.
    recheck(state, session_id, named_registry, mode)
}

/// The pane verdict again, without a screen read: for a caller that awaited something else (a
/// record write) after [`admit`] and before the first byte.
pub fn recheck(
    state: &RemoteGatewayState,
    session_id: &str,
    named_registry: Option<&str>,
    mode: TypingMode,
) -> reference_input::ReferencePromptProbe {
    match verdict(state, session_id, named_registry).refusal(mode) {
        Some(refusal) => refused(&refusal),
        None => reference_input::ReferencePromptProbe::Clear,
    }
}

/// Waits up to `deadline` for the pane verdict to admit a send in `mode`. It subscribes before it
/// judges, so a reading published in between is never missed, and it also wakes when the pane's
/// newest input passes the observer's settle horizon. On timeout, the last refusal.
pub async fn wait_admissible(
    state: &RemoteGatewayState,
    session_id: &str,
    named_registry: Option<&str>,
    mode: TypingMode,
    deadline: std::time::Duration,
) -> Result<(), GateRefusal> {
    use crate::agent_control::delivery::input_settle_horizon;
    let bus = &state.agent_events;
    let mut readings = bus.subscribe();
    let until = tokio::time::Instant::now() + deadline;
    loop {
        let refusal = match verdict(state, session_id, named_registry).refusal(mode) {
            None => return Ok(()),
            // A gone pane never comes back.
            Some(GateRefusal::Exited) => return Err(GateRefusal::Exited),
            Some(refusal) => refusal,
        };
        let now = tokio::time::Instant::now();
        if now >= until {
            return Err(refusal);
        }
        // A starting pane may turn admissible with no new reading: its screen goes quiet, or the
        // daemon resumes it. Look again after the quiet time.
        let recheck = matches!(refusal, GateRefusal::Booting)
            .then(|| now + ferryx_agent_control::delivery::UNVERIFIED_BOOT_QUIET);
        let wake = bus
            .input_settles_at(session_id, input_settle_horizon())
            .filter(|at| *at > now)
            .into_iter()
            .chain(recheck)
            .fold(until, std::cmp::min);
        if let Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) =
            tokio::time::timeout_at(wake, readings.recv()).await
        {
            return Err(refusal);
        }
    }
}

/// Refuses a send to a pane that has no agent to read it (a plain shell, or a pane that is gone)
/// before anything is queued or typed. Waiting states are left to the typing gate.
pub fn refuse_no_agent(
    state: &RemoteGatewayState,
    session_id: &str,
    named_registry: Option<&str>,
) -> Result<(), ScopeError> {
    if named_registry.is_some_and(|id| id.trim().eq_ignore_ascii_case("shell")) {
        return Err(GateRefusal::Shell.scope_error());
    }
    match verdict(state, session_id, named_registry).refusal(TypingMode::Explicit) {
        Some(refusal @ (GateRefusal::Shell | GateRefusal::Exited)) => Err(refusal.scope_error()),
        _ => Ok(()),
    }
}

fn refused(refusal: &GateRefusal) -> reference_input::ReferencePromptProbe {
    reference_input::ReferencePromptProbe::Refused(refusal.scope_error())
}

/// Keeps the bus's record of which panes hold an agent current, from the daemon's agent states
/// and pane exits: an agent that takes a pane starts booting, and one that leaves it (or whose
/// pane ends) takes its conversation with it.
pub fn spawn_presence_feed(state: &Arc<RemoteGatewayState>) {
    let Some(services) = state.machine_services.clone() else {
        return;
    };
    let mut updates = services.sessions.agent_state_hub().subscribe_all();
    let mut exits = state.terminal_service.subscribe_exits();
    let bus = Arc::clone(&state.agent_events);
    ferryx_foundation::task::spawn(async move {
        loop {
            tokio::select! {
                update = updates.recv() => match update {
                    Ok(update) => {
                        let session_id = update.state.session_id;
                        let present = services.sessions.session_agent_type(&session_id).is_some();
                        bus.note_agent(
                            &session_id,
                            present,
                            update.state.origin == AgentStateOrigin::Agent,
                        );
                    }
                    // A missed update is corrected by the next verdict of that pane, which reads
                    // the daemon's facts itself.
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                },
                exit = exits.recv() => match exit {
                    Ok(session_id) => bus.agent_left(&session_id),
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                },
            }
        }
    });
}
