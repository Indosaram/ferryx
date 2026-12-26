//! Daemon side of the agent-neutral control surface (`crate::agent_control`).
//!
//! A child of `remote::server` on purpose: every operation reuses the reference-chat machinery
//! that already serves the phone client — the reconstructed screen, the per-agent prompt
//! detectors, the screen-validated answer and the ordered per-target input queue — so a
//! supervisor and a person on the phone share ONE queue per pane and cannot interleave keys.
//!
//! The caller is the machine owner: the request arrives on the daemon's owner-only control
//! socket, so there is no device token to re-check between writes. Nothing here launches,
//! signals or kills a process; Stop is the provider's interrupt key.

use super::*;

use crate::agent_control::events::{self, WaitHit};
use crate::agent_control::policy::{self, authorize_agent_control, AuditRecord};
use crate::agent_control::{
    derive_status, AgentControlOp, AgentControlState, AgentStateSource, AgentTier, ProviderReport,
};
use crate::scoped_contracts::{Epoch, ScopeError, ScopeErrorCode, TargetRef};
use futures_util::stream::{self, StreamExt as _};

/// Record that a person typed into `session_id` through the daemon input path.
pub(crate) fn note_human_keystrokes(session_id: &str) {
    let clock = reference_input::SystemReferenceClock;
    let now = clock.now_ms();
    reference_chat_runtime()
        .input
        .note_raw_input(session_id, now);
    crate::hub_runtime::note_lane_keystrokes(session_id, now);
}

/// [`note_human_keystrokes`] with the bytes the person typed, so the pane's draft tracker sees
/// them: a held draft holds supervisor and queued input until Enter or a clear.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn note_human_keystrokes_bytes(session_id: &str, bytes: &[u8]) {
    reference_chat_runtime()
        .input
        .observe_human_input(session_id, bytes);
    note_human_keystrokes(session_id);
}

/// Raw keys or a paste chunk are about to reach `session_id` outside the per-pane input queue
/// (a terminal keystroke, a paste, a mirrored or phone terminal). Every raw write path calls
/// this right before its bytes go out, so no supervisor delivery attributes the turn they
/// start to itself, however long ago other panes were typed into.
pub(crate) fn note_raw_write(bus: &events::AgentEventBus, session_id: &str) {
    bus.note_input(session_id, None);
}

/// Mark `session_id`'s current attention episode read in this daemon's read store and publish
/// the flip. SSH panes are observed by this daemon's own `agent_events` bus, so acknowledging
/// them here keeps `read` in sync. Paired panes also retain a safe local watermark when their
/// owner cannot accept episode-bound acknowledgments.
pub(crate) fn acknowledge_read(state: &RemoteGatewayState, session_id: &str) -> bool {
    acknowledge_read_episode(state, session_id, None)
}

pub(crate) fn acknowledge_read_episode(
    state: &RemoteGatewayState,
    session_id: &str,
    expected_episode: Option<&str>,
) -> bool {
    state
        .agent_events
        .acknowledge_episode_matched(session_id, expected_episode)
        .1
}

/// Resolves a daemon session id (paired proxy, qualified ref, or local id) to the canonical
/// `SessionRef` string keyed by [`PushActor`](crate::remote::push_actor::PushActor).
pub(crate) fn canonical_ack_session_ref(state: &RemoteGatewayState, session_id: &str) -> String {
    if let Some(desc) = state.terminal_service.paired().descriptor(session_id) {
        return ferryx_hub_proto::supervisor::panel_contract::SessionRef::new(
            &desc.host_id,
            &desc.target.session_id,
        )
        .to_string();
    }
    if ferryx_hub_proto::supervisor::panel_contract::SessionRef::parse(session_id).is_ok() {
        return session_id.to_string();
    }
    let local_host_id = crate::remote::reference_chat::files::reference_host_id();
    ferryx_hub_proto::supervisor::panel_contract::SessionRef::new(&local_host_id, session_id)
        .to_string()
}

/// Episode-bound acknowledgments never fall back to the unguarded terminal-control wire.
/// Returns `Ok(true)` when the acknowledgment matched (or was unconditional) and `Ok(false)`
/// when `expected_episode` was stale.
pub(crate) async fn acknowledge_outcome_episode(
    state: &RemoteGatewayState,
    session_id: &str,
    expected_episode: Option<&str>,
) -> Result<bool, crate::remote::backend::OutcomeAckError> {
    use crate::remote::backend::OutcomeAckError;
    let matched = acknowledge_read_episode(state, session_id, expected_episode);
    if let Some(episode) = expected_episode {
        if crate::terminal::paired_runtime::Runtime::owns(session_id) {
            // If this daemon already observed a different episode locally, the expected episode is stale.
            if !matched && state.agent_events.episode_id(session_id).is_some() {
                return Ok(false);
            }
            let mut forwarded_read = false;
            if let (Some(hosts), Some(descriptor)) = (
                state.paired_hosts(),
                state.terminal_service.paired().descriptor(session_id),
            ) {
                let operation = AgentControlOp::Acknowledge {
                    session_id: descriptor.target.session_id,
                    expected_episode: Some(episode.to_owned()),
                };
                // MachineClient checks the episode capability before POST. An old or unavailable
                // owner keeps its own unread episode; only this daemon's watermark is recorded.
                match tokio::time::timeout(
                    std::time::Duration::from_secs(2),
                    forward_once(&hosts, &descriptor.host_id, operation, None),
                )
                .await
                {
                    Ok(Ok(reply)) => {
                        forwarded_read = reply
                            .pointer("/session/read")
                            .and_then(serde_json::Value::as_bool)
                            == Some(true);
                    }
                    Ok(Err(error)) => {
                        tracing::debug!(code = %error.code, "paired episode ack not forwarded")
                    }
                    Err(_) => tracing::debug!("paired episode ack timed out"),
                }
            }
            return Ok(matched || forwarded_read);
        }
        if !matched {
            return Ok(false);
        }
        // The unguarded SSH mirror wire must not erase a newer remote outcome.
        // Its read watermark is authoritative on this observing daemon.
        if state.terminal_service.remote().contains(session_id) {
            return Ok(true);
        }
    }
    match state
        .session_backend
        .acknowledge_agent_outcome(session_id)
        .await
    {
        Ok(()) | Err(OutcomeAckError::NoMirror) => Ok(matched),
        Err(OutcomeAckError::Unsupported) if expected_episode.is_some() => Ok(matched),
        Err(error) => Err(error),
    }
}

/// How long an SSH provider-reported `working` state may remain completely silent (no state
/// change and no screen output) before this daemon treats it as a stuck remote report (e.g., an
/// agent that exited on a remote host without emitting an `idle` hook) and releases it.
const REMOTE_WORKING_STALE_MS: i64 = 30 * 60 * 1000;

fn is_stale_remote_working(
    is_remote_ssh: bool,
    state: AgentControlState,
    source: AgentStateSource,
    state_since_ms: Option<i64>,
    screen_changed_at_ms: Option<i64>,
    now_ms: i64,
) -> bool {
    if !is_remote_ssh || state != AgentControlState::Working || source != AgentStateSource::Provider
    {
        return false;
    }
    let Some(latest_activity_ms) = [state_since_ms, screen_changed_at_ms]
        .into_iter()
        .flatten()
        .max()
    else {
        return false;
    };
    now_ms.saturating_sub(latest_activity_ms) >= REMOTE_WORKING_STALE_MS
}

fn refuse_if_human_typing(session_id: &str) -> Result<(), ScopeError> {
    refuse_if_human_typing_at(
        &reference_chat_runtime().input,
        session_id,
        reference_input::SystemReferenceClock.now_ms(),
    )
}

fn refuse_if_human_typing_at(
    input: &reference_input::ReferenceInputQueue,
    session_id: &str,
    now: u64,
) -> Result<(), ScopeError> {
    if let Err(code) = input.check_human_draft_before_write(session_id) {
        let mut error = reference_chat_scope(
            ScopeErrorCode::ControlConflict,
            "a person has a draft in this pane; supervisor input is refused",
        );
        error.details = serde_json::json!({ "refusalCode": code.wire_code() });
        return Err(error);
    }
    let Some(typed_at) = input.last_raw_input_ms(session_id) else {
        return Ok(());
    };
    if now.saturating_sub(typed_at) < policy::HUMAN_TYPING_WINDOW_MS {
        return Err(reference_chat_scope(
            ScopeErrorCode::ControlConflict,
            "a person typed in this pane; supervisor input is refused",
        ));
    }
    Ok(())
}

type AsyncAuthorizer = Arc<dyn reference_input::ReferenceAuthorizer>;

tokio::task_local! {
    /// Carries an async authorizer through `delivery::deliver` (which forwards a sync
    /// callback slot into `send_text`) without blocking Tokio workers.
    static DELIVER_ASYNC_AUTHORIZE: AsyncAuthorizer;
}

fn wrap_sync_authorize(
    authorize: Option<Arc<dyn Fn() -> Result<(), ScopeError> + Send + Sync>>,
) -> Option<AsyncAuthorizer> {
    authorize
        .map(|check| Arc::new(move || -> Result<(), ScopeError> { check() }) as AsyncAuthorizer)
}

fn mutation_authorize(session_id: String, extra: Option<AsyncAuthorizer>) -> AsyncAuthorizer {
    Arc::new(reference_input::AsyncReferenceAuthorizer(move || {
        let session_id = session_id.clone();
        let extra = extra.clone();
        async move {
            if let Some(extra) = extra {
                extra.authorize().await?;
            } else {
                // The owner socket has no device token. The uid check on connect is the authorization.
                owner_authorized().authorize().await?;
            }
            refuse_if_human_typing(&session_id)
        }
    }))
}

/// How many sessions a list reconstructs at once.
const LIST_CONCURRENCY: usize = 8;

fn owner_authorized() -> AsyncAuthorizer {
    Arc::new(|| -> Result<(), ScopeError> { Ok(()) })
}

fn control_target(
    state: &RemoteGatewayState,
    session_id: &str,
) -> reference_types::ReferenceTargetRef {
    reference_types::ReferenceTargetRef::without_provider_session(TargetRef {
        host_id: reference_files::reference_host_id(),
        owner_id: state.reference_owner_id.clone(),
        epoch: Epoch(
            state
                .daemon_epoch
                .load(std::sync::atomic::Ordering::Acquire),
        ),
        backend_session_id: session_id.to_string(),
    })
}

fn provider_report(state: &RemoteGatewayState, session_id: &str) -> Option<ProviderReport> {
    state
        .machine_services
        .as_ref()?
        .sessions
        .agent_control_report(session_id)
}

/// The wire error a refusal travels as on the daemon socket.
pub(crate) fn error_response(error: ScopeError) -> crate::daemon::protocol::DaemonResponse {
    let code = control_wire_code(&error).to_string();
    crate::daemon::protocol::DaemonResponse::Error {
        message: error.message,
        code: Some(code),
        details: None,
    }
}

/// The wire code a refusal travels as: its scope code, or the agent-control code a refusal
/// names in its details (`SPAWN_LIMIT`).
pub(crate) fn control_wire_code(error: &ScopeError) -> &'static str {
    error
        .details
        .get("code")
        .and_then(serde_json::Value::as_str)
        .and_then(detail_wire_code)
        .unwrap_or_else(|| reference_chat_wire_code(error.code))
}

/// The agent-control codes a refusal may name in its details, beyond its scope code.
fn detail_wire_code(code: &str) -> Option<&'static str> {
    [
        ferryx_agent_control_proto::SPAWN_LIMIT_CODE,
        ferryx_agent_control_proto::AGENT_NOT_INSTALLED_CODE,
        "DAEMON_DRAINING",
        "DAEMON_RETIRING",
        "HANDOVER_BUSY",
        "SPAWN_FAILED",
        "MACHINE_SERVICE_UNAVAILABLE",
    ]
    .into_iter()
    .find(|known| *known == code)
}

/// A refusal with its scope code and the agent-control code it travels as.
fn coded(code: ScopeErrorCode, wire: &str, message: impl Into<String>) -> ScopeError {
    let mut error = reference_chat_scope(code, message);
    if detail_wire_code(wire).is_some() {
        error.details = serde_json::json!({ "code": wire });
    }
    error
}

/// One session's status, and the screen it was read from.
struct Observed {
    entry: serde_json::Value,
    screen: Option<reference_types::ReferenceScreenSnapshot>,
    /// Beside the entry because a read records it in the journal; `entry["pending"]` only borrows.
    pending: Option<reference_types::ReferencePrompt>,
}

/// One session's status without its last assistant line. Every mutation path (send, answer,
/// prompt reads) uses this: it never opens the history store.
async fn observe(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
) -> Result<Observed, ScopeError> {
    observe_entry(state, session_id, false).await
}

/// One session's status with `lastAssistantLine`, for the List and Read ops only.
async fn observe_with_line(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
) -> Result<Observed, ScopeError> {
    observe_entry(state, session_id, true).await
}

async fn observe_entry(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
    with_last_line: bool,
) -> Result<Observed, ScopeError> {
    // One state reading of a session at a time: a stalled older read must not take a newer stamp.
    let observing = state
        .agent_events
        .observation_lock(session_id)
        .lock_owned()
        .await;
    let details = state
        .session_backend
        .describe_session(session_id)
        .await
        .map_err(|message| reference_chat_scope(ScopeErrorCode::NotFound, message))?;
    let target = control_target(state, session_id);
    // List and Read only poll; every mutation path observes without the line and must see the
    // pane as it is now.
    let screen = if with_last_line {
        reference_chat_poll_screen(state, &target).await
    } else {
        reference_chat_snapshot_screen(state, &target).await
    }
    .ok();
    let provider = provider_report(state, session_id);
    let detection = screen.as_ref().and_then(|snapshot| {
        let input = crate::agent_detect::ScreenInput {
            rows: snapshot.text.lines().map(str::to_string).collect(),
            title: snapshot.title.clone(),
        };
        crate::agent_detect::default_engine().detect(&input, None)
    });
    let screen_working = detection
        .as_ref()
        .is_some_and(|found| found.state == crate::agent_detect::AgentActivity::Working);
    let agent = crate::agent_detect::resolve_agent_identity(
        provider.as_ref().and_then(|report| report.agent.as_deref()),
        detection.as_ref().map(|found| found.manifest_id.as_str()),
    );
    let readable = screen
        .as_ref()
        .is_some_and(|snapshot| snapshot.is_answerable());
    let pending = match (&agent, &screen) {
        (Some(agent), Some(snapshot))
            if readable && reference_prompts::ReferencePromptFamily::of_agent(agent).is_some() =>
        {
            let identity = reference_chat_identity(state, &target, Some(agent)).await;
            let session = reference_chat_prompt_session(state, &identity).await;
            let detected = reference_prompts::detect_reference_prompt_in_session(
                agent,
                &snapshot.text,
                &session.borrow(),
            );
            // Two occurrences that both claim this pane, card and revision cannot be told apart, so
            // the read fails typed here rather than recording or settling either durable row.
            reference_prompts::reference_prompt_occurrence_after_restart(
                state,
                session_id,
                detected,
                &snapshot.revision,
            )
            .await?
        }
        _ => None,
    };
    let provider_outcome = provider.as_ref().and_then(|report| report.outcome);
    let mut status = derive_status(
        provider.as_ref(),
        detection.as_ref().map(|found| found.state),
        pending.is_some(),
    );
    // The observer's quiet timer is the only thing that can call a quiet screen idle. When it
    // has already judged this exact screen, read and list report the same state events did.
    if status.state == AgentControlState::Unknown && pending.is_none() {
        let revision = screen.as_ref().map(|snapshot| snapshot.revision.as_str());
        if let Some(seen) = state.agent_events.latest(session_id) {
            if revision.is_some() && seen.screen_revision.as_deref() == revision {
                status.state = seen.state;
                status.source = seen.state_source;
            }
        }
    }
    // The bus's timestamps belong to its own latest reading; they only describe this entry's
    // state and screen while that reading still matches them.
    // `stamps` is the latest reading, or the persisted stamps of a previous run before this
    // run's first reading, so a restarted daemon still reports the real times.
    let seen = state.agent_events.stamps(session_id);
    let mut state_since = seen
        .as_ref()
        .filter(|seen| seen.state == status.state)
        .and_then(|seen| seen.state_since_ms);
    let screen_revision = screen.as_ref().map(|snapshot| snapshot.revision.clone());
    let screen_changed_at = seen
        .as_ref()
        .filter(|seen| seen.screen_revision == screen_revision)
        .and_then(|seen| seen.screen_changed_at_ms);
    let now_ms = observed_at_ms();
    let is_remote_ssh = state.terminal_service.remote().contains(session_id);
    if is_stale_remote_working(
        is_remote_ssh,
        status.state,
        status.source,
        state_since,
        screen_changed_at,
        now_ms,
    ) {
        if let Some(services) = &state.machine_services {
            services
                .sessions
                .agent_state_hub()
                .release_remote(session_id);
        }
        status = derive_status(None, detection.map(|found| found.state), pending.is_some());
        state_since = seen
            .as_ref()
            .filter(|seen| seen.state == status.state)
            .and_then(|seen| seen.state_since_ms);
    }
    let failed = state
        .machine_services
        .as_ref()
        .is_some_and(|services| services.sessions.agent_control_failed(session_id));
    // Episode, completion, read state and the frame's stamp come from one reading of the bus,
    // so a frame never claims a later observedAt than a frame whose contents are newer.
    let record = state.agent_events.attention_record(session_id);
    let triage = state.agent_events.triage(session_id);
    let prompt_action = state.agent_events.prompt_action(session_id);
    let turn_duration_ms = state.agent_events.turn_duration_ms(session_id);
    let completed_at_ms = record
        .completed_at_ms
        .or_else(|| failed.then_some(state_since).flatten());
    // Only the observer renews leases after verifying activity. A passive read must retain
    // the stored deadline, even after it expired, rather than manufacture fresh liveness.
    let lease_expires_at_ms = match status.state {
        AgentControlState::Working | AgentControlState::Blocked => {
            state.agent_events.verified_lease(session_id)
        }
        _ => None,
    };
    let outcome = match provider_outcome {
        _ if failed => Some("error"),
        Some(crate::daemon::protocol::AgentOutcome::Error) => Some("error"),
        Some(crate::daemon::protocol::AgentOutcome::Done) => Some("done"),
        _ => None,
    };
    // Everything else that describes this reading is taken with its stamp, under the lock.
    let lineage = state
        .machine_services
        .as_ref()
        .and_then(|services| services.sessions.lineage_for(session_id));
    // A provider's own reading on this run's bus is an agent signal even when the screen has
    // moved on since (hook readings carry no screen revision, so `status` cannot adopt them).
    // Persisted seeds never reach `latest`, so an empty shell from a previous run still has none.
    let provider_reported = state
        .agent_events
        .latest(session_id)
        .is_some_and(|seen| seen.state_source == AgentStateSource::Provider);
    let completion_reported = state.agent_events.completion(session_id).is_some();
    let (inbox, inbox_item) = team_machine_open(state)
        .map(|team| {
            (
                team.open_asks.lock().get(session_id).copied(),
                team.open_ask_items.lock().get(session_id).cloned(),
            )
        })
        .unwrap_or((None, None));
    // The transcript and branch reads have no timeout and decide nothing about the state, so no
    // other observer of this session waits for them.
    drop(observing);
    let mut turn_fault = None;
    if let Some(agent) = agent.as_ref().filter(|_| with_last_line) {
        let ticket = state.agent_events.begin_line_read();
        let identity = reference_chat_identity(state, &target, Some(agent)).await;
        let stream = local_history_stream(state, session_id, &identity).await;
        let line = match &stream {
            Some(stream) => last_assistant_line(stream, &identity).await,
            None => None,
        };
        state
            .agent_events
            .finish_line_read(session_id, ticket, line);
        // Only a settled turn can have failed; a working one may still be retrying by itself.
        // Codex writes the failure in the record that ends the turn, and has no failure hook, so
        // its transcript is read whatever state its hooks last reported.
        if status.state == AgentControlState::Idle || agent == "codex" {
            if let Some(stream) = stream {
                turn_fault = read_turn_fault(stream).await;
            }
        }
    }
    // Only a local PTY's worktree is on this machine; an SSH or legacy pane's path is not.
    let local_pty = state
        .machine_services
        .as_ref()
        .is_some_and(|services| services.sessions.machine_pty(session_id).is_some());
    let branch = match (&details.worktree_path, with_last_line && local_pty) {
        (Some(path), true) => WORKTREE_BRANCHES.branch(path, worktree_branch).await,
        _ => None,
    };
    // Taken after the last await: a slow read never carries an older line past a newer one.
    let last_assistant_line = agent
        .as_ref()
        .filter(|_| with_last_line)
        .and_then(|_| state.agent_events.last_line(session_id));
    let mut entry = serde_json::json!({
        "sessionId": session_id,
        "running": details.running,
        "cols": details.cols,
        "rows": details.rows,
        "workspaceId": details.workspace_id,
        "episodeId": record.episode_id,
        "completedAtMs": completed_at_ms,
        "lastSeenAtMs": record.last_seen_at_ms,
        "leaseExpiresAtMs": lease_expires_at_ms,
        "outcome": outcome,
        "cwd": details.worktree_path.map(|path| path.to_string_lossy().into_owned()),
        "agent": agent,
        "tier": status.tier,
        "state": status.state,
        "stateSource": status.source,
        "stateSince": state_since,
        "detail": provider.as_ref().and_then(|report| report.detail.clone()),
        "pending": pending,
        "screenRevision": screen_revision,
        "screenChangedAt": screen_changed_at,
        "screenReadable": readable,
        // When this entry was read, so a hub that caches a list can show how old it is.
        "observedAt": record.observed_at_ms,
    });
    if let Some(branch) = branch {
        entry["branch"] = serde_json::json!(branch);
    }
    if let Some(turn_duration_ms) = turn_duration_ms {
        entry["turnDurationMs"] = serde_json::json!(turn_duration_ms);
    }
    if let Some(settled_at_ms) = triage.settled_at_ms {
        entry["settledAtMs"] = serde_json::json!(settled_at_ms);
    }
    if let Some(snooze_until_ms) = triage.snooze_until_ms {
        entry["snoozeUntilMs"] = serde_json::json!(snooze_until_ms);
    }
    if let Some(triage_revision) = triage.triage_revision {
        entry["triageRevision"] = serde_json::json!(triage_revision);
    }
    if let Some((action_episode_id, action)) = prompt_action {
        entry["promptAction"] = serde_json::json!({
            "episodeId": action_episode_id,
            "action": action,
        });
    }
    if let Some(ask) = &inbox_item {
        if pending.is_none() {
            entry["pending"] = inbox_item_to_pending_json(ask);
        }
    }
    // A pane agent control spawned as another pane's child names its parent and depth, and is
    // delegated; every other pane is the person's own (depth 0).
    entry["parent"] = serde_json::json!(lineage.as_ref().map(|lineage| lineage.parent.clone()));
    entry["depth"] = serde_json::json!(lineage.as_ref().map_or(0, |lineage| lineage.depth));
    entry["ownership"] = serde_json::json!(if lineage.is_some() {
        "delegated"
    } else {
        "owner"
    });
    if failed {
        entry["health"] = serde_json::json!({ "type": "failed", "reason": "the agent exited in the middle of a turn" });
    } else if let Some(fault) = &turn_fault {
        entry["health"] = serde_json::json!(fault.health);
        entry["faultId"] = serde_json::json!(fault.id);
        // A reopened conversation still ends in the failure of an earlier run.
        let ran_here = |at: &i64| state.agent_observers.ran_turn_at(session_id, *at);
        if let Some(at) = fault.at_ms.filter(ran_here) {
            entry["faultAtMs"] = serde_json::json!(at);
        }
    }
    // The newest of the agent's own events this entry reflects. The supervisor acts only on a
    // session that has one.
    if let Some(seen) = state
        .agent_events
        .latest(session_id)
        .filter(|_| status.source == AgentStateSource::Provider)
    {
        entry["eventSequence"] = serde_json::json!(seen.sequence);
    }
    // Sent whatever decided the state: a prompt read off the screen hides the agent's own state,
    // not the fact that it reports one.
    if let Some(reported_at) = state.agent_observers.last_report(session_id) {
        entry["agentReportedAtMs"] = serde_json::json!(reported_at);
    }
    if let Some(output_at) = state.agent_observers.last_output(session_id) {
        entry["outputAtMs"] = serde_json::json!(output_at);
    }
    if screen.is_some() {
        entry["screenWorking"] = serde_json::json!(screen_working);
    }
    let has_agent_signal = agent.is_some()
        || provider_outcome.is_some()
        || completion_reported
        || provider_reported
        || status.state != AgentControlState::Unknown
        || status.source != AgentStateSource::None;
    let completed = has_agent_signal && (completion_reported || provider_outcome.is_some());
    if with_last_line {
        // A remote or non-native session has no transcript line; the screen's last line stands
        // in for it, but only in a pane an agent runs in.
        let screen_line = match (&agent, &screen) {
            (Some(_), Some(snapshot)) if last_assistant_line.is_none() => {
                last_screen_line(&snapshot.text)
            }
            _ => None,
        };
        let cause = (agent.is_some() || failed)
            .then(|| stop_cause(status.state, failed, completed))
            .flatten();
        let reason = session_reason(
            pending
                .as_ref()
                .map(|prompt| prompt.question.as_str())
                .filter(|question| !question.trim().is_empty())
                .or(pending.as_ref().map(|prompt| prompt.title.as_str()))
                .or(inbox_item.as_ref().map(|ask| ask.question.as_str())),
            last_assistant_line.as_deref().or(screen_line.as_deref()),
            cause,
        );
        entry["lastAssistantLine"] = serde_json::json!(last_assistant_line);
        entry["reason"] = serde_json::json!(reason);
    }
    // A rejected login, model or request: only the person can clear it.
    let rejected = matches!(
        turn_fault.map(|fault| fault.health),
        Some(ferryx_hub_proto::supervisor::panel_contract::HealthKind::Failed { .. })
    );
    let axes = attention_axes(
        status.state,
        pending.as_ref().map(|prompt| prompt.kind),
        failed || rejected,
        completed,
        if record.read {
            ferryx_hub_proto::supervisor::panel_contract::AttentionRead::Read
        } else {
            ferryx_hub_proto::supervisor::panel_contract::AttentionRead::Unread
        },
        ownership_for(lineage.is_some()),
        inbox,
    );
    entry["attention"] = serde_json::json!(
        ferryx_hub_proto::supervisor::panel_contract::Attention::of(axes)
    );
    Ok(Observed {
        entry,
        screen,
        pending,
    })
}

/// Why the session stopped, in one line: the pending prompt's question, else the agent's last
/// line, else the stop cause. Whitespace is collapsed and the line cut to
/// [`LAST_ASSISTANT_LINE_MAX_CHARS`]; nothing to say is `None`, never an empty string.
fn session_reason(
    question: Option<&str>,
    last_line: Option<&str>,
    cause: Option<&str>,
) -> Option<String> {
    [question, last_line, cause]
        .into_iter()
        .flatten()
        .find_map(|text| {
            let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
            (!line.is_empty()).then(|| line.chars().take(LAST_ASSISTANT_LINE_MAX_CHARS).collect())
        })
}

/// How long a resolved worktree branch is reused before its HEAD is read again, so the observer
/// tick and list reads do not touch the disk on every frame while a branch switch still shows up.
const WORKTREE_BRANCH_TTL: std::time::Duration = std::time::Duration::from_secs(30);

/// Entries kept at most; past it the cache starts over rather than growing with every path.
const WORKTREE_BRANCH_CACHE_MAX: usize = 512;

static WORKTREE_BRANCHES: WorktreeBranchCache = WorktreeBranchCache::new();

/// A resolved branch and when it was read, so the TTL can expire it.
type CachedBranch = (std::time::Instant, Option<String>);

/// Branch per worktree path, or `None` before the first resolution.
type BranchEntries = std::collections::HashMap<std::path::PathBuf, CachedBranch>;

/// The branch checked out in each worktree path, resolved off the async runtime and reused for
/// [`WORKTREE_BRANCH_TTL`].
struct WorktreeBranchCache {
    entries: std::sync::Mutex<Option<BranchEntries>>,
}

impl WorktreeBranchCache {
    const fn new() -> Self {
        Self {
            entries: std::sync::Mutex::new(None),
        }
    }

    /// The cached branch of `path`, or `resolve(path)` run through `run_blocking` when the
    /// entry is missing or older than the TTL. A failed resolution is cached as `None` too.
    async fn branch(
        &self,
        path: &std::path::Path,
        resolve: fn(&std::path::Path) -> Option<String>,
    ) -> Option<String> {
        let now = std::time::Instant::now();
        if let Some((at, branch)) = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .and_then(|entries| entries.get(path))
        {
            if now.duration_since(*at) < WORKTREE_BRANCH_TTL {
                return branch.clone();
            }
        }
        let owned = path.to_path_buf();
        let branch = ferryx_foundation::blocking::run_blocking(move || Ok(resolve(&owned)))
            .await
            .ok()
            .flatten();
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entries = entries.get_or_insert_with(std::collections::HashMap::new);
        if entries.len() >= WORKTREE_BRANCH_CACHE_MAX {
            entries.clear();
        }
        entries.insert(path.to_path_buf(), (now, branch.clone()));
        branch
    }
}

/// The short name of the branch checked out at `path`, read from the HEAD file of the nearest
/// enclosing worktree (its `.git` directory, or the admin directory a linked worktree's `.git`
/// file names with `gitdir:`) rather than by running git, so a list read never forks; only a
/// reftable repository, whose HEAD file is a stub, asks git. A HEAD is a symbolic ref, so
/// packed refs never matter here. `None` for a detached HEAD, a missing path or one inside no
/// worktree. Blocking: callers go through `run_blocking`.
fn worktree_branch(path: &std::path::Path) -> Option<String> {
    use crate::remote::repo_discovery::{head_branch, parse_gitdir, read_marker};
    if !std::fs::metadata(path).ok()?.is_dir() {
        return None;
    }
    for dir in path.ancestors() {
        let marker = dir.join(".git");
        let Ok(metadata) = std::fs::metadata(&marker) else {
            continue;
        };
        let git_dir = if metadata.is_dir() {
            marker
        } else {
            parse_gitdir(dir, &read_marker(&marker)?)?
        };
        return head_branch(dir, &git_dir);
    }
    None
}

/// The screen's last line that says something: bullet and input-box glyphs are trimmed off
/// its start, and a line with no letter or digit left (a rule, an empty input box) is skipped.
/// How far in from the left edge a user echo, a reply bullet or the input line sits. Anything
/// further in is a reply's own text (a quote, a list, a tool result), never a new turn.
const TURN_MARGIN: usize = 1;

/// How far in a turn's timing line sits (`✻ Worked for 12s · done 4:04 PM`, `  4:08 PM`).
const TIMING_MARGIN: usize = 2;

/// Leading blanks that mark a right-aligned notice rather than transcript text.
const NOTICE_INDENT: usize = 40;

/// How many non-empty bottom lines can hold the input box; it sits under the transcript, with
/// at most its frame and a footer below it.
const INPUT_BOX_TAIL: usize = 4;

fn indent(line: &str) -> usize {
    line.chars().take_while(|c| c.is_whitespace()).count()
}

/// A line that starts a turn's input: a prompt marker at the left margin.
fn is_prompt_line(line: &str) -> bool {
    indent(line) <= TURN_MARGIN && line.trim_start().starts_with(['❯', '›', '>'])
}

/// A prompt line with something typed after the marker: a user turn in the transcript.
fn is_user_echo(line: &str) -> bool {
    is_prompt_line(line) && line.trim_start().chars().skip(1).any(char::is_alphanumeric)
}

/// The first line of an agent reply: a reply bullet at the left margin.
fn is_reply_bullet(line: &str) -> bool {
    indent(line) <= TURN_MARGIN && line.trim_start().starts_with(['⏺', '●', '•'])
}

/// A turn's timing line: near the left edge and ending with a clock time (`4:03 PM`).
fn is_timing_line(line: &str) -> bool {
    indent(line) <= TIMING_MARGIN && !line.trim().is_empty() && ends_with_clock(line)
}

/// Whether `line` ends with a clock time, with or without AM/PM after any kind of space.
fn ends_with_clock(line: &str) -> bool {
    let line = line.trim_end();
    let line = ["AM", "PM", "am", "pm"]
        .iter()
        .find_map(|suffix| line.strip_suffix(suffix))
        .map_or(line, str::trim_end);
    let Some((hours, minutes)) = line.rsplit_once(':') else {
        return false;
    };
    let hours: String = hours
        .chars()
        .rev()
        .take_while(char::is_ascii_digit)
        .collect();
    minutes.len() == 2
        && minutes.chars().all(|c| c.is_ascii_digit())
        && (1..=2).contains(&hours.len())
}

/// The last line of the agent's reply in the newest finished turn on the screen, or `None`.
///
/// Conservative on purpose: a screen only yields a line when it shows a whole turn, which every
/// agent draws the same way: a user echo (`❯ ...`), then a reply bullet (`⏺`, `●`, `•`) with
/// its continuation lines, then the turn's timing line. The input box at the bottom (a prompt
/// line among the last few) is cut off first, and a user echo after the timing line means a new
/// turn started. Banners, tips, footers, status bars, model or path lines and token counts are
/// never part of that shape, so a screen without it (any agent that does not draw it) yields
/// `None` and the reason falls back to the stop cause.
fn last_screen_line(text: &str) -> Option<String> {
    const TOOL_MARKS: &[char] = &['⎿', '└'];
    let mut lines: Vec<&str> = text.lines().collect();
    let tail: Vec<usize> = (0..lines.len())
        .filter(|&at| !lines[at].trim().is_empty())
        .rev()
        .take(INPUT_BOX_TAIL)
        .collect();
    // The input box is a prompt line among the last few with no reply under it; a prompt
    // with a reply bullet below it is a user turn, not the box.
    if let Some(&input) = tail.iter().find(|&&at| is_prompt_line(lines[at])) {
        if !lines[input + 1..].iter().any(|line| is_reply_bullet(line)) {
            lines.truncate(input);
        }
    }
    let timing = lines.iter().rposition(|line| is_timing_line(line))?;
    if lines[timing + 1..].iter().any(|line| is_user_echo(line)) {
        return None;
    }
    let echo = lines[..timing]
        .iter()
        .rposition(|line| is_user_echo(line))?;
    let bullet = echo
        + 1
        + lines[echo + 1..timing]
            .iter()
            .rposition(|line| is_reply_bullet(line))?;
    let mut last = lines[bullet]
        .trim_start()
        .chars()
        .skip(1)
        .collect::<String>();
    for line in &lines[bullet + 1..timing] {
        let text = line.trim_start();
        if text.is_empty() || indent(line) >= NOTICE_INDENT || text.starts_with(TOOL_MARKS) {
            continue;
        }
        if indent(line) <= indent(lines[bullet]) {
            break;
        }
        last = text.to_string();
    }
    let last = last
        .trim_end_matches(|c: char| c.is_whitespace() || c == '│' || c == '█')
        .trim();
    (last.chars().any(char::is_alphanumeric) && !ends_with_clock(last)).then(|| last.to_string())
}

/// A label for why an agent stopped when it said nothing itself.
fn stop_cause(state: AgentControlState, failed: bool, completed: bool) -> Option<&'static str> {
    if failed {
        return Some("The agent exited in the middle of a turn");
    }
    match state {
        AgentControlState::Blocked => Some("Waiting for input"),
        AgentControlState::Idle | AgentControlState::Unknown if completed => {
            Some("Finished its turn")
        }
        _ => None,
    }
}

/// Who acts on the session next, as this daemon knows it: a pane spawned as another pane's
/// child is `delegated`, every other pane the owner's; the hub alone sets `supervisor`.
fn ownership_for(
    spawned: bool,
) -> ferryx_hub_proto::supervisor::panel_contract::AttentionOwnership {
    use ferryx_hub_proto::supervisor::panel_contract::AttentionOwnership;
    if spawned {
        AttentionOwnership::Delegated
    } else {
        AttentionOwnership::Owner
    }
}

/// What a session's open inbox asks demand of the person.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InboxDemand {
    /// The asking agent waits for the answer: a question that needs the person.
    Blocking,
    /// The agent keeps going; the ask is a report the person reads when they like.
    NonBlocking,
}

/// The attention axes of one reading. A pending prompt is the demand (an approval or a plan
/// asks for approval, anything else is a question), else a blocking inbox ask is a question,
/// else an agent that died mid-turn, or whose turn was rejected for good, is an error. A non-blocking inbox ask demands nothing: it
/// is reported and unread. A turn counts as completed once the agent left working (an
/// observer edge) or reported an outcome.
fn attention_axes(
    state: AgentControlState,
    pending: Option<reference_types::ReferencePromptKind>,
    failed: bool,
    completed: bool,
    read: ferryx_hub_proto::supervisor::panel_contract::AttentionRead,
    ownership: ferryx_hub_proto::supervisor::panel_contract::AttentionOwnership,
    inbox: Option<InboxDemand>,
) -> ferryx_hub_proto::supervisor::panel_contract::AttentionAxes {
    use ferryx_hub_proto::supervisor::panel_contract::{
        AttentionActivity, AttentionAxes, AttentionCompletion, AttentionDemand, AttentionRead,
    };
    use reference_types::ReferencePromptKind;
    let demand = match pending {
        Some(ReferencePromptKind::Approval | ReferencePromptKind::Plan) => {
            AttentionDemand::Approval
        }
        Some(ReferencePromptKind::Question | ReferencePromptKind::Menu) => {
            AttentionDemand::Question
        }
        None if inbox == Some(InboxDemand::Blocking) => AttentionDemand::Question,
        None if failed => AttentionDemand::Error,
        None => AttentionDemand::None,
    };
    let activity = match state {
        AgentControlState::Working => AttentionActivity::Working,
        AgentControlState::Blocked | AgentControlState::Idle => AttentionActivity::Stopped,
        AgentControlState::Unknown => AttentionActivity::Unknown,
    };
    let report = inbox == Some(InboxDemand::NonBlocking);
    let completion = if completed || report {
        AttentionCompletion::Reported
    } else {
        AttentionCompletion::None
    };
    let read = if report { AttentionRead::Unread } else { read };
    AttentionAxes {
        demand,
        activity,
        completion,
        read,
        ownership,
    }
}

fn observed_at_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}

/// The longest `lastAssistantLine` a list or read entry carries.
const LAST_ASSISTANT_LINE_MAX_CHARS: usize = 200;

/// How many newest turn boundaries are read to find the last assistant message.
const LAST_ASSISTANT_LINE_TURNS: usize = 4;

/// The session's own transcript on this machine. `None` when the store is unavailable, remote or
/// not written yet; a missing transcript never fails a list or read.
async fn local_history_stream(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
    identity: &reference_history::ReferenceHistoryIdentity,
) -> Option<reference_history::ReferenceHistoryStream> {
    if reference_chat_session_is_remote(state, session_id).await {
        return None;
    }
    let home = reference_chat_history_home(state)?;
    let siblings = reference_chat_siblings(state, session_id).await;
    reference_chat_resolve_history(
        home,
        identity.clone(),
        siblings,
        reference_history::resolve_reference_history_stream,
    )
    .await
    .ok()
}

/// The last line of the session's newest assistant text, from the same history reader the phone
/// chat uses. `None` when the page is scrollback-only or holds no assistant text yet.
async fn last_assistant_line(
    stream: &reference_history::ReferenceHistoryStream,
    identity: &reference_history::ReferenceHistoryIdentity,
) -> Option<String> {
    let page = reference_history::read_reference_history_page(
        stream,
        identity,
        LAST_ASSISTANT_LINE_TURNS,
        None,
    )
    .await
    .ok()?;
    if !page.is_native() {
        return None;
    }
    last_assistant_line_of(&page.turns)
}

/// Why the session's newest turn failed, from the agent's own transcript.
async fn read_turn_fault(
    stream: reference_history::ReferenceHistoryStream,
) -> Option<crate::remote::reference_chat::turn_fault::TurnFault> {
    crate::ipc::run_blocking(move || {
        Ok(stream.file_path().and_then(|path| {
            crate::remote::reference_chat::turn_fault::read_turn_fault(stream.kind, path)
        }))
    })
    .await
    .unwrap_or_else(|error| {
        tracing::warn!(%error, "an agent transcript was not read for its last failure");
        None
    })
}

/// The last non-empty line of the newest assistant text part, cut to
/// [`LAST_ASSISTANT_LINE_MAX_CHARS`] characters.
fn last_assistant_line_of(turns: &[reference_types::ReferenceTurn]) -> Option<String> {
    turns
        .iter()
        .rev()
        .filter(|turn| turn.role == reference_types::ReferenceTurnRole::Assistant)
        .flat_map(|turn| turn.parts.iter().rev())
        .find_map(|part| match part {
            reference_types::ReferencePart::Text { text, .. } => text
                .lines()
                .rev()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .map(|line| {
                    line.chars()
                        .take(LAST_ASSISTANT_LINE_MAX_CHARS)
                        .collect::<String>()
                }),
            _ => None,
        })
}

async fn live(state: &Arc<RemoteGatewayState>, session_id: &str) -> Result<(), ScopeError> {
    reference_chat_ensure_live(state, session_id).await
}

fn outcome_result(
    outcome: reference_input::ReferenceInputOutcome,
) -> Result<serde_json::Value, ScopeError> {
    match outcome {
        reference_input::ReferenceInputOutcome::Accepted { receipt } => {
            Ok(serde_json::json!({ "receipt": receipt }))
        }
        reference_input::ReferenceInputOutcome::NotTyped { error } => Err(error),
        reference_input::ReferenceInputOutcome::OutcomeUnknown { message, .. } => Err(
            reference_chat_scope(ScopeErrorCode::OperationOutcomeUnknown, message),
        ),
    }
}

fn joined(
    result: Result<reference_input::ReferenceInputOutcome, tokio::task::JoinError>,
) -> Result<serde_json::Value, ScopeError> {
    match result {
        Ok(outcome) => outcome_result(outcome),
        Err(error) => Err(reference_chat_scope(
            ScopeErrorCode::OperationOutcomeUnknown,
            format!("the input transaction did not finish; its outcome is unknown: {error}"),
        )),
    }
}

fn request_id_or_new(request_id: Option<String>) -> String {
    request_id
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| format!("agent-control-{}", uuid::Uuid::new_v4()))
}

/// The agent the per-agent detectors and answer planners run for.
fn registry_agent(observed: &Observed) -> Option<String> {
    observed
        .entry
        .get("agent")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
}

fn replay_value(replay: events::AgentReplay, instance: &str) -> serde_json::Value {
    let mut value = match replay {
        events::AgentReplay::Events {
            events,
            after_sequence,
        } => serde_json::json!({
            "gap": false,
            "events": events.iter().map(|event| event.sequenced()).collect::<Vec<_>>(),
            "afterSequence": after_sequence,
        }),
        events::AgentReplay::Gap {
            snapshot,
            after_sequence,
        } => serde_json::json!({
            "gap": true,
            "snapshot": snapshot.iter().map(|event| event.sequenced()).collect::<Vec<_>>(),
            "afterSequence": after_sequence,
        }),
    };
    value["instance"] = serde_json::json!(instance);
    value
}

/// A wait's reply. `instance` is the observer epoch its sequences belong to: a caller holding a
/// sequence of another epoch (this daemon restarted) cannot order the two.
fn wait_value(hit: WaitHit, instance: &str) -> serde_json::Value {
    let mut value = match hit {
        WaitHit::Observation(observation) => serde_json::json!({
            "gap": false,
            "observation": observation.sequenced(),
            "afterSequence": observation.sequence,
        }),
        WaitHit::Gap {
            snapshot,
            after_sequence,
        } => serde_json::json!({
            "gap": true,
            "snapshot": snapshot.iter().map(|event| event.sequenced()).collect::<Vec<_>>(),
            "afterSequence": after_sequence,
        }),
    };
    value["instance"] = serde_json::json!(instance);
    value
}

/// Run one operation for the machine owner. The owner socket stays authorized.
pub(crate) async fn handle(
    state: &Arc<RemoteGatewayState>,
    op: AgentControlOp,
) -> Result<serde_json::Value, ScopeError> {
    handle_as(state, op, "owner", None).await
}

/// The daemon-socket reply of a refused supervisor fence. Nothing ran.
pub(crate) fn fence_response(
    refusal: &ferryx_agent_control_proto::fence::FenceRefusal,
) -> crate::daemon::protocol::DaemonResponse {
    crate::daemon::protocol::DaemonResponse::Error {
        message: refusal.message(),
        code: Some(refusal.code().to_string()),
        details: None,
    }
}

/// Ratchet a supervisor request's fence before it executes on this daemon. A request without
/// a fence (manual, user, an older hub) is never fenced. A refusal is audited; nothing runs.
async fn admit_fence(
    state: &Arc<RemoteGatewayState>,
    op: &AgentControlOp,
    actor: &str,
    fence: Option<&ferryx_agent_control_proto::fence::SupervisorFence>,
) -> Result<(), ferryx_agent_control_proto::fence::FenceRefusal> {
    let Some(fence) = fence else {
        return Ok(());
    };
    let admitted = state.supervisor_fence.admit(fence).await;
    if let Err(refusal) = &admitted {
        record_audit(state, AuditRecord::for_op(actor, op, refusal.code()));
    }
    admitted
}

/// One owner-socket operation that may carry a supervisor fence: a stale fence is refused
/// with `STALE_SUPERVISOR_FENCE` and the operation never runs; a higher one is stored first.
pub(crate) async fn handle_fenced(
    state: &Arc<RemoteGatewayState>,
    op: AgentControlOp,
    fence: Option<ferryx_agent_control_proto::fence::SupervisorFence>,
) -> crate::daemon::protocol::DaemonResponse {
    if let Err(refusal) = admit_fence(state, &op, "owner", fence.as_ref()).await {
        return fence_response(&refusal);
    }
    match handle(state, op).await {
        Ok(result) => crate::daemon::protocol::DaemonResponse::AgentControlOk { result },
        Err(error) => error_response(error),
    }
}

/// Run one operation as `actor`, re-checking `authorize` inside every input transaction.
///
/// Every call, including a refusal, is appended to the agent-control audit log with the device id.
pub(crate) async fn handle_as(
    state: &Arc<RemoteGatewayState>,
    op: AgentControlOp,
    actor: &str,
    authorize: Option<Arc<dyn Fn() -> Result<(), ScopeError> + Send + Sync>>,
) -> Result<serde_json::Value, ScopeError> {
    // Boxed (as is `dispatch` below): the daemon reaches this from its request-dispatch stack.
    Box::pin(handle_as_async(
        state,
        op,
        actor,
        wrap_sync_authorize(authorize),
    ))
    .await
}

async fn handle_as_async(
    state: &Arc<RemoteGatewayState>,
    op: AgentControlOp,
    actor: &str,
    authorize: Option<AsyncAuthorizer>,
) -> Result<serde_json::Value, ScopeError> {
    // An answer the owner types (a card tap, the phone, Slack, the terminal helper) joins the
    // answer history once it went through; the supervisor's own answers never do.
    if let Some(handled) = recovery_card_answer(&op).await {
        return handled;
    }
    let owner_answer = crate::hub_runtime::panel_autonomy::owner_answer_of(&op);
    let result = Box::pin(dispatch(state, op.clone(), actor, authorize)).await;
    if result.is_ok() && op.mutates() {
        crate::hub_runtime::mark_committed();
    }
    if result.is_ok() && op.is_input_mutation() {
        crate::hub_runtime::note_agent_control_input(&op);
    }
    if let (Ok(_), Some(answer)) = (&result, owner_answer) {
        ferryx_foundation::task::spawn(answer.recorded());
    }
    record_audit(
        state,
        AuditRecord::for_op(
            actor,
            &op,
            match &result {
                Ok(_) => "OK".to_string(),
                Err(error) => control_wire_code(error).to_string(),
            },
        ),
    );
    result
}

/// Whether `op` answers a recovery card, which lives in this machine's hub rather than a pane,
/// so it needs the hosted-bot check.
pub(crate) fn is_recovery_card_answer(op: &AgentControlOp) -> bool {
    matches!(op, AgentControlOp::Answer { prompt_id, .. }
        if prompt_id.starts_with(ferryx_hub_proto::supervisor::recovery::CARD_PREFIX))
}

/// An owner's tap on a recovery card, answered by the recovery scheduler instead of the pane.
/// `None` for every other op (including answers to real pane prompts).
pub(crate) async fn recovery_card_answer(
    op: &AgentControlOp,
) -> Option<Result<serde_json::Value, ScopeError>> {
    let AgentControlOp::Answer {
        prompt_id, answer, ..
    } = op
    else {
        return None;
    };
    let result =
        crate::hub_runtime::panel_autonomy::answer_recovery_card(prompt_id, answer.option_index)
            .await?;
    if result.is_ok() {
        crate::hub_runtime::mark_committed();
    }
    Some(
        result
            .map(|()| serde_json::json!({ "recovery": "answered" }))
            .map_err(|error| {
                let code = match &error {
                    ferryx_hub_proto::supervisor::recovery::CardError::NotOpen => {
                        ScopeErrorCode::NotFound
                    }
                    ferryx_hub_proto::supervisor::recovery::CardError::BadOption => {
                        ScopeErrorCode::InvalidRequest
                    }
                    ferryx_hub_proto::supervisor::recovery::CardError::Failed(_) => {
                        ScopeErrorCode::ControlConflict
                    }
                };
                reference_chat_scope(code, error.to_string())
            }),
    )
}

/// Desktop event the Supervisor view refetches on: a supervisor typed, or was refused.
pub(crate) const SUPERVISOR_CHANGED_EVENT: &str = "supervisor_changed";

/// Machine-events type a paired phone refetches the supervisor snapshot on.
pub(crate) const SUPERVISOR_CHANGED_MACHINE_EVENT: &str = "supervisorChanged";

/// Tell every Supervisor view to refetch: the desktop and mirror through their desktop event,
/// machine-scope sockets through their own event domain. `payload` names what changed
/// (`{sessionId}` or `{laneKey}`).
pub(crate) fn publish_supervisor_changed(state: &RemoteGatewayState, payload: serde_json::Value) {
    if let Some(services) = &state.machine_services {
        services.workspaces.machine_events.publish(
            SUPERVISOR_CHANGED_MACHINE_EVENT,
            None,
            None,
            payload.clone(),
        );
    }
    state.emit_desktop_event(SUPERVISOR_CHANGED_EVENT, payload);
}

/// Append one audit line; an input line also tells the Supervisor views to refresh.
fn record_audit(state: &Arc<RemoteGatewayState>, record: AuditRecord) {
    let input = record.is_input();
    let session_id = record.session_id.clone();
    state.agent_control_audit.record(record);
    if input {
        publish_supervisor_changed(state, serde_json::json!({ "sessionId": session_id }));
    }
}

async fn dispatch(
    state: &Arc<RemoteGatewayState>,
    op: AgentControlOp,
    actor: &str,
    authorize: Option<AsyncAuthorizer>,
) -> Result<serde_json::Value, ScopeError> {
    // A scheduled send types later, from the queue: the row keeps the device that queued it, so
    // its drain re-checks that device and the switch instead of trusting this moment's check.
    if let AgentControlOp::ScheduledSend(payload) = op {
        let submitted_by = (actor != "owner").then(|| actor.to_string());
        return team_scheduled_send(state, payload, submitted_by).await;
    }
    // The supervisor panel reads the list at the bottom of its own chain of futures.
    // [`dispatch_with_runtime`] keeps every operation's locals in one poll frame, so the list does
    // not run under it.
    if matches!(op, AgentControlOp::List) {
        return Ok(list_sessions(state).await);
    }
    dispatch_with_runtime(state, op, authorize, reference_chat_runtime()).await
}

async fn list_sessions(state: &Arc<RemoteGatewayState>) -> serde_json::Value {
    // Paired-host proxy sessions (`daemon-session:*`) mirror panes owned by another
    // machine that already reports them in the fleet under its own host id; listing
    // proxies here would surface every paired pane twice in the panel and Inbox.
    let ids: Vec<String> = state
        .session_backend
        .list_sessions()
        .await
        .into_iter()
        .filter(|id| !crate::terminal::paired_runtime::Runtime::owns(id))
        .collect();
    let entries: Vec<serde_json::Value> = stream::iter(ids)
        .map(|id| async move {
            match observe_with_line(state, &id).await {
                Ok(observed) => observed.entry,
                // A session that vanished between the list and its read is reported, not dropped.
                Err(error) => serde_json::json!({
                    "sessionId": id,
                    "running": false,
                    "tier": AgentTier::Screen,
                    "state": AgentControlState::Unknown,
                    "stateSource": AgentStateSource::None,
                    "error": error.message,
                }),
            }
        })
        .buffered(LIST_CONCURRENCY)
        .collect()
        .await;
    serde_json::json!({ "sessions": entries })
}

async fn dispatch_with_runtime(
    state: &Arc<RemoteGatewayState>,
    op: AgentControlOp,
    authorize: Option<AsyncAuthorizer>,
    runtime: &'static ReferenceChatRuntime,
) -> Result<serde_json::Value, ScopeError> {
    match op {
        AgentControlOp::List => Ok(list_sessions(state).await),
        AgentControlOp::Read { session_id } => {
            live(state, &session_id).await?;
            let observed = observe_with_line(state, &session_id).await?;
            admit_read_card(state, &session_id, &observed).await;
            let mut entry = observed.entry;
            entry["screen"] = match observed.screen {
                Some(snapshot) => serde_json::json!({
                    "text": snapshot.text,
                    "revision": snapshot.revision,
                    "gap": snapshot.gap,
                    "truncated": snapshot.truncated,
                }),
                None => serde_json::Value::Null,
            };
            Ok(serde_json::json!({ "session": entry }))
        }
        AgentControlOp::Send {
            session_id,
            text,
            request_id,
        } => send_text_async(state, session_id, text, request_id, authorize, None).await,
        AgentControlOp::Answer {
            session_id,
            prompt_id,
            screen_revision,
            answer,
            request_id,
        } => {
            live(state, &session_id).await?;
            refuse_if_human_typing(&session_id)?;
            let observed = observe(state, &session_id).await?;
            let request_id = request_id_or_new(request_id);
            let authorize = mutation_authorize(session_id.clone(), authorize);
            admit_answer_card(state, &session_id, &observed, &prompt_id).await?;
            let target = control_target(state, &session_id);
            outcome_result(
                deliver_durable_answer(
                    state,
                    DurableAnswer {
                        target,
                        prompt_id,
                        screen_revision,
                        answer,
                        request_id,
                        agent: registry_agent(&observed),
                        authorize,
                    },
                    runtime,
                )
                .await?,
            )
        }
        AgentControlOp::Stop {
            session_id,
            request_id,
        } => stop_pane(state, session_id, request_id, authorize).await,
        AgentControlOp::Deliver {
            session_id,
            text,
            request_id,
            observe_ms,
        } => {
            if request_id.trim().is_empty() {
                return Err(reference_chat_scope(
                    ScopeErrorCode::InvalidRequest,
                    "a delivery needs its request id",
                ));
            }
            let deadline = ferryx_agent_control_proto::delivery::observe_deadline(observe_ms);
            let report = match authorize {
                Some(authorize) => {
                    DELIVER_ASYNC_AUTHORIZE
                        .scope(
                            authorize,
                            crate::agent_control::delivery::deliver(
                                state,
                                &session_id,
                                text,
                                request_id,
                                deadline,
                                None,
                            ),
                        )
                        .await?
                }
                None => {
                    crate::agent_control::delivery::deliver(
                        state,
                        &session_id,
                        text,
                        request_id,
                        deadline,
                        None,
                    )
                    .await?
                }
            };
            Ok(serde_json::json!({ "delivery": report }))
        }
        AgentControlOp::Wait {
            session_id,
            until,
            instance,
            after_revision,
            after,
            timeout_ms,
        } => {
            if !events::until_is_known(&until) {
                return Err(reference_chat_scope(
                    ScopeErrorCode::InvalidRequest,
                    "until must be working, blocked, idle, prompt or any",
                ));
            }
            let timeout_ms = policy::clamp_wait_timeout(timeout_ms)?;
            live(state, &session_id).await?;
            if instance.as_deref() != Some(state.agent_events.instance()) {
                return Ok(wait_value(
                    WaitHit::Gap {
                        snapshot: state.agent_events.snapshot(),
                        after_sequence: state.agent_events.revision(),
                    },
                    state.agent_events.instance(),
                ));
            }
            let hit = events::wait_for(
                &state.agent_events,
                &session_id,
                &until,
                after,
                after_revision.as_deref(),
                std::time::Duration::from_millis(timeout_ms),
            )
            .await;
            match hit {
                Some(hit) => Ok(wait_value(hit, state.agent_events.instance())),
                None => Err(reference_chat_scope(
                    ScopeErrorCode::Timeout,
                    "the pane did not reach that state before the timeout",
                )),
            }
        }
        AgentControlOp::Events { instance, after } => Ok(replay_value(
            state
                .agent_events
                .replay_in_instance(after, instance.as_deref()),
            state.agent_events.instance(),
        )),
        AgentControlOp::Acknowledge {
            session_id,
            expected_episode,
        } => {
            live(state, &session_id).await?;
            let matched = if crate::terminal::paired_runtime::Runtime::owns(&session_id) {
                acknowledge_outcome_episode(state, &session_id, expected_episode.as_deref())
                    .await
                    .map_err(|error| {
                        reference_chat_scope(ScopeErrorCode::Unsupported, error.to_string())
                    })?
            } else {
                acknowledge_read_episode(state, &session_id, expected_episode.as_deref())
            };
            if matched {
                let canonical_ref = canonical_ack_session_ref(state, &session_id);
                let _ = state.acknowledge_push(&canonical_ref).await;
            }
            Ok(serde_json::json!({
                "session": { "sessionId": session_id, "read": state.agent_events.read_state(&session_id) }
            }))
        }
        AgentControlOp::Spawn {
            agent,
            cwd,
            workspace_id,
            parent_session_id,
            name,
            prompt,
            command,
            args,
            request_id,
        } => {
            spawn_agent(
                state,
                SpawnRequest {
                    agent,
                    cwd,
                    workspace_id,
                    parent_session_id,
                    name,
                    prompt,
                    command,
                    args,
                    request_id,
                },
                authorize,
            )
            .await
        }
        AgentControlOp::Ask(mut payload) => {
            let hold = std::mem::take(&mut payload.hold);
            team_ask(state, payload, hold).await
        }
        AgentControlOp::InboxAnswer(payload) => team_inbox_answer(state, payload).await,
        AgentControlOp::InboxCancel(payload) => team_inbox_cancel(state, payload).await,
        AgentControlOp::Triage(payload) => team_triage(state, payload).await,
        AgentControlOp::ScheduledSend(payload) => team_scheduled_send(state, payload, None).await,
        AgentControlOp::ClearUnknownDraft(payload) => {
            team_clear_unknown_draft(state, payload).await
        }
        // A read of this machine's resource pressure for lane placement; changes nothing.
        AgentControlOp::HostResources(_) => crate::remote::resources_api::host_resources()
            .await
            .map_err(|error| reference_chat_scope(ScopeErrorCode::Unsupported, error.message)),
    }
}

/// The provider's interrupt key into `session_id`: the `Stop` operation, and the interrupt of a
/// queued `Interrupt` send.
async fn stop_pane(
    state: &Arc<RemoteGatewayState>,
    session_id: String,
    request_id: Option<String>,
    authorize: Option<AsyncAuthorizer>,
) -> Result<serde_json::Value, ScopeError> {
    live(state, &session_id).await?;
    refuse_if_human_typing(&session_id)?;
    let target = control_target(state, &session_id);
    let request_id = request_id_or_new(request_id);
    let payload = reference_types::ReferenceStopPayload {
        capability: reference_types::ReferenceStopCapability::ProviderInterrupt,
    };
    let authorize = mutation_authorize(session_id.clone(), authorize);
    let alive = || true;
    let stop = reference_input::ReferenceStopRequest {
        target: &target,
        request_id: &request_id,
        payload: &payload,
        authorize: authorize.as_ref(),
        alive: &alive,
    };
    let writer = reference_input::ReferenceSessionWriter::new(
        state.session_backend.as_ref(),
        &state.agent_events,
        &request_id,
    );
    outcome_result(reference_chat_runtime().input.stop(&stop, &writer).await)
}

/// Desktop event a spawned agent pane is announced with; the desktop adopts the live session
/// as a split beside its parent's pane (or as a tab when it has no parent here).
pub(crate) const AGENT_SPAWNED_EVENT: &str = "agent_spawned";

/// How long a spawned pane may take to first read idle before its prompt is given up.
const SPAWN_PROMPT_IDLE_WAIT: std::time::Duration = std::time::Duration::from_secs(300);

/// One `Spawn` op's fields.
struct SpawnRequest {
    agent: String,
    cwd: String,
    workspace_id: Option<String>,
    parent_session_id: Option<String>,
    name: Option<String>,
    prompt: Option<String>,
    command: Option<String>,
    args: Vec<String>,
    request_id: String,
}

/// Serializes the limit check and the spawn so concurrent spawns cannot pass the child cap
/// together.
fn spawn_admission() -> &'static tokio::sync::Mutex<()> {
    static ADMISSION: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    ADMISSION.get_or_init(|| tokio::sync::Mutex::new(()))
}

async fn spawn_agent(
    state: &Arc<RemoteGatewayState>,
    request: SpawnRequest,
    authorize: Option<AsyncAuthorizer>,
) -> Result<serde_json::Value, ScopeError> {
    let SpawnRequest {
        agent,
        cwd,
        workspace_id,
        parent_session_id,
        name,
        prompt,
        command,
        args,
        request_id,
    } = request;
    if request_id.trim().is_empty() {
        return Err(reference_chat_scope(
            ScopeErrorCode::InvalidRequest,
            "a spawn needs its request id",
        ));
    }
    if cwd.trim().is_empty() {
        return Err(reference_chat_scope(
            ScopeErrorCode::InvalidRequest,
            "a spawn needs a cwd",
        ));
    }
    if prompt
        .as_deref()
        .is_some_and(|text| text.trim().is_empty() || text.contains('\0'))
    {
        return Err(reference_chat_scope(
            ScopeErrorCode::InvalidRequest,
            "the prompt must not be empty or contain NUL",
        ));
    }
    let Some(spec) = crate::agent_detect::registry::resolve(&agent) else {
        return Err(reference_chat_scope(
            ScopeErrorCode::Unsupported,
            format!("no agent is named {agent}"),
        ));
    };
    let command = match command.filter(|command| !command.trim().is_empty()) {
        Some(command) => command,
        None => match spec.command_names.first() {
            Some(name) => (*name).to_string(),
            None => {
                return Err(reference_chat_scope(
                    ScopeErrorCode::Unsupported,
                    format!("{} has no command to launch", spec.id),
                ))
            }
        },
    };
    let Some(services) = state.machine_services.as_ref() else {
        return Err(reference_chat_scope(
            ScopeErrorCode::Unsupported,
            "this host does not own sessions, so it cannot spawn one",
        ));
    };
    let sessions = Arc::clone(&services.sessions);
    if let Some(authorize) = &authorize {
        authorize.authorize().await?;
    }
    let admission = spawn_admission().lock().await;
    // A retry of a spawn that already created its pane answers with that pane, not a new one.
    // The same request id naming a different spawn is refused: it never answers with a pane
    // that runs something else.
    let startup = crate::daemon::protocol::TerminalStartup::AgentLaunch {
        command: command.clone(),
        args: args.clone(),
        account_id: None,
    };
    if let Some(existing) = sessions.live_spawn_for_request(&request_id) {
        if !same_spawn(
            &existing,
            spec.id,
            parent_session_id.as_deref(),
            workspace_id.as_deref(),
            &cwd,
            &startup,
        ) {
            return Err(reference_chat_scope(
                ScopeErrorCode::RequestConflict,
                format!("request id {request_id} already spawned a different pane"),
            ));
        }
        let lineage = sessions.lineage_for(&existing.session_id);
        return Ok(spawn_reply(&existing.session_id, lineage.as_ref(), spec.id));
    }
    // An agent that is not installed is refused before any pane exists.
    let probe = command.clone();
    let installed = ferryx_foundation::blocking::run_blocking(move || {
        Ok(launch_command_resolves(
            &probe,
            &crate::terminal::shell::legacy_search_paths(),
        ))
    })
    .await
    .unwrap_or(false);
    if !installed {
        return Err(coded(
            ScopeErrorCode::Unsupported,
            ferryx_agent_control_proto::AGENT_NOT_INSTALLED_CODE,
            format!(
                "{command} is not installed on this host, so {} cannot be spawned",
                spec.id
            ),
        ));
    }
    let (workspace_id, worktree, lineage) = match parent_session_id.as_deref() {
        Some(parent) => {
            let Some((parent_workspace, parent_worktree)) = sessions.spawn_parent_scope(parent)
            else {
                return Err(reference_chat_scope(
                    ScopeErrorCode::NotFound,
                    format!("no live pane {parent} runs on this host"),
                ));
            };
            let depth = ferryx_agent_control_proto::spawn_child_depth(
                sessions.lineage_for(parent).as_ref(),
                sessions.live_spawned_children(parent),
            )
            .map_err(spawn_limit)?;
            if workspace_id
                .as_deref()
                .is_some_and(|requested| requested != parent_workspace)
            {
                return Err(reference_chat_scope(
                    ScopeErrorCode::InvalidRequest,
                    "a child spawns in its parent's workspace",
                ));
            }
            let lineage = ferryx_agent_control_proto::Lineage {
                parent: parent.to_string(),
                depth,
                name: name.clone(),
            };
            (parent_workspace, parent_worktree, Some(lineage))
        }
        None => match workspace_id.filter(|id| !id.trim().is_empty()) {
            Some(workspace_id) => (workspace_id, None, None),
            None => {
                return Err(reference_chat_scope(
                    ScopeErrorCode::InvalidRequest,
                    "a spawn without a parent needs a workspace id",
                ))
            }
        },
    };
    let session_id = sessions
        .spawn_agent_pane(crate::daemon::session_service::AgentPaneRequest {
            client_request_id: &request_id,
            agent: spec.id,
            workspace_id: &workspace_id,
            worktree,
            cwd: cwd.clone(),
            command,
            args,
            lineage: lineage.clone(),
        })
        .await
        .map_err(|failure| coded(failure.code, failure.wire, failure.message))?;
    drop(admission);
    state.emit_desktop_event(
        AGENT_SPAWNED_EVENT,
        serde_json::json!({
            "sessionId": session_id,
            "parentSessionId": lineage.as_ref().map(|lineage| lineage.parent.clone()),
            "depth": lineage.as_ref().map_or(0, |lineage| lineage.depth),
            "workspaceId": workspace_id,
            "cwd": cwd,
            "agent": spec.id,
            "name": name,
            "daemonEpoch": state.daemon_epoch.load(std::sync::atomic::Ordering::Acquire).to_string(),
        }),
    );
    if let Some(prompt) = prompt {
        let state = Arc::clone(state);
        let session_id = session_id.clone();
        let request_id = format!("{request_id}:prompt");
        ferryx_foundation::task::spawn(async move {
            deliver_spawn_prompt(&state, &session_id, prompt, request_id, authorize).await;
        });
    }
    Ok(spawn_reply(&session_id, lineage.as_ref(), spec.id))
}

fn spawn_limit(message: String) -> ScopeError {
    // Its own wire code, so a caller can tell a limit from any other refusal. It exits refused.
    coded(
        ScopeErrorCode::Forbidden,
        ferryx_agent_control_proto::SPAWN_LIMIT_CODE,
        message,
    )
}

/// Whether `command` names a program this host can start: an existing file when it is a path,
/// else a name found on the agent search path (Windows tries the PATHEXT extensions).
pub(crate) fn launch_command_resolves(command: &str, search_paths: &[std::path::PathBuf]) -> bool {
    let command = command.trim();
    if command.contains('/') || command.contains('\\') {
        return std::path::Path::new(command).is_file();
    }
    crate::ipc::agents::resolve_binary(command, search_paths).is_some()
}

/// Whether the earlier spawn behind a reused request id asked for this same pane.
fn same_spawn(
    record: &crate::daemon::session_service::AgentSpawnRecord,
    agent: &str,
    parent: Option<&str>,
    workspace_id: Option<&str>,
    cwd: &str,
    startup: &crate::daemon::protocol::TerminalStartup,
) -> bool {
    record.agent.as_deref() == Some(agent)
        && record.parent.as_deref() == parent
        && workspace_id.is_none_or(|workspace| workspace == record.workspace_id)
        && record.cwd.as_deref() == Some(cwd)
        && record.startup.as_ref() == Some(startup)
}

fn spawn_reply(
    session_id: &str,
    lineage: Option<&ferryx_agent_control_proto::Lineage>,
    agent: &str,
) -> serde_json::Value {
    serde_json::json!({
        "session": {
            "sessionId": session_id,
            "agent": agent,
            "parent": lineage.map(|lineage| lineage.parent.clone()),
            "depth": lineage.map_or(0, |lineage| lineage.depth),
            "name": lineage.and_then(|lineage| lineage.name.clone()),
        }
    })
}

/// Types a spawned pane's first prompt once the pane first reads idle. A pane that never gets
/// there, or a delivery that is refused, is logged; nothing is retried.
async fn deliver_spawn_prompt(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
    prompt: String,
    request_id: String,
    authorize: Option<AsyncAuthorizer>,
) {
    let idle = events::wait_for(
        &state.agent_events,
        session_id,
        "idle",
        0,
        None,
        SPAWN_PROMPT_IDLE_WAIT,
    )
    .await;
    if idle.is_none() {
        tracing::warn!(
            session_id,
            "a spawned pane never read idle; its prompt was not delivered"
        );
        return;
    }
    // Straight to the delivery, not through `handle_as`: that path dispatches spawns, and a
    // spawn whose task re-enters it would make this future's type recursive.
    let op = AgentControlOp::Deliver {
        session_id: session_id.to_string(),
        text: prompt.clone(),
        request_id: request_id.clone(),
        observe_ms: 0,
    };
    let deadline = ferryx_agent_control_proto::delivery::observe_deadline(0);
    let result = match authorize {
        Some(authorize) => {
            DELIVER_ASYNC_AUTHORIZE
                .scope(
                    authorize,
                    crate::agent_control::delivery::deliver(
                        state, session_id, prompt, request_id, deadline, None,
                    ),
                )
                .await
        }
        None => {
            crate::agent_control::delivery::deliver(
                state, session_id, prompt, request_id, deadline, None,
            )
            .await
        }
    };
    let outcome = match &result {
        Ok(_) => "OK".to_string(),
        Err(error) => control_wire_code(error).to_string(),
    };
    record_audit(state, AuditRecord::for_op("owner", &op, outcome));
    if let Err(error) = result {
        tracing::warn!(session_id, code = ?error.code, "a spawned pane's prompt was not delivered");
    }
}

/// The companion store file beside the machine journal (`remote::companion_state`).
const TEAM_MACHINE_STATE_FILE: &str = "team-machine-state.v1.json";

/// One daemon's team-machine state: the companion store, the inbox over it and the send-queue
/// worker. Opened on first use and kept for the daemon's lifetime.
pub(crate) struct TeamMachine {
    companion: Arc<crate::remote::companion_state::CompanionStateStore>,
    inbox: crate::agent_control::inbox::InboxStore,
    worker: Arc<crate::agent_control::send_queue::SendQueueWorker>,
    /// Per session, what its open inbox asks demand. Refreshed after every inbox change, so a
    /// list or a read never touches the disk for it.
    open_asks: parking_lot::Mutex<std::collections::HashMap<String, InboxDemand>>,
    /// Per session, the highest-priority open [`InboxItem`] for surfacing `InboxAsk` /
    /// `InboxSecret` onto `observe_entry` / `FleetSession` without touching disk on reads.
    open_ask_items: parking_lot::Mutex<
        std::collections::HashMap<String, crate::agent_control::inbox::InboxItem>,
    >,
}

fn inbox_item_to_pending_json(ask: &crate::agent_control::inbox::InboxItem) -> serde_json::Value {
    use crate::agent_control::inbox::InboxKind;
    let (origin, secret_meta) = match &ask.kind {
        InboxKind::Question => ("inboxAsk", None),
        InboxKind::SecretRequest {
            secret_name,
            ephemeral_pubkey_b64,
            machine_attach_pubkey_b64,
        } => (
            "inboxSecret",
            Some(serde_json::json!({
                "name": secret_name,
                "ephemeralPubkeyB64": ephemeral_pubkey_b64,
                "machineAttachPubkeyB64": machine_attach_pubkey_b64,
            })),
        ),
    };
    let mut value = serde_json::json!({
        "id": ask.item_id,
        "kind": "question",
        "question": ask.question,
        "options": ask.options.iter().map(|label| serde_json::json!({ "label": label })).collect::<Vec<_>>(),
        "origin": origin,
        "blocking": ask.blocking,
    });
    if let Some(replace_key) = &ask.replace_key {
        value["replaceKey"] = serde_json::json!(replace_key);
    }
    if let Some(meta) = secret_meta {
        value["secretMeta"] = meta;
    }
    value
}

impl TeamMachine {
    /// Re-reads which sessions have open asks, and whether any of them blocks its caller.
    async fn refresh_asks(&self) {
        let companion = Arc::clone(&self.companion);
        let read = ferryx_foundation::blocking::run_blocking(move || {
            companion.snapshot().map_err(|error| {
                ferryx_foundation::ipc_error::IpcError::internal(error.to_string())
            })
        })
        .await;
        let state = match read {
            Ok(state) => state,
            Err(error) => {
                tracing::warn!(%error, "open inbox asks were not re-read");
                return;
            }
        };
        let mut asks = std::collections::HashMap::new();
        let mut ask_items: std::collections::HashMap<
            String,
            crate::agent_control::inbox::InboxItem,
        > = std::collections::HashMap::new();
        for item in crate::agent_control::send_queue::inbox_items(&state) {
            if item.status != crate::agent_control::inbox::InboxStatus::Open {
                continue;
            }
            let demand = if item.blocking {
                InboxDemand::Blocking
            } else {
                InboxDemand::NonBlocking
            };
            let held = asks.entry(item.session_id.clone()).or_insert(demand);
            if demand == InboxDemand::Blocking {
                *held = InboxDemand::Blocking;
            }
            let replace = ask_items.get(&item.session_id).is_none_or(|existing| {
                let rank = |it: &crate::agent_control::inbox::InboxItem| {
                    let is_secret = matches!(
                        it.kind,
                        crate::agent_control::inbox::InboxKind::SecretRequest { .. }
                    );
                    (it.blocking, is_secret, it.updated_at_ms, it.created_at_ms)
                };
                rank(&item) > rank(existing)
            });
            if replace {
                ask_items.insert(item.session_id.clone(), item);
            }
        }
        *self.open_asks.lock() = asks;
        *self.open_ask_items.lock() = ask_items;
    }
}

type TeamMachines =
    parking_lot::Mutex<std::collections::HashMap<std::path::PathBuf, Arc<TeamMachine>>>;

fn team_machines() -> &'static TeamMachines {
    static MACHINES: std::sync::OnceLock<TeamMachines> = std::sync::OnceLock::new();
    MACHINES.get_or_init(Default::default)
}

#[cfg(test)]
type TestTeamPaths =
    parking_lot::Mutex<Vec<(std::sync::Weak<events::AgentEventBus>, std::path::PathBuf)>>;

#[cfg(test)]
fn test_team_paths() -> &'static TestTeamPaths {
    static PATHS: std::sync::OnceLock<TestTeamPaths> = std::sync::OnceLock::new();
    PATHS.get_or_init(Default::default)
}

/// Gives a test gateway (which has no machine services) a companion store at `path`.
#[cfg(test)]
pub(crate) fn use_team_machine_store_for_test(
    state: &RemoteGatewayState,
    path: std::path::PathBuf,
) {
    test_team_paths()
        .lock()
        .push((Arc::downgrade(&state.agent_events), path));
}

/// Where this daemon's companion store lives: beside the machine journal.
fn team_machine_path(state: &RemoteGatewayState) -> Option<std::path::PathBuf> {
    #[cfg(test)]
    if let Some((_, path)) = test_team_paths().lock().iter().find(|(bus, _)| {
        bus.upgrade()
            .is_some_and(|bus| Arc::ptr_eq(&bus, &state.agent_events))
    }) {
        return Some(path.clone());
    }
    state.machine_services.as_ref().map(|services| {
        services
            .workspaces
            .catalog_path
            .with_file_name(TEAM_MACHINE_STATE_FILE)
    })
}

/// The team machine if it is already open. Never opens it: callers on hot paths must not do I/O.
fn team_machine_open(state: &RemoteGatewayState) -> Option<Arc<TeamMachine>> {
    let path = team_machine_path(state)?;
    team_machines().lock().get(&path).cloned()
}

fn team_store_error(error: impl std::fmt::Display) -> ScopeError {
    reference_chat_scope(
        ScopeErrorCode::Unsupported,
        format!("the team-machine store is unavailable; nothing changed: {error}"),
    )
}

/// Opens this daemon's team machine on first use: the companion store, the inbox and the send
/// queue, whose worker then recovers its rows (a send that was mid-dispatch becomes unknown)
/// and drains on pane events from here on. Persisted triage marks are restored onto the bus.
pub(crate) async fn team_machine(
    state: &Arc<RemoteGatewayState>,
) -> Result<Arc<TeamMachine>, ScopeError> {
    use crate::agent_control::send_queue::{SendQueueStore, SendQueueWorker};
    let path = team_machine_path(state).ok_or_else(|| {
        reference_chat_scope(
            ScopeErrorCode::Unsupported,
            "this daemon has no team-machine store",
        )
    })?;
    if let Some(team) = team_machines().lock().get(&path).cloned() {
        return Ok(team);
    }
    let opened = {
        let path = path.clone();
        ferryx_foundation::blocking::run_blocking(move || {
            let store = crate::remote::companion_state::CompanionStateStore::open(path).map_err(
                |error| ferryx_foundation::ipc_error::IpcError::internal(error.to_string()),
            )?;
            let triage = store
                .snapshot()
                .map_err(|error| {
                    ferryx_foundation::ipc_error::IpcError::internal(error.to_string())
                })?
                .session_triage;
            Ok((Arc::new(store), triage))
        })
        .await
    };
    let (companion, triage) = opened.map_err(team_store_error)?;
    let inbox = crate::agent_control::inbox::InboxStore::new(Arc::clone(&companion));
    let dispatcher: Arc<dyn crate::agent_control::send_queue::SendDispatcher> =
        Arc::new(DaemonSendDispatcher {
            state: Arc::downgrade(state),
        });
    let worker = SendQueueWorker::new(
        SendQueueStore::new(Arc::clone(&companion)),
        Some(inbox.clone()),
        Arc::clone(&state.agent_events),
        dispatcher,
        Arc::new(|| reference_input::SystemReferenceClock.now_ms()),
    );
    let candidate = Arc::new(TeamMachine {
        companion,
        inbox,
        worker,
        open_asks: parking_lot::Mutex::new(std::collections::HashMap::new()),
        open_ask_items: parking_lot::Mutex::new(std::collections::HashMap::new()),
    });
    let (team, fresh) = {
        let mut machines = team_machines().lock();
        match machines.get(&path) {
            Some(team) => (Arc::clone(team), false),
            None => {
                machines.insert(path, Arc::clone(&candidate));
                (candidate, true)
            }
        }
    };
    if fresh {
        for (session_id, mark) in triage {
            state.agent_events.seed_triage(
                &session_id,
                events::SessionTriage::persisted(
                    Some(mark.episode).filter(|episode| !episode.is_empty()),
                    mark.settled_at_ms,
                    mark.snooze_until_ms,
                    mark.revision,
                ),
            );
        }
        install_draft_edges();
        team.refresh_asks().await;
        ferryx_foundation::task::spawn(Arc::clone(&team.worker).run());
    }
    Ok(team)
}

/// Routes the input queue's draft edges (a held draft dropping, e.g. on Enter) to every send
/// queue, so a send held for a draft goes out once the draft is gone.
fn install_draft_edges() {
    static INSTALLED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    INSTALLED.get_or_init(|| {
        let callback: Arc<reference_input::DraftEdgeCallback> =
            Arc::new(|session_id: &str, held: bool| {
                let machines: Vec<Arc<TeamMachine>> =
                    team_machines().lock().values().cloned().collect();
                for team in machines {
                    team.worker.note_draft_edge(session_id, held);
                }
            });
        reference_chat_runtime()
            .input
            .set_draft_edge_callback(Some(callback));
    });
}

/// The send queue's way into this daemon: one `delivery::deliver` per row through the per-pane
/// input queue, the `Stop` interrupt, the pane's draft gate and liveness, and `mutation.failed`.
/// It holds the gateway weakly; a gateway that is gone types nothing.
struct DaemonSendDispatcher {
    state: std::sync::Weak<RemoteGatewayState>,
}

impl crate::agent_control::send_queue::SendDispatcher for DaemonSendDispatcher {
    fn deliver(
        &self,
        row: crate::agent_control::send_queue::QueuedSend,
    ) -> futures_util::future::BoxFuture<'static, crate::agent_control::send_queue::DispatchOutcome>
    {
        use crate::agent_control::send_queue::{classify_delivery, DispatchOutcome, QueueReason};
        let state = self.state.upgrade();
        Box::pin(async move {
            let Some(state) = state else {
                return DispatchOutcome::NotReady(QueueReason::OfflineOrThrottled);
            };
            let deadline = ferryx_agent_control_proto::delivery::observe_deadline(0);
            let authorize = queued_send_authorize(&state, &row);
            let result = crate::agent_control::delivery::deliver(
                &state,
                &row.session_id,
                row.text.clone(),
                row.request_id.clone(),
                deadline,
                authorize,
            )
            .await;
            let outcome = match &result {
                Ok(_) => "OK".to_string(),
                Err(error) => control_wire_code(error).to_string(),
            };
            record_audit(
                &state,
                AuditRecord::for_op(
                    row.submitted_by_device_id.as_deref().unwrap_or("owner"),
                    &AgentControlOp::Deliver {
                        session_id: row.session_id.clone(),
                        text: row.text.clone(),
                        request_id: row.request_id.clone(),
                        observe_ms: 0,
                    },
                    outcome,
                ),
            );
            classify_delivery(&row.request_id, &row.session_id, result)
        })
    }

    fn interrupt(
        &self,
        session_id: String,
        request_id: String,
    ) -> futures_util::future::BoxFuture<'static, Result<(), String>> {
        let state = self.state.upgrade();
        Box::pin(async move {
            let state = state.ok_or_else(|| "the gateway is gone".to_string())?;
            stop_pane(
                &state,
                session_id,
                Some(format!("{request_id}:interrupt")),
                None,
            )
            .await
            .map(|_| ())
            .map_err(|error| error.message)
        })
    }

    fn draft_hold(
        &self,
        session_id: &str,
    ) -> Option<crate::agent_control::send_queue::QueueReason> {
        use crate::agent_control::send_queue::QueueReason;
        match reference_chat_runtime()
            .input
            .check_human_draft_before_write(session_id)
        {
            Ok(()) => None,
            Err(reference_input::RefusalCode::HumanDraftPresent) => {
                Some(QueueReason::HumanDraftPresent)
            }
            Err(reference_input::RefusalCode::HumanDraftUnknown) => {
                Some(QueueReason::HumanDraftUnknown)
            }
        }
    }

    fn alive(&self, session_id: String) -> futures_util::future::BoxFuture<'static, bool> {
        let state = self.state.upgrade();
        Box::pin(async move {
            // A gateway shutting down says nothing about the pane; its rows wait.
            let Some(state) = state else {
                return true;
            };
            !matches!(
                live(&state, &session_id).await,
                Err(error) if matches!(error.code, ScopeErrorCode::NotFound | ScopeErrorCode::TargetExpired)
            )
        })
    }

    fn mutation_failed(&self, event: crate::remote::machine_protocol::MutationFailedEvent) {
        if let Some(state) = self.state.upgrade() {
            publish_mutation_failed(&state, &event);
        }
    }
}

/// The drain-time authorization of a queued send a paired device asked for, asked under the
/// pane's input step before the first byte: the device must still be paired with Control in
/// machine scope, and the switch (or, for a same-account machine peer, the owner's exclusion)
/// must still let it control agents - the same checks its submission passed. A refusal types
/// nothing and fails the row `UNAUTHORIZED`. The owner's sends and inbox mail are the owner's
/// own: the socket's uid check authorized them, so they carry no device to re-check.
fn queued_send_authorize(
    state: &Arc<RemoteGatewayState>,
    row: &crate::agent_control::send_queue::QueuedSend,
) -> Option<Arc<dyn Fn() -> Result<(), ScopeError> + Send + Sync>> {
    use crate::agent_control::send_queue::SendKind;
    let SendKind::UserMessage = row.kind else {
        return None;
    };
    let device_id = row.submitted_by_device_id.clone()?;
    let auth = Arc::clone(&state.auth_manager);
    let switch = Arc::clone(&state.agent_control_policy);
    let op = AgentControlOp::ScheduledSend(ferryx_agent_control_proto::ScheduledSendPayload {
        request_id: row.request_id.clone(),
        session_id: row.session_id.clone(),
        text: row.text.clone(),
        mode: row.mode,
    });
    Some(Arc::new(move || {
        let device = auth.live_device(&device_id).ok_or_else(|| {
            reference_chat_scope(
                ScopeErrorCode::Unauthorized,
                "the device that queued this send is no longer paired; nothing was typed",
            )
        })?;
        let allowed = if device.account_machine_id.is_some() {
            !switch.excludes(&device.id)
        } else {
            switch.permits(&device.id)
        };
        policy::authorize_agent_control_op(&device, &op, allowed)
    }))
}

/// Tells every machine-events client that an accepted mutation failed, so its optimistic UI
/// rolls back.
fn publish_mutation_failed(
    state: &RemoteGatewayState,
    event: &crate::remote::machine_protocol::MutationFailedEvent,
) {
    if let Some(services) = &state.machine_services {
        services.workspaces.machine_events.publish(
            crate::remote::machine_protocol::MUTATION_FAILED_EVENT,
            None,
            None,
            serde_json::to_value(event).unwrap_or(serde_json::Value::Null),
        );
    }
}

fn inbox_scope_error(error: crate::agent_control::inbox::InboxError) -> ScopeError {
    use crate::agent_control::inbox::InboxError;
    if matches!(error, InboxError::Store(_) | InboxError::WorkerFailed) {
        return team_store_error(error);
    }
    let code = match &error {
        InboxError::InvalidRequest | InboxError::AadMismatch => ScopeErrorCode::InvalidRequest,
        InboxError::SecretMailForbidden => ScopeErrorCode::Forbidden,
        InboxError::NotFound => ScopeErrorCode::NotFound,
        InboxError::AlreadyAnswered
        | InboxError::DeliveryChannelClaimed
        | InboxError::Cancelled
        | InboxError::Replaced { .. }
        | InboxError::ExpiredCallerGone => ScopeErrorCode::RequestConflict,
        InboxError::Timeout => ScopeErrorCode::Timeout,
        InboxError::Store(_) | InboxError::WorkerFailed => ScopeErrorCode::Unsupported,
    };
    reference_chat_scope(code, error.to_string())
}

fn queue_scope_error(error: crate::agent_control::send_queue::SendQueueError) -> ScopeError {
    use crate::agent_control::send_queue::SendQueueError;
    match error {
        SendQueueError::InvalidRequest => reference_chat_scope(
            ScopeErrorCode::InvalidRequest,
            "the send is empty, too long or carries NUL",
        ),
        SendQueueError::RequestConflict => reference_chat_scope(
            ScopeErrorCode::RequestConflict,
            "this request id already queued another send",
        ),
        SendQueueError::SecretMailForbidden => reference_chat_scope(
            ScopeErrorCode::Forbidden,
            "a secret answer never leaves the CLI",
        ),
        SendQueueError::Inbox(error) => inbox_scope_error(error),
        SendQueueError::Store(_) | SendQueueError::WorkerFailed => team_store_error(error),
    }
}

async fn team_blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, ScopeError> + Send + 'static,
) -> Result<T, ScopeError> {
    ferryx_foundation::blocking::run_blocking(move || Ok(work()))
        .await
        .map_err(team_store_error)?
}

/// How long a blocking ask is held when the caller names no expiry: `ferryx ask`'s default.
const ASK_HOLD_DEFAULT: std::time::Duration = std::time::Duration::from_secs(600);
/// The longest a blocking ask is held: `ferryx ask`'s own `--timeout` ceiling.
const ASK_HOLD_MAX: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// Armed while a blocking ask holds its caller. The caller going away drops the held future and
/// with it this guard, which marks the caller detached: an unanswered secret request expires and
/// is never mailed, and a question falls back to the pane's idle mailbox.
struct AskCallerGuard {
    team: Option<Arc<TeamMachine>>,
    item_id: String,
}

impl AskCallerGuard {
    /// The answer reached the held caller; nothing is left to detach.
    fn disarm(mut self) {
        self.team = None;
    }
}

impl Drop for AskCallerGuard {
    fn drop(&mut self) {
        let Some(team) = self.team.take() else {
            return;
        };
        let item_id = std::mem::take(&mut self.item_id);
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(ferryx_foundation::task::boxed(async move {
                    detach_ask_caller(&team, &item_id).await
                }));
            }
            Err(_) => {
                tracing::warn!(%item_id, "a held ask lost its caller outside a runtime; it stays open")
            }
        }
    }
}

/// Records that the caller held on `item_id` is gone. A question that is (or becomes) answered is
/// then mail for its pane; a secret request is expired by the inbox and never reaches the queue.
async fn detach_ask_caller(team: &TeamMachine, item_id: &str) {
    use crate::agent_control::inbox::InboxKind;
    let inbox = team.inbox.clone();
    let id = item_id.to_owned();
    let now = reference_input::SystemReferenceClock.now_ms();
    let detached = team_blocking(move || {
        inbox
            .mark_caller_detached(&id, now)
            .map_err(inbox_scope_error)?;
        Ok(matches!(
            inbox.get(&id).map_err(inbox_scope_error)?.kind,
            InboxKind::Question
        ))
    })
    .await;
    match detached {
        Ok(true) => {
            if let Err(error) = team.worker.mail(item_id).await {
                tracing::warn!(%item_id, %error, "a detached ask's answer was not mailed");
            }
        }
        Ok(false) => {}
        Err(error) => {
            tracing::warn!(%item_id, error = %error.message, "a detached ask caller was not recorded")
        }
    }
    team.refresh_asks().await;
}

/// An agent asks the person a question, or for one named secret. Allowed while the agent-control
/// switch is off (A7): it types nothing into any pane, and is how an agent reaches the person at
/// all.
///
/// A non-blocking question replies with its open item at once. A blocking ask (every secret
/// request) holds the caller until the ask settles and replies with the answer: the text for a
/// question, the `sealedPayload` ciphertext for a secret, which is never mailed nor logged.
async fn team_ask(
    state: &Arc<RemoteGatewayState>,
    payload: ferryx_agent_control_proto::AskPayload,
    hold: ferryx_agent_control_proto::AskHold,
) -> Result<serde_json::Value, ScopeError> {
    use crate::agent_control::inbox::{DeliveryChannel, InboxKind, OpenAskRequest};
    let now = reference_input::SystemReferenceClock.now_ms();
    if payload.expires_at_ms.is_some_and(|expires| expires <= now) {
        return Err(reference_chat_scope(
            ScopeErrorCode::InvalidRequest,
            "the ask already expired",
        ));
    }
    if hold.secret_request.is_some() && !hold.blocking {
        return Err(reference_chat_scope(
            ScopeErrorCode::InvalidRequest,
            "a secret request always waits for its answer; --no-wait is refused",
        ));
    }
    live(state, &payload.session_id).await?;
    let team = team_machine(state).await?;
    let inbox = team.inbox.clone();
    let session_id = payload.session_id.clone();
    let timeout = payload
        .expires_at_ms
        .map_or(ASK_HOLD_DEFAULT, |expires| {
            std::time::Duration::from_millis(expires.saturating_sub(now))
        })
        .min(ASK_HOLD_MAX);
    let kind = match hold.secret_request {
        Some(secret) => InboxKind::SecretRequest {
            secret_name: secret.secret_name,
            ephemeral_pubkey_b64: secret.ephemeral_pubkey_b64,
            machine_attach_pubkey_b64: secret.machine_attach_pubkey_b64,
        },
        None => InboxKind::Question,
    };
    let secret = matches!(kind, InboxKind::SecretRequest { .. });
    let request = OpenAskRequest {
        request_id: payload.request_id,
        session_id: payload.session_id,
        kind,
        question: payload.question,
        options: payload.options,
        blocking: hold.blocking,
        replace_key: hold.replace_key,
    };
    let item =
        team_blocking(move || inbox.open_ask(request, now).map_err(inbox_scope_error)).await?;
    team.refresh_asks().await;
    publish_supervisor_changed(state, serde_json::json!({ "sessionId": session_id }));
    if !hold.blocking {
        return Ok(serde_json::json!({
            "inbox": {
                "itemId": item.item_id,
                "sessionId": item.session_id,
                "status": "open",
                "repeatCount": item.repeat_count,
            }
        }));
    }

    // Every exit before the delivery channel is ours (an error, a timeout, the caller dropping this
    // future) leaves the guard armed, so the caller is marked detached.
    let guard = AskCallerGuard {
        team: Some(Arc::clone(&team)),
        item_id: item.item_id.clone(),
    };
    let (_hold_open, cancel) = tokio::sync::oneshot::channel();
    let record = team
        .inbox
        .await_answer(&item.item_id, cancel, timeout)
        .await
        .map_err(inbox_scope_error)?;
    let channel = if secret {
        DeliveryChannel::SecretCliOnly
    } else {
        DeliveryChannel::BlockingCliStdout
    };
    let inbox = team.inbox.clone();
    let item_id = item.item_id.clone();
    team_blocking(move || {
        inbox
            .claim_delivery_channel(&item_id, channel)
            .map_err(inbox_scope_error)
    })
    .await?;
    guard.disarm();
    team.refresh_asks().await;
    publish_supervisor_changed(state, serde_json::json!({ "sessionId": session_id }));

    let mut settled = serde_json::json!({
        "itemId": item.item_id,
        "sessionId": item.session_id,
        "status": "answered",
        "repeatCount": item.repeat_count,
    });
    if secret {
        let sealed = record.sealed_payload.ok_or_else(|| {
            reference_chat_scope(
                ScopeErrorCode::InvalidRequest,
                "the secret answer carries no sealed envelope",
            )
        })?;
        settled["sealedPayload"] = serde_json::to_value(&sealed).map_err(team_store_error)?;
    } else {
        let answer = record.answer.ok_or_else(|| {
            reference_chat_scope(ScopeErrorCode::InvalidRequest, "the answer carries no text")
        })?;
        if let Some(index) = item.options.iter().position(|option| *option == answer) {
            settled["selectedOption"] = serde_json::json!(index);
        }
        settled["answer"] = serde_json::json!(answer);
    }
    Ok(serde_json::json!({ "inbox": settled }))
}

/// Whether this daemon's own inbox holds the ask `ask_id`. Only a definite "no such ask" is
/// `false`: a store that cannot be opened or read answers `true`, so the answer runs here and
/// reports that failure instead of leaving the machine.
pub(crate) async fn inbox_holds_ask(state: &Arc<RemoteGatewayState>, ask_id: &str) -> bool {
    use crate::agent_control::inbox::InboxError;
    let Ok(team) = team_machine(state).await else {
        return true;
    };
    let inbox = team.inbox.clone();
    let ask_id = ask_id.to_owned();
    !matches!(
        team_blocking(move || Ok(inbox.get(&ask_id))).await,
        Ok(Err(InboxError::NotFound))
    )
}

/// Test-only: opens a non-blocking question for `session_id` in this daemon's inbox and returns
/// its ask id.
#[cfg(test)]
pub(crate) async fn open_ask_for_test(state: &Arc<RemoteGatewayState>, session_id: &str) -> String {
    use crate::agent_control::inbox::{InboxKind, OpenAskRequest};
    let team = team_machine(state).await.expect("the team machine");
    let request = OpenAskRequest {
        request_id: format!("ask-{session_id}"),
        session_id: session_id.into(),
        kind: InboxKind::Question,
        question: "Ship it?".into(),
        options: Vec::new(),
        blocking: false,
        replace_key: None,
    };
    team.inbox
        .open_ask(request, 1)
        .expect("the ask opens")
        .item_id
}

/// The person answers one ask: in plain text for a question, or with a sealed envelope only for
/// a secret request ([`record_inbox_answer`]). Supplying both is refused.
async fn team_inbox_answer(
    state: &Arc<RemoteGatewayState>,
    payload: ferryx_agent_control_proto::InboxAnswerPayload,
) -> Result<serde_json::Value, ScopeError> {
    use crate::agent_control::inbox::{AnswerPayload, InboxKind};
    if payload.sealed_payload.is_some()
        && (!payload.answer.is_empty() || payload.option_index.is_some())
    {
        return Err(reference_chat_scope(
            ScopeErrorCode::InvalidRequest,
            "a sealed answer carries no plaintext answer or option",
        ));
    }
    let team = team_machine(state).await?;
    let inbox = team.inbox.clone();
    let ask_id = payload.ask_id.clone();
    let item = team_blocking(move || inbox.get(&ask_id).map_err(inbox_scope_error)).await?;
    if let Some(sealed) = payload.sealed_payload {
        return record_inbox_answer(
            state,
            &team,
            item,
            payload.request_id,
            AnswerPayload {
                answer: None,
                sealed_payload: Some(sealed),
            },
        )
        .await;
    }
    if !matches!(item.kind, InboxKind::Question) {
        return Err(reference_chat_scope(
            ScopeErrorCode::InvalidRequest,
            "a secret request is answered only with a sealed envelope, never plaintext",
        ));
    }
    let answer = match payload.option_index {
        Some(index) => item.options.get(index as usize).cloned().ok_or_else(|| {
            reference_chat_scope(ScopeErrorCode::InvalidRequest, "the ask has no such option")
        })?,
        None => payload.answer,
    };
    record_inbox_answer(
        state,
        &team,
        item,
        payload.request_id,
        AnswerPayload {
            answer: Some(answer),
            sealed_payload: None,
        },
    )
    .await
}

/// Records the person's answer to `item`; a caller still held on it is woken by the inbox. The
/// inbox validates a secret answer (a well-formed envelope bound to this item, no plaintext). A
/// question nobody is held on any more is mailed to its pane once; a secret answer only ever
/// reaches the held `ferryx ask` and never enters the send queue.
async fn record_inbox_answer(
    state: &Arc<RemoteGatewayState>,
    team: &Arc<TeamMachine>,
    item: crate::agent_control::inbox::InboxItem,
    request_id: String,
    answer: crate::agent_control::inbox::AnswerPayload,
) -> Result<serde_json::Value, ScopeError> {
    use crate::agent_control::inbox::{Claim, InboxKind};
    let now = reference_input::SystemReferenceClock.now_ms();
    let inbox = team.inbox.clone();
    let ask_id = item.item_id.clone();
    let claim = team_blocking(move || {
        inbox
            .answer_ask(&ask_id, &request_id, answer, now)
            .map_err(inbox_scope_error)
    })
    .await?;
    match claim {
        Claim::Won(_) | Claim::Replayed(_) => {}
        Claim::AlreadyAnswered | Claim::InFlight => {
            return Err(reference_chat_scope(
                ScopeErrorCode::RequestConflict,
                "the ask was already answered",
            ));
        }
    }
    let delivery = match item.kind {
        InboxKind::Question => team
            .worker
            .mail(&item.item_id)
            .await
            .map_err(queue_scope_error)?
            .map(|row| row.status.canonical()),
        InboxKind::SecretRequest { .. } => None,
    };
    team.refresh_asks().await;
    publish_supervisor_changed(state, serde_json::json!({ "sessionId": item.session_id }));
    Ok(serde_json::json!({
        "inbox": { "itemId": item.item_id, "sessionId": item.session_id, "status": "answered" },
        "delivery": delivery,
    }))
}

async fn team_inbox_cancel(
    state: &Arc<RemoteGatewayState>,
    payload: ferryx_agent_control_proto::InboxCancelPayload,
) -> Result<serde_json::Value, ScopeError> {
    let team = team_machine(state).await?;
    let inbox = team.inbox.clone();
    let ask_id = payload.ask_id.clone();
    let now = reference_input::SystemReferenceClock.now_ms();
    let item = team_blocking(move || {
        inbox
            .cancel_ask(&ask_id, &payload.request_id, now)
            .map_err(inbox_scope_error)?;
        inbox.get(&ask_id).map_err(inbox_scope_error)
    })
    .await?;
    team.refresh_asks().await;
    publish_supervisor_changed(state, serde_json::json!({ "sessionId": item.session_id }));
    Ok(serde_json::json!({
        "inbox": { "itemId": payload.ask_id, "sessionId": item.session_id, "status": "cancelled" }
    }))
}

/// The JSON of one triage mark: the stored fields plus its state.
fn triage_value(mark: &events::SessionTriage) -> serde_json::Value {
    let mut value = serde_json::to_value(mark).unwrap_or_else(|_| serde_json::json!({}));
    value["state"] = serde_json::json!(mark.state());
    value
}

/// Writes a triage mark into the companion store, the store of record across restarts.
async fn persist_triage(
    team: &TeamMachine,
    session_id: &str,
    mark: &events::SessionTriage,
) -> Result<(), ScopeError> {
    let companion = Arc::clone(&team.companion);
    let session_id = session_id.to_string();
    let stored = crate::remote::companion_state::SessionTriageMark {
        episode: mark.episode.clone().unwrap_or_default(),
        settled_at_ms: mark.settled_at_ms,
        snooze_until_ms: mark.snooze_until_ms,
        revision: mark.revision(),
    };
    let now = reference_input::SystemReferenceClock.now_ms();
    team_blocking(move || {
        companion
            .update(now, |state| {
                state.session_triage.insert(session_id, stored);
                Ok(())
            })
            .map_err(team_store_error)
    })
    .await
}

/// Done, snooze or undo for the session's current episode. A stale episode or revision is a
/// `REQUEST_CONFLICT` and a `mutation.failed` event, so another device's optimistic mark rolls
/// back.
async fn team_triage(
    state: &Arc<RemoteGatewayState>,
    payload: ferryx_agent_control_proto::TriagePayload,
) -> Result<serde_json::Value, ScopeError> {
    use crate::agent_control::events::{TriageChange, TriageRefusal};
    live(state, &payload.session_id).await?;
    let team = team_machine(state).await?;
    let change = TriageChange {
        state: payload.state,
        snooze_until_ms: payload.snooze_until_ms,
        expected_episode: payload.expected_episode,
        expected_revision: payload.expected_revision,
    };
    let now = reference_input::SystemReferenceClock.now_ms();
    let mark = match state
        .agent_events
        .apply_triage(&payload.session_id, &change, now)
    {
        Ok(mark) => mark,
        Err(TriageRefusal::InvalidSnooze) => {
            return Err(reference_chat_scope(
                ScopeErrorCode::InvalidRequest,
                "a snooze needs a wake time in the future",
            ));
        }
        Err(refusal) => {
            let message = match refusal {
                TriageRefusal::StaleEpisode => "the session moved on to another episode",
                _ => "the triage changed after the revision this request saw",
            };
            publish_mutation_failed(
                state,
                &crate::remote::machine_protocol::MutationFailedEvent {
                    request_id: payload.request_id,
                    kind: ferryx_agent_control_proto::TeamMachineOp::Triage
                        .op_name()
                        .into(),
                    code: "REQUEST_CONFLICT".into(),
                    message: message.into(),
                    rollback_revision: Some(
                        state.agent_events.triage(&payload.session_id).revision(),
                    ),
                },
            );
            return Err(reference_chat_scope(
                ScopeErrorCode::RequestConflict,
                message,
            ));
        }
    };
    persist_triage(&team, &payload.session_id, &mark).await?;
    publish_supervisor_changed(
        state,
        serde_json::json!({ "sessionId": payload.session_id }),
    );
    Ok(
        serde_json::json!({ "session": { "sessionId": payload.session_id, "triage": triage_value(&mark) } }),
    )
}

/// Queues a send for its moment and tries it right away: `sent` when the pane was ready,
/// `queued` with the reason otherwise. Types only through the send queue's single dispatch.
/// `submitted_by` is the paired device that asked (`None` for the owner); every drain of the
/// row re-authorizes it.
async fn team_scheduled_send(
    state: &Arc<RemoteGatewayState>,
    payload: ferryx_agent_control_proto::ScheduledSendPayload,
    submitted_by: Option<String>,
) -> Result<serde_json::Value, ScopeError> {
    live(state, &payload.session_id).await?;
    let team = team_machine(state).await?;
    let session_id = payload.session_id.clone();
    let row = team
        .worker
        .submit(payload, submitted_by)
        .await
        .map_err(queue_scope_error)?;
    publish_supervisor_changed(state, serde_json::json!({ "sessionId": session_id }));
    Ok(serde_json::json!({ "requestId": row.request_id, "delivery": row.status.canonical() }))
}

/// Resolves a send held with an unknown outcome and drops the pane's unknown draft. Types
/// nothing; sends held behind the draft are drained.
async fn team_clear_unknown_draft(
    state: &Arc<RemoteGatewayState>,
    payload: ferryx_agent_control_proto::ClearUnknownDraftPayload,
) -> Result<serde_json::Value, ScopeError> {
    let team = team_machine(state).await?;
    let queue = team.worker.store().clone();
    let draft_request_id = payload.draft_request_id.clone();
    let session_id = payload.session_id.clone();
    let now = reference_input::SystemReferenceClock.now_ms();
    let resolved = team_blocking(move || {
        let held = queue.get(&draft_request_id).map_err(queue_scope_error)?;
        if held
            .as_ref()
            .is_some_and(|row| row.session_id != session_id)
        {
            return Err(reference_chat_scope(
                ScopeErrorCode::InvalidRequest,
                "that send belongs to another pane",
            ));
        }
        queue
            .resolve_unknown(&draft_request_id, now)
            .map_err(queue_scope_error)
    })
    .await?;
    reference_chat_runtime()
        .input
        .clear_draft_override(&payload.session_id);
    team.worker.poke(&payload.session_id);
    Ok(serde_json::json!({
        "cleared": true,
        "delivery": resolved.map(|row| row.status.canonical()),
    }))
}

/// Type `text` into `session_id` as one submit: the `Send` operation, and the typing step of a
/// delivery. Its writer marks the pane's input ledger at each write, under the target's step.
///
/// `ready`, given by a delivery, is asked under the step after the blocked-prompt screen read,
/// right before the first byte: when the pane is no longer observed ready the submit is refused
/// untyped (`CONTROL_CONFLICT`), so neither a queue wait nor the screen read can make a
/// delivery type into a pane that became busy, or took other input, meanwhile.
pub(crate) async fn send_text(
    state: &Arc<RemoteGatewayState>,
    session_id: String,
    text: String,
    request_id: Option<String>,
    authorize: Option<Arc<dyn Fn() -> Result<(), ScopeError> + Send + Sync>>,
    ready: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
) -> Result<serde_json::Value, ScopeError> {
    let authorize = match wrap_sync_authorize(authorize) {
        Some(authorize) => Some(authorize),
        None => DELIVER_ASYNC_AUTHORIZE.try_with(Arc::clone).ok(),
    };
    send_text_async(state, session_id, text, request_id, authorize, ready).await
}

async fn send_text_async(
    state: &Arc<RemoteGatewayState>,
    session_id: String,
    text: String,
    request_id: Option<String>,
    authorize: Option<AsyncAuthorizer>,
    ready: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
) -> Result<serde_json::Value, ScopeError> {
    if text.trim().is_empty() || text.contains('\0') {
        return Err(reference_chat_scope(
            ScopeErrorCode::InvalidRequest,
            "text must not be empty or contain NUL",
        ));
    }
    live(state, &session_id).await?;
    refuse_if_human_typing(&session_id)?;
    let hub = Arc::clone(state.terminal_service.output_hub());
    // A pane this hub does not hold has a paste mode this host cannot read; a multi-line
    // message would submit its first line on its own, so it is refused untyped.
    if hub.session_sequence_range(&session_id).is_none()
        && reference_input::reference_composer_body(&text).contains('\r')
    {
        return Err(reference_chat_scope(
            ScopeErrorCode::Unsupported,
            "this pane's paste mode cannot be read on this host, so a multi-line message cannot be typed as one turn; nothing was typed",
        ));
    }
    let observed = observe(state, &session_id).await?;
    let agent = registry_agent(&observed);
    let target = control_target(state, &session_id);
    let request_id = request_id_or_new(request_id);
    let authorize = mutation_authorize(session_id.clone(), authorize);
    let state = Arc::clone(state);
    let transaction = ferryx_foundation::task::spawn(async move {
        let payload = reference_types::ReferenceSubmitPayload {
            text,
            attachment_ids: Vec::new(),
            origin: reference_types::ReferenceSubmitOrigin::Chat,
        };
        let paste_session = session_id.clone();
        let clock = reference_input::SystemReferenceClock;
        let submit = reference_input::ReferenceSubmitRequest {
            target: &target,
            request_id: &request_id,
            payload: &payload,
            bracketed_paste: &move || hub.is_bracketed_paste_enabled(&paste_session),
            blocked_prompt: None,
            arrived_at_ms: clock.now_ms(),
            last_typed_at_ms: None,
            authorize: authorize.as_ref(),
        };
        let probe = || async {
            let seen = reference_chat_blocked_prompt(&state, &target, agent.as_deref()).await;
            if !matches!(seen, reference_input::ReferencePromptProbe::Clear) {
                return seen;
            }
            // Asked after the awaited screen read, so a reading or an input that arrived during
            // it is still seen before the first byte.
            if ready.as_ref().is_some_and(|ready| !ready()) {
                return reference_input::ReferencePromptProbe::Blocked(
                    "the pane is no longer observed ready".to_string(),
                );
            }
            seen
        };
        let writer = reference_input::ReferenceSessionWriter::new(
            state.session_backend.as_ref(),
            &state.agent_events,
            &request_id,
        );
        reference_chat_runtime()
            .input
            .submit_with_probe(&submit, probe, &writer, &clock)
            .await
    });
    joined(transaction.await)
}

/// The pane's agent for a prompt read or answer: the one the caller names, else the one agent
/// control identifies from the provider report or the screen.
async fn prompt_agent(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
    registry_id: Option<String>,
) -> Result<Option<String>, ScopeError> {
    if let Some(named) = registry_id
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty())
    {
        return Ok(Some(named));
    }
    Ok(registry_agent(&observe(state, session_id).await?))
}

/// The desktop's view of one detected card. The "type your own answer" row is not an option:
/// it is answered with free text. A multi-select card has no view: the shared answer path
/// refuses it, and the phone drops it too, so both Inboxes leave it to the pane.
fn prompt_view(
    prompt: &reference_types::ReferencePrompt,
    screen_revision: String,
) -> Option<crate::daemon::protocol::AgentPromptView> {
    use crate::daemon::protocol::{AgentPromptView, AgentPromptViewKind, AgentPromptViewOption};
    if prompt.multi_select {
        return None;
    }
    let options: Vec<AgentPromptViewOption> = prompt
        .options
        .iter()
        .enumerate()
        .filter(|(index, _)| Some(*index as u32) != prompt.custom_option_index)
        .map(|(index, option)| AgentPromptViewOption {
            key: index.to_string(),
            label: option.label.clone(),
        })
        .collect();
    let kind = match prompt.kind {
        reference_types::ReferencePromptKind::Approval
        | reference_types::ReferencePromptKind::Plan => AgentPromptViewKind::Approval,
        _ if options.is_empty() => AgentPromptViewKind::FreeText,
        _ => AgentPromptViewKind::Choice,
    };
    let question = if prompt.question.trim().is_empty() {
        prompt.title.clone()
    } else {
        prompt.question.clone()
    };
    // The remote chat's rule, for an option pick: the desktop asks the same confirm it does.
    let needs_confirmation = prompt.needs_confirmation(&reference_types::ReferencePromptAnswer {
        option_index: Some(0),
        ..Default::default()
    });
    Some(AgentPromptView {
        prompt_id: prompt.id.clone(),
        screen_revision,
        question,
        options,
        kind,
        needs_confirmation,
        answer_status: None,
    })
}

fn pending_open_error(error: String) -> ScopeError {
    reference_chat_scope(
        ScopeErrorCode::OperationOutcomeUnknown,
        format!(
            "the pending input could not be recorded, so the answer was not attempted: {error}"
        ),
    )
}

/// The durable record a detected card leaves: its wire id, the screen read and the card's view.
fn pending_input_of(
    session_id: &str,
    view: &crate::daemon::protocol::AgentPromptView,
) -> crate::agent_control::pending_input::NewPendingInput {
    crate::agent_control::pending_input::NewPendingInput {
        prompt_id: view.prompt_id.clone(),
        session_id: session_id.to_string(),
        screen_revision: view.screen_revision.clone(),
        question: view.question.clone(),
        options: view
            .options
            .iter()
            .map(
                |option| crate::agent_control::pending_input::PendingInputOption {
                    key: option.key.clone(),
                    label: option.label.clone(),
                },
            )
            .collect(),
        kind: serde_json::to_value(view.kind)
            .ok()
            .and_then(|value| value.as_str().map(str::to_string))
            .unwrap_or_else(|| "choice".into()),
        needs_confirmation: view.needs_confirmation,
    }
}

fn pending_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

/// Run one pending-input journal transition off the runtime, on the machine services this gateway
/// owns. `None` when the gateway has no machine journal (a bare gateway in a test): the prompt
/// routes then behave exactly as they did before this table existed - they read and answer the
/// pane, and nothing is recorded.
///
/// The journal's methods are blocking file I/O with a file lock and an fsync, so they must not run
/// on a tokio worker (`machine_operation_journal` says so at its head).
async fn on_pending_journal<T, F>(
    state: &Arc<RemoteGatewayState>,
    step: F,
) -> Option<Result<T, String>>
where
    T: Send + 'static,
    F: FnOnce(&crate::agent_control::pending_input::Journal) -> Result<T, String> + Send + 'static,
{
    let services = Arc::clone(state.machine_services.as_ref()?);
    let joined =
        ferryx_foundation::task::spawn_blocking(move || step(&services.workspaces.journal)).await;
    Some(match joined {
        Ok(result) => result,
        Err(error) => Err(format!("the pending-input task did not finish: {error}")),
    })
}

/// Record what one whole, answerable screen showed `session_id`: `prompt` is the card that reading
/// detected, or `None` for a whole screen holding no card. Everything else this pane left open is
/// settled as gone, so a card the read found keeps its own row and a vanished one stops being
/// offered. Only a caller that really read the whole screen may call this - an unreadable or gapped
/// screen is not evidence and must not settle anything.
///
/// A journal write that fails never fails the read: the answer path refuses a card it cannot find
/// recorded instead of typing it twice.
pub(super) async fn record_reference_card(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
    screen_revision: &str,
    prompt: Option<&reference_types::ReferencePrompt>,
) {
    let found = prompt
        .and_then(|prompt| prompt_view(prompt, screen_revision.to_string()))
        .map(|view| pending_input_of(session_id, &view));
    let session_owned = session_id.to_string();
    let now = pending_now_secs();
    if let Some(Err(error)) = on_pending_journal(state, move |journal| {
        crate::agent_control::pending_input::reconcile(journal, found, &session_owned, now)
    })
    .await
    {
        tracing::warn!(%error, session_id, "the read's card was not recorded");
    }
}

/// [`record_reference_card`] for a generic read. A pane showing no card takes no journal lock and
/// writes nothing: every panel snapshot reads every pane, so the common answer must stay free.
async fn admit_read_card(state: &Arc<RemoteGatewayState>, session_id: &str, observed: &Observed) {
    let Some(snapshot) = observed
        .screen
        .as_ref()
        .filter(|snapshot| snapshot.is_answerable())
    else {
        return;
    };
    let Some(prompt) = observed.pending.as_ref() else {
        return;
    };
    record_reference_card(state, session_id, &snapshot.revision, Some(prompt)).await;
}

/// Record the card an answer names, when the pane is showing exactly that card. Recording it lets
/// the claim decide, so an answer that arrives before any read (the phone, Slack, an MCP caller) is
/// durable from its first attempt. A card the pane no longer shows is not recorded, and the claim
/// then refuses the answer rather than typing it.
async fn admit_answer_card(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
    observed: &Observed,
    prompt_id: &str,
) -> Result<(), ScopeError> {
    let Some(snapshot) = observed
        .screen
        .as_ref()
        .filter(|snapshot| snapshot.is_answerable())
    else {
        return Ok(());
    };
    let Some(view) = observed
        .pending
        .as_ref()
        .filter(|prompt| prompt.id == prompt_id)
        .and_then(|prompt| prompt_view(prompt, snapshot.revision.clone()))
    else {
        return Ok(());
    };
    let input = pending_input_of(session_id, &view);
    let now = pending_now_secs();
    match on_pending_journal(state, move |journal| {
        crate::agent_control::pending_input::open_observed(journal, input, now).map(|_| ())
    })
    .await
    {
        None | Some(Ok(())) => Ok(()),
        Some(Err(error)) => Err(pending_open_error(error)),
    }
}

/// The card `session_id`'s own screen shows a caller's reader, and the agent that reader answers as.
///
/// A route that knows the reader it is serving - the phone's authenticated `registryId`, provider
/// session included - must detect with exactly that reader, or its admission and its live write
/// can disagree about which card the pane shows. The generic [`observe`] guesses the reader from the
/// pane's reported agent and the screen detection, which is right for a caller with no reader of its
/// own; it is wrong here, because an empty `registryId` is a reader every one of the OmO arms
/// supports (`detect_card`'s `agent.is_empty()` arm, and `of_agent("")`), while the guessed agent
/// may be a different family or none. Detection is the GET's own: same identity, same session
/// read, same occurrence resolution, so a card admitted here is the card the read returned.
async fn card_for_reader(
    state: &Arc<RemoteGatewayState>,
    target: &reference_types::ReferenceTargetRef,
    agent: &str,
    screen: &reference_types::ReferenceScreenSnapshot,
) -> Result<Option<reference_types::ReferencePrompt>, ScopeError> {
    let session_id = target.target.backend_session_id.as_str();
    let identity = reference_chat_identity(state, target, Some(agent)).await;
    let session =
        reference_chat_prompt_session_for_screen(state, &identity, agent, &screen.text).await;
    let detected = reference_prompts::detect_reference_prompt_in_session(
        agent,
        &screen.text,
        &session.borrow(),
    );
    reference_prompts::reference_prompt_occurrence_after_restart(
        state,
        session_id,
        detected,
        &screen.revision,
    )
    .await
}

/// [`admit_answer_card`] for a caller that named its own reader.
///
/// The row recorded is the card this reader detects on the pane as it stands, never one read off
/// the payload: an answer without a preceding read is durable only for a card the screen really
/// shows, bound to the revision this reading produced. A pane whose screen cannot be read whole
/// records nothing, and the claim then refuses the answer rather than typing it.
async fn admit_answer_card_for_reader(
    state: &Arc<RemoteGatewayState>,
    target: &reference_types::ReferenceTargetRef,
    agent: &str,
    prompt_id: &str,
) -> Result<(), ScopeError> {
    let snapshot = match reference_chat_snapshot_screen(state, target).await {
        Ok(snapshot) => snapshot,
        Err(error) => {
            // The pane could not be read at all: nothing may be recorded, and the claim decides.
            tracing::debug!(%error.message, "the pane's screen could not be read for admission");
            return Ok(());
        }
    };
    if !snapshot.is_answerable() {
        return Ok(());
    }
    let found = card_for_reader(state, target, agent, &snapshot).await?;
    let Some(view) = found
        .as_ref()
        .filter(|prompt| prompt.id == prompt_id)
        .and_then(|prompt| prompt_view(prompt, snapshot.revision.clone()))
    else {
        return Ok(());
    };
    let input = pending_input_of(target.target.backend_session_id.as_str(), &view);
    let now = pending_now_secs();
    match on_pending_journal(state, move |journal| {
        crate::agent_control::pending_input::open_observed(journal, input, now).map(|_| ())
    })
    .await
    {
        None | Some(Ok(())) => Ok(()),
        Some(Err(error)) => Err(pending_open_error(error)),
    }
}

/// One answer, ready to deliver: every surface fills this in its own terms (the desktop as the
/// owner, the generic answer and the phone route with the caller's own reauthorization) and one
/// delivery path decides whether this caller may write. `target` is the caller's, provider session
/// included, and reaches the writer unchanged.
struct DurableAnswer {
    target: reference_types::ReferenceTargetRef,
    prompt_id: String,
    screen_revision: String,
    answer: reference_types::ReferencePromptAnswer,
    request_id: String,
    agent: Option<String>,
    authorize: AsyncAuthorizer,
}

/// Bridges an [`AsyncAuthorizer`] into `reference_prompts::ReferenceAnswerRequest`'s sync
/// callback by refreshing asynchronously at every async seam (entering the per-target step,
/// after every screen read, and after every clock sleep) without blocking Tokio workers.
struct AsyncAnswerAuthState {
    authorize: AsyncAuthorizer,
    last_error: parking_lot::Mutex<Option<ScopeError>>,
}

impl AsyncAnswerAuthState {
    fn new(authorize: AsyncAuthorizer) -> Arc<Self> {
        Arc::new(Self {
            authorize,
            last_error: parking_lot::Mutex::new(None),
        })
    }

    async fn refresh(&self) {
        if self.last_error.lock().is_some() {
            return;
        }
        if let Err(error) = self.authorize.authorize().await {
            *self.last_error.lock() = Some(error);
        }
    }

    fn check(&self) -> Result<(), ScopeError> {
        match self.last_error.lock().clone() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

struct AuthorizingPaneStep<'a> {
    queue: &'a reference_input::ReferenceInputQueue,
    auth: Arc<AsyncAnswerAuthState>,
}

impl reference_prompts::ReferencePaneStep for AuthorizingPaneStep<'_> {
    fn run<'a>(
        &'a self,
        target: &'a reference_types::ReferenceTargetRef,
        op: Box<dyn FnOnce() -> reference_prompts::ReferenceAnswerFuture<'a> + Send + 'a>,
    ) -> reference_prompts::ReferenceAnswerFuture<'a> {
        Box::pin(async move {
            self.queue
                .run_under_step(target, async move {
                    self.auth.refresh().await;
                    op().await
                })
                .await
        })
    }
}

struct AuthorizingScreenReader {
    inner: ReferenceGatewayScreenReader,
    auth: Arc<AsyncAnswerAuthState>,
}

impl reference_prompts::ReferenceAnswerScreenReader for AuthorizingScreenReader {
    fn read_screen<'a>(
        &'a self,
        target: &'a reference_types::ReferenceTargetRef,
    ) -> BoxFuture<'a, Result<reference_types::ReferenceScreenSnapshot, String>> {
        Box::pin(async move {
            let snapshot =
                reference_prompts::ReferenceAnswerScreenReader::read_screen(&self.inner, target)
                    .await?;
            self.auth.refresh().await;
            Ok(snapshot)
        })
    }
}

struct AuthorizingClock {
    inner: reference_input::SystemReferenceClock,
    auth: Arc<AsyncAnswerAuthState>,
}

impl reference_input::ReferenceInputClock for AuthorizingClock {
    fn now_ms(&self) -> u64 {
        self.inner.now_ms()
    }

    fn sleep_ms(&self, ms: u64) -> BoxFuture<'static, ()> {
        let inner = self.inner;
        let auth = Arc::clone(&self.auth);
        Box::pin(async move {
            inner.sleep_ms(ms).await;
            auth.refresh().await;
        })
    }
}

fn no_prompt_reader_scope() -> ScopeError {
    reference_chat_scope(
        ScopeErrorCode::Unsupported,
        "no prompt reader knows the agent in this pane, so a prompt cannot be answered",
    )
}

/// Store what one delivery did against the attempt its claim stamped. `Err` when the journal could
/// not take it, which leaves the claim unresolved so the card refuses every further write.
async fn record_delivery(
    state: &Arc<RemoteGatewayState>,
    prompt_id: &str,
    session_id: &str,
    request_id: &str,
    outcome: &reference_input::ReferenceInputOutcome,
) -> Result<(), String> {
    use crate::agent_control::pending_input::DeliveryOutcome;
    let recorded = match outcome {
        reference_input::ReferenceInputOutcome::Accepted { receipt } => DeliveryOutcome::Accepted {
            request_id: request_id.to_string(),
            receipt: receipt.clone(),
        },
        reference_input::ReferenceInputOutcome::NotTyped { error } => DeliveryOutcome::NotTyped {
            request_id: request_id.to_string(),
            code: control_wire_code(error).to_string(),
        },
        reference_input::ReferenceInputOutcome::OutcomeUnknown { .. } => {
            DeliveryOutcome::OutcomeUnknown {
                request_id: request_id.to_string(),
            }
        }
    };
    let prompt_recorded = prompt_id.to_string();
    let session_recorded = session_id.to_string();
    let now = pending_now_secs();
    match on_pending_journal(state, move |journal| {
        crate::agent_control::pending_input::record_for_session(
            journal,
            &prompt_recorded,
            &session_recorded,
            recorded,
            now,
        )
    })
    .await
    {
        None => Ok(()),
        Some(result) => result,
    }
}

/// Deliver one answer at most once.
///
/// The claim commits the intent before a key is typed, so a process that dies after it leaves a
/// claimed row: an identical retry returns the receipt the first delivery produced, a different
/// answer to the same card is refused, and an unresolved attempt is never typed again. A card with
/// no durable row is refused rather than typed unrecorded - [`admit_answer_card`] is what makes a
/// row exist for a card the pane is really showing.
///
/// The claim comes before the pane's agent is resolved, so a duplicate replays its receipt even
/// when the screen has since moved on to something no reader recognizes. Only a claim that may
/// write needs an agent, and the caller's authorization is asked first: a revoked caller learns
/// nothing from the durable row.
///
/// The outcome is recorded inside the owned transaction, not after it: the keys go out in a task a
/// disconnecting caller cannot cancel, and a receipt recorded only by that caller would fall with
/// its future, leaving bytes in the pane and no durable record of them.
async fn deliver_durable_answer(
    state: &Arc<RemoteGatewayState>,
    delivery: DurableAnswer,
    runtime: &'static ReferenceChatRuntime,
) -> Result<reference_input::ReferenceInputOutcome, ScopeError> {
    let DurableAnswer {
        target,
        prompt_id,
        screen_revision,
        answer,
        request_id,
        agent,
        authorize,
    } = delivery;
    authorize.authorize().await?;
    let session_id = target.target.backend_session_id.clone();
    let answer_json = serde_json::to_value(&answer).unwrap_or(serde_json::Value::Null);
    {
        let prompt_claimed = prompt_id.clone();
        let session_claimed = session_id.clone();
        let request_claimed = request_id.clone();
        let now = pending_now_secs();
        let claimed = on_pending_journal(state, move |journal| {
            crate::agent_control::pending_input::claim_for_delivery(
                journal,
                &prompt_claimed,
                &session_claimed,
                &request_claimed,
                &answer_json,
                now,
            )
        })
        .await;
        use crate::agent_control::pending_input::Claim;
        match claimed {
            // This gateway has no journal: the answer runs exactly as it did before the table.
            None => {}
            Some(Ok(Claim::Claimed)) => {}
            Some(Ok(Claim::Replayed(receipt))) => {
                return Ok(reference_input::ReferenceInputOutcome::Accepted { receipt })
            }
            Some(Ok(Claim::AlreadyAnswered)) => {
                return Err(reference_chat_scope(
                    ScopeErrorCode::RequestConflict,
                    "this prompt was already answered with a different answer, so nothing was typed",
                ))
            }
            Some(Ok(Claim::InFlight)) => {
                return Err(reference_chat_scope(
                    ScopeErrorCode::ControlConflict,
                    "another attempt to answer this prompt is unresolved, so nothing was typed",
                ))
            }
            Some(Ok(Claim::Unrecorded)) => {
                return Err(reference_chat_scope(
                    ScopeErrorCode::RequestConflict,
                    "the pane's card is not recorded for an answer, so nothing was typed; read the pane again",
                ))
            }
            Some(Err(error)) => return Err(pending_open_error(error)),
        }
    }
    let Some(agent) = agent else {
        let refused = reference_input::ReferenceInputOutcome::NotTyped {
            error: no_prompt_reader_scope(),
        };
        if let Err(error) =
            record_delivery(state, &prompt_id, &session_id, &request_id, &refused).await
        {
            tracing::warn!(%error, "a refused answer's attempt was not released");
        }
        return Err(no_prompt_reader_scope());
    };
    let state_owned = Arc::clone(state);
    let transaction = ferryx_foundation::task::spawn(async move {
        let identity = reference_chat_identity(&state_owned, &target, Some(&agent)).await;
        let prompt_session = reference_chat_prompt_session(&state_owned, &identity).await;
        let payload = reference_types::ReferencePromptAnswerPayload {
            prompt_id,
            screen_revision,
            answer,
        };
        let alive = || true;
        let auth_state = AsyncAnswerAuthState::new(authorize);
        let sync_authorize = {
            let auth_state = Arc::clone(&auth_state);
            move || auth_state.check()
        };
        let request = reference_prompts::ReferenceAnswerRequest {
            target: &target,
            request_id: &request_id,
            payload: &payload,
            session: prompt_session.borrow(),
            agent: agent.as_str(),
            authorize: &sync_authorize,
            alive: &alive,
        };
        let step = AuthorizingPaneStep {
            queue: &runtime.input,
            auth: Arc::clone(&auth_state),
        };
        let screen = AuthorizingScreenReader {
            inner: ReferenceGatewayScreenReader {
                backend: Arc::clone(&state_owned.session_backend),
                screens: Arc::clone(&state_owned.reference_screens),
            },
            auth: Arc::clone(&auth_state),
        };
        let writer = reference_input::ReferenceSessionWriter::new(
            state_owned.session_backend.as_ref(),
            &state_owned.agent_events,
            &request_id,
        );
        let clock = AuthorizingClock {
            inner: reference_input::SystemReferenceClock,
            auth: Arc::clone(&auth_state),
        };
        let outcome = runtime
            .answers
            .answer(&request, &step, &screen, &writer, &clock)
            .await;
        let card = payload.prompt_id;
        let session = target.target.backend_session_id.clone();
        let recorded = record_delivery(&state_owned, &card, &session, &request_id, &outcome).await;
        (outcome, recorded)
    });
    let (outcome, recorded) = match transaction.await {
        Ok(delivered) => delivered,
        Err(error) => {
            return Err(reference_chat_scope(
                ScopeErrorCode::OperationOutcomeUnknown,
                format!("the input transaction did not finish; its outcome is unknown: {error}"),
            ))
        }
    };
    match recorded {
        Ok(()) => Ok(outcome),
        Err(error) => {
            tracing::warn!(%error, "the pending input's delivery was not recorded");
            Err(reference_chat_scope(
                ScopeErrorCode::OperationOutcomeUnknown,
                format!(
                    "the answer ran but what it did could not be recorded, so it cannot be \
                     certified as typed once: {error}"
                ),
            ))
        }
    }
}

/// `AgentPromptGet`: the card the pane's screen holds now, through the same detectors the
/// reference-chat prompt route runs. A screen that cannot be read whole is refused rather than
/// reported as holding no prompt. Live detection wins; when it finds nothing, the durable card for
/// this exact screen revision is returned before reconciliation can settle it as gone.
pub(crate) async fn prompt_get(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
    registry_id: Option<String>,
) -> Result<Option<crate::daemon::protocol::AgentPromptView>, ScopeError> {
    live(state, session_id).await?;
    let agent = prompt_agent(state, session_id, registry_id).await?;
    let target = control_target(state, session_id);
    let snapshot = reference_chat_snapshot_screen(state, &target).await?;
    if !snapshot.is_answerable() {
        return Err(reference_chat_scope(
            ScopeErrorCode::RequestConflict,
            "the pane's screen could not be reconstructed, so no card may be answered from it",
        ));
    }
    let mut view = if let Some(agent) =
        agent.filter(|agent| reference_prompts::ReferencePromptFamily::of_agent(agent).is_some())
    {
        let identity = reference_chat_identity(state, &target, Some(&agent)).await;
        let session =
            reference_chat_prompt_session_for_screen(state, &identity, &agent, &snapshot.text)
                .await;
        let prompt = reference_prompts::detect_reference_prompt_in_session(
            &agent,
            &snapshot.text,
            &session.borrow(),
        );
        let prompt = reference_prompts::reference_prompt_occurrence_after_restart(
            state,
            session_id,
            prompt,
            &snapshot.revision,
        )
        .await?;
        prompt
            .as_ref()
            .and_then(|prompt| prompt_view(prompt, snapshot.revision.clone()))
    } else {
        None
    };
    if state.machine_services.is_none() {
        return Ok(view);
    }
    let found = view.as_ref().map(|view| pending_input_of(session_id, view));
    // Use the revision prompt_view hands to pending_input_of, never a second digest. The screen
    // read has finished, so no journal lock spans it. A live card needs no durable lookup.
    let screen_revision = snapshot.revision;
    let session_owned = session_id.to_string();
    let ambiguous = {
        let lookup_session = session_owned.clone();
        on_pending_journal(state, move |journal| {
            crate::agent_control::pending_input::unresolved_ambiguous_for_session(
                journal,
                &lookup_session,
            )
        })
        .await
    };
    let mut ambiguous_prompt_selected = false;
    let stored = match ambiguous {
        Some(Ok(Some(input))) => {
            ambiguous_prompt_selected = true;
            Some(Ok(Some(input)))
        }
        Some(Err(error)) => Some(Err(error)),
        _ if found.is_none() => {
            let lookup_session = session_owned.clone();
            let lookup = on_pending_journal(state, move |journal| {
                let exact = crate::agent_control::pending_input::open_for_screen(
                    journal,
                    &lookup_session,
                    &screen_revision,
                )?;
                match exact {
                    Some(input) => Ok(Some(input)),
                    None => crate::agent_control::pending_input::unresolved_ambiguous_for_session(
                        journal,
                        &lookup_session,
                    ),
                }
            })
            .await;
            lookup
        }
        _ => None,
    };
    let reconciled = match stored {
        Some(Ok(Some(stored))) => Some(Ok(Some(stored))),
        Some(Err(error)) => Some(Err(error)),
        _ => {
            let now = pending_now_secs();
            let to_record = found.clone();
            on_pending_journal(state, move |journal| {
                crate::agent_control::pending_input::reconcile(
                    journal,
                    to_record,
                    &session_owned,
                    now,
                )
            })
            .await
        }
    };
    if view.is_none() || ambiguous_prompt_selected {
        return match reconciled {
            Some(Ok(Some(stored))) => {
                let kind = serde_json::from_value(serde_json::Value::String(stored.kind)).map_err(
                    |error| {
                        reference_chat_scope(
                            ScopeErrorCode::OperationOutcomeUnknown,
                            format!("the stored pending input has an invalid kind: {error}"),
                        )
                    },
                )?;
                Ok(Some(crate::daemon::protocol::AgentPromptView {
                    prompt_id: stored.prompt_id,
                    screen_revision: stored.screen_revision,
                    question: stored.question,
                    options: stored
                        .options
                        .into_iter()
                        .map(|option| crate::daemon::protocol::AgentPromptViewOption {
                            key: option.key,
                            label: option.label,
                        })
                        .collect(),
                    kind,
                    needs_confirmation: stored.needs_confirmation,
                    answer_status: stored.attempt.as_ref().and_then(|attempt| {
                        (attempt.outcome.is_none()
                            || attempt.outcome.as_deref() == Some("outcomeUnknown"))
                        .then(|| "outcomeUnknown".to_string())
                    }),
                }))
            }
            Some(Err(error)) => Err(reference_chat_scope(
                ScopeErrorCode::OperationOutcomeUnknown,
                format!("the pending input could not be read: {error}"),
            )),
            _ => Ok(None),
        };
    }
    // A journal write failure must not hide a fresher live card.
    match reconciled {
        Some(Ok(Some(stored)))
            if found
                .as_ref()
                .is_some_and(|found| found.prompt_id == stored.prompt_id) =>
        {
            if let Some(view) = view.as_mut() {
                view.answer_status = stored.attempt.as_ref().and_then(|attempt| {
                    (attempt.outcome.is_none()
                        || attempt.outcome.as_deref() == Some("outcomeUnknown"))
                    .then(|| "outcomeUnknown".to_string())
                });
            }
        }
        Some(Err(error)) => {
            tracing::warn!(%error, session_id, "the pending input was not recorded for this read");
        }
        _ => {}
    }
    Ok(view)
}

/// The reference answer an `AgentPromptAnswerInput` names, after the daemon boundary's length
/// cap on free text. Both or neither shape set is passed
/// on as such, so the shared answer path refuses it exactly as it refuses the phone's.
fn reference_answer(
    input: crate::daemon::protocol::AgentPromptAnswerInput,
) -> Result<reference_types::ReferencePromptAnswer, ScopeError> {
    // The same bound an HTTP agent-control body has: longer text is refused before anything is
    // read or typed.
    if input
        .text
        .as_ref()
        .is_some_and(|text| text.len() > policy::AGENT_CONTROL_HTTP_BODY_MAX)
    {
        return Err(reference_chat_scope(
            ScopeErrorCode::InvalidRequest,
            "the answer text is longer than an answer may carry; nothing was typed",
        ));
    }
    let option_index = match input.key {
        Some(key) => Some(key.trim().parse::<u32>().map_err(|_| {
            reference_chat_scope(
                ScopeErrorCode::InvalidRequest,
                "the answer key is not an option of this prompt",
            )
        })?),
        None => None,
    };
    Ok(reference_types::ReferencePromptAnswer {
        option_index,
        option_indices: None,
        custom_text: input.text,
    })
}

/// `AgentPromptAnswer`: the person at the desktop answers the card they were shown. The answer
/// runs through the shared answer path inside the pane's one input queue, so a changed screen,
/// a replaced card or a conflicting answer is refused with nothing typed, and an identical retry
/// replays the receipt the first delivery produced, as on the phone.
pub(crate) async fn prompt_answer(
    state: &Arc<RemoteGatewayState>,
    session_id: String,
    prompt_id: String,
    screen_revision: String,
    answer: crate::daemon::protocol::AgentPromptAnswerInput,
    registry_id: Option<String>,
) -> Result<crate::scoped_contracts::DeliveryReceipt, ScopeError> {
    prompt_answer_under(
        state,
        session_id,
        prompt_id,
        screen_revision,
        answer,
        registry_id,
        None,
    )
    .await
}

pub(crate) async fn prompt_resolve_ambiguous(
    state: &Arc<RemoteGatewayState>,
    session_id: String,
    prompt_id: String,
    screen_revision: String,
) -> Result<(), ScopeError> {
    let Some(result) = on_pending_journal(state, move |journal| {
        crate::agent_control::pending_input::dismiss_ambiguous_for_screen(
            journal,
            &prompt_id,
            &session_id,
            &screen_revision,
            pending_now_secs(),
        )
    })
    .await
    else {
        return Err(reference_chat_scope(
            ScopeErrorCode::Unsupported,
            "ambiguous prompt resolution requires the daemon journal",
        ));
    };
    result.map_err(|error| reference_chat_scope(ScopeErrorCode::RequestConflict, error))
}

/// The phone route's answer, on the same strict delivery the desktop and the generic answer op use.
///
/// `target` is the route's own, provider session included: it names the pane the answer is typed
/// into and the receipt comes back stamped with it. `authorize` is the route's per-request
/// reauthorization and is asked before the claim, so a revoked device neither types nor learns
/// whether the card was already answered.
///
/// The card is recorded from this call's own reading of the pane, never from the payload: an answer
/// that arrives without a preceding read gets a durable row only for a card the screen really
/// shows, bound to the revision that reading produced. The payload's `screenRevision` is checked by
/// the shared answer path against that same fresh read, so a stale card is still refused.
///
/// The reader is the route's own, not one guessed from the pane: `registry_id` is what the caller
/// authenticated for this pane, so admission records the card that reader sees and the live write
/// re-detects under the same reader. An empty `registryId` stays a reader - the OmO arms support it
/// (`detect_card`, `of_agent("")`) - and is never replaced by a guessed agent, so a read and the
/// first answer to it can never resolve different readers for one card.
pub(super) async fn answer_reference_card(
    state: &Arc<RemoteGatewayState>,
    target: reference_types::ReferenceTargetRef,
    registry_id: Option<String>,
    request_id: String,
    payload: reference_types::ReferencePromptAnswerPayload,
    authorize: AsyncAuthorizer,
) -> Result<reference_input::ReferenceInputOutcome, ScopeError> {
    // A pane that is gone is refused before anything is read or claimed, as the observation this
    // route used to make refused it: the reader below is the caller's, so nothing else would ask.
    let session_id = target.target.backend_session_id.clone();
    live(state, &session_id).await?;
    // The reader this caller answers as, exactly as the read resolved it: never guessed from the
    // pane. A caller that named no registry id answers as the empty reader - the value the GET
    // and the old writer both used, which the OmO arms read (`detect_card`, `of_agent("")`) - and
    // an empty reader is carried through the write rather than replaced by a guessed family.
    let agent = registry_id.unwrap_or_default().trim().to_string();
    admit_answer_card_for_reader(state, &target, &agent, &payload.prompt_id).await?;
    deliver_durable_answer(
        state,
        DurableAnswer {
            target,
            prompt_id: payload.prompt_id,
            screen_revision: payload.screen_revision,
            answer: payload.answer,
            request_id,
            agent: Some(agent),
            authorize,
        },
        reference_chat_runtime(),
    )
    .await
}

/// [`prompt_answer`], delivering under `request_id` when the caller already committed one.
///
/// The desktop answers as the owner of this computer; the durable claim is the same one the generic
/// answer op takes, so both surfaces share one at-most-once decision per card.
pub(crate) async fn prompt_answer_under(
    state: &Arc<RemoteGatewayState>,
    session_id: String,
    prompt_id: String,
    screen_revision: String,
    answer: crate::daemon::protocol::AgentPromptAnswerInput,
    registry_id: Option<String>,
    claimed_request_id: Option<String>,
) -> Result<crate::scoped_contracts::DeliveryReceipt, ScopeError> {
    let owner_answer = crate::hub_runtime::panel_autonomy::owner_prompt_answer_of(
        &session_id,
        &prompt_id,
        answer.key.as_deref(),
    );
    let answer = reference_answer(answer)?;
    live(state, &session_id).await?;
    let observed = observe(state, &session_id).await?;
    let agent = registry_id
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty())
        .or_else(|| registry_agent(&observed));
    admit_answer_card(state, &session_id, &observed, &prompt_id).await?;
    let request_id =
        claimed_request_id.unwrap_or_else(|| format!("agent-prompt-{}", uuid::Uuid::new_v4()));
    let target = control_target(state, &session_id);
    let delivered = deliver_durable_answer(
        state,
        DurableAnswer {
            target,
            prompt_id,
            screen_revision,
            answer,
            request_id,
            agent,
            authorize: owner_authorized(),
        },
        reference_chat_runtime(),
    )
    .await;
    match delivered {
        Ok(reference_input::ReferenceInputOutcome::Accepted { receipt }) => {
            if let Some(answer) = owner_answer {
                ferryx_foundation::task::spawn(answer.recorded());
            }
            Ok(receipt)
        }
        Ok(reference_input::ReferenceInputOutcome::NotTyped { error }) => Err(error),
        Ok(reference_input::ReferenceInputOutcome::OutcomeUnknown { message, .. }) => Err(
            reference_chat_scope(ScopeErrorCode::OperationOutcomeUnknown, message),
        ),
        Err(error) => Err(error),
    }
}

struct ForwardFailure {
    code: String,
    message: String,
}

/// Overwrite a forwarded receipt's host id. List, read, wait, and events have no receipt.
fn stamp_remote_receipt_host(value: &mut serde_json::Value, host_id: &str) {
    if let Some(host) = value.pointer_mut("/receipt/target/hostId") {
        *host = serde_json::Value::String(host_id.to_string());
    }
}

pub(crate) fn forward_code(code: &str) -> String {
    match code {
        "PAIRED_HOST_CAPABILITY_UNAVAILABLE" => "UNSUPPORTED".into(),
        "SESSION_NOT_FOUND" | "SESSION_EXPIRED" => "NOT_FOUND".into(),
        other => other.to_string(),
    }
}

/// Forward one operation to a paired host. Executes once. An ambiguous transport error is
/// `OPERATION_OUTCOME_UNKNOWN` and is not issued again, even when the caller omitted a request id.
pub(crate) async fn forward_daemon(
    state: &Arc<RemoteGatewayState>,
    hosts: &crate::paired_host::service::PairedHostService,
    host_id: String,
    op: AgentControlOp,
    fence: Option<ferryx_agent_control_proto::fence::SupervisorFence>,
) -> crate::daemon::protocol::DaemonResponse {
    let failure = match forward_once(hosts, &host_id, op.clone(), fence).await {
        Ok(result) => {
            record_audit(state, AuditRecord::for_op("owner", &op, "OK"));
            return crate::daemon::protocol::DaemonResponse::AgentControlOk { result };
        }
        Err(failure) => failure,
    };
    record_audit(
        state,
        AuditRecord::for_op("owner", &op, failure.code.clone()),
    );
    crate::daemon::protocol::DaemonResponse::Error {
        message: failure.message,
        code: Some(failure.code),
        details: None,
    }
}

async fn forward_once(
    hosts: &crate::paired_host::service::PairedHostService,
    host_id: &str,
    op: AgentControlOp,
    fence: Option<ferryx_agent_control_proto::fence::SupervisorFence>,
) -> Result<serde_json::Value, ForwardFailure> {
    // A delivery to a host without causal receipts keeps its own code, so the supervisor holds
    // it as a missing capability instead of an untyped refusal.
    let delivery = matches!(op, AgentControlOp::Deliver { .. });
    let known = hosts.list().await.map_err(|error| ForwardFailure {
        // Nothing was sent yet, so this never claims the op may have been applied.
        code: "INVENTORY_INCOMPLETE".into(),
        message: format!(
            "the paired-host inventory could not be read: {} ({})",
            error.code, error.message
        ),
    })?;
    let host = match crate::cli::host_ref::resolve_host(&known, host_id) {
        Ok(host) => host,
        Err(miss) => {
            return Err(ForwardFailure {
                code: miss.code.into(),
                message: miss.message,
            })
        }
    };
    // A label or machine id reaches the same host; the receipt names it by its host id.
    let host_id = host.host_id.clone();
    let mutates = op.mutates();
    let request = crate::paired_host::client::OperationRequest {
        host_id: host.host_id,
        generation: host.generation,
        operation: crate::paired_host::client::Operation::AgentControl { op, fence },
    };
    // One round trip. MachineClient does not mint a new request id, and this function does not
    // call it again when the answer is ambiguous.
    match crate::paired_host::client::MachineClient::new()
        .execute(hosts, request)
        .await
    {
        Ok(response) => match response.result {
            crate::paired_host::client::OperationResult::AgentControl(mut value) => {
                // The remote daemon stamps its own reference host, which defaults to "local".
                // The receipt the caller sees names the paired host this forward was sent to.
                stamp_remote_receipt_host(&mut value, &host_id);
                if mutates {
                    crate::hub_runtime::mark_committed();
                }
                Ok(value)
            }
            _ => Err(ForwardFailure {
                code: "INTERNAL".into(),
                message: "the paired host answered a different operation".into(),
            }),
        },
        Err(error) if error.ambiguous || error.code == "OPERATION_OUTCOME_UNKNOWN" => {
            Err(ForwardFailure {
                code: "OPERATION_OUTCOME_UNKNOWN".into(),
                message: "the paired host may have applied the operation; it was not sent again"
                    .into(),
            })
        }
        Err(error) => {
            let code = error
                .machine_error
                .as_ref()
                .map(|machine| machine.code.as_str())
                .unwrap_or(error.code.as_str());
            Err(ForwardFailure {
                code: if delivery && code == "PAIRED_HOST_CAPABILITY_UNAVAILABLE" {
                    code.to_string()
                } else {
                    forward_code(code)
                },
                message: error
                    .machine_error
                    .as_ref()
                    .map(|machine| machine.message.clone())
                    .unwrap_or_else(|| {
                        format!(
                            "the paired host did not accept agent control ({})",
                            error.code
                        )
                    }),
            })
        }
    }
}

fn control_json(value: serde_json::Value) -> Response {
    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, "no-store")],
        Json(value),
    )
        .into_response()
}

fn control_finish(result: Result<serde_json::Value, ScopeError>) -> Response {
    match result {
        Ok(value) => control_json(value),
        Err(error) if control_wire_code(&error) == ferryx_agent_control_proto::SPAWN_LIMIT_CODE => {
            machine_error_with_details(
                StatusCode::CONFLICT,
                ferryx_agent_control_proto::SPAWN_LIMIT_CODE,
                &error.message,
                serde_json::Map::new(),
            )
        }
        // Any other agent-control code keeps its scope code's status and names itself.
        Err(error) if control_wire_code(&error) != reference_chat_wire_code(error.code) => {
            machine_error_with_details(
                reference_chat_status(error.code),
                control_wire_code(&error),
                &error.message,
                serde_json::Map::new(),
            )
        }
        Err(error) => reference_chat_refusal(&error),
    }
}

/// The machine error a refused supervisor fence answers with on the paired route.
fn fence_refusal(refusal: &ferryx_agent_control_proto::fence::FenceRefusal) -> Response {
    let status = match refusal {
        ferryx_agent_control_proto::fence::FenceRefusal::Invalid(_) => StatusCode::BAD_REQUEST,
        ferryx_agent_control_proto::fence::FenceRefusal::NotPersisted(_)
        | ferryx_agent_control_proto::fence::FenceRefusal::Unreadable(_) => {
            StatusCode::SERVICE_UNAVAILABLE
        }
        _ => StatusCode::CONFLICT,
    };
    machine_error_with_details(
        status,
        refusal.code(),
        &refusal.message(),
        serde_json::Map::new(),
    )
}

/// A paired send, answer or stop: a supervisor fence in the body is ratcheted before the
/// operation runs; a body without one is a person's or an older hub's and is never fenced.
async fn control_fenced(
    state: &Arc<RemoteGatewayState>,
    op: AgentControlOp,
    actor: &str,
    authorize: AsyncAuthorizer,
    fence: Option<u64>,
    account: Option<String>,
    supervisor_id: Option<String>,
) -> Response {
    let fence = match ferryx_agent_control_proto::fence::SupervisorFence::from_wire_for(
        fence,
        account,
        supervisor_id,
    ) {
        Ok(fence) => fence,
        Err(refusal) => return fence_refusal(&refusal),
    };
    if let Err(refusal) = admit_fence(state, &op, actor, fence.as_ref()).await {
        return fence_refusal(&refusal);
    }
    control_finish(handle_as_async(state, op, actor, Some(authorize)).await)
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct FenceBody {
    account: String,
    fence: u64,
    /// The bot whose lease raised the fence; absent = `default` (an older holder).
    #[serde(
        default,
        deserialize_with = "ferryx_agent_control_proto::fence::deserialize_optional_supervisor_id"
    )]
    supervisor_id: Option<String>,
}

/// `POST /api/v1/supervisor/fence`: a new lease holder raises this machine's fence for its
/// account before its first dispatch, so the previous holder's lower fence is refused here
/// from now on. A lower fence than the stored one is refused `STALE_SUPERVISOR_FENCE`.
pub(crate) async fn http_supervisor_fence(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: Result<Json<FenceBody>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let device = match http_machine_peer_async(&state, &headers, true).await {
        Ok(device) => device,
        Err(response) => return *response,
    };
    let Json(body) = match body {
        Ok(body) => body,
        Err(_) => {
            return reference_chat_error(
                ScopeErrorCode::InvalidRequest,
                "the fence body is not readable",
            )
        }
    };
    let fence = match ferryx_agent_control_proto::fence::SupervisorFence::from_wire_for(
        Some(body.fence),
        Some(body.account),
        body.supervisor_id,
    ) {
        Ok(Some(fence)) => fence,
        Ok(None) => {
            return reference_chat_error(ScopeErrorCode::InvalidRequest, "the fence is missing")
        }
        Err(refusal) => return fence_refusal(&refusal),
    };
    match state.supervisor_fence.admit_push(&fence).await {
        Ok(()) => {
            tracing::info!(device = %device.id, fence = fence.fence, supervisor = %fence.supervisor_id, "a supervisor lease holder raised this machine's fence");
            let max = state
                .supervisor_fence
                .max_for_bot(&fence.account, &fence.supervisor_id)
                .await;
            let mut answer = serde_json::json!({ "account": fence.account, "fence": max });
            if let Some(supervisor_id) = fence.peer_supervisor_id() {
                answer["supervisorId"] = serde_json::json!(supervisor_id);
            }
            control_json(answer)
        }
        Err(refusal) => fence_refusal(&refusal),
    }
}

#[allow(clippy::result_large_err)]
pub(crate) fn http_device(
    state: &RemoteGatewayState,
    headers: &HeaderMap,
    mutation: bool,
) -> Result<DeviceInfo, Response> {
    let token = extract_token(headers)
        .ok_or_else(|| reference_chat_error(ScopeErrorCode::Unauthorized, "missing auth token"))?;
    let device = state.auth_manager.validate_token(&token).map_err(|_| {
        reference_chat_error(ScopeErrorCode::Unauthorized, "invalid or revoked token")
    })?;
    authorize_http_device(state, device, mutation).map_err(|error| reference_chat_refusal(&error))
}

pub(crate) async fn http_device_async(
    state: &RemoteGatewayState,
    headers: &HeaderMap,
    mutation: bool,
) -> Result<DeviceInfo, Response> {
    let token = extract_token(headers)
        .ok_or_else(|| reference_chat_error(ScopeErrorCode::Unauthorized, "missing auth token"))?;
    let device = state
        .auth_manager
        .validate_token_async(&token)
        .await
        .map_err(|_| {
            reference_chat_error(ScopeErrorCode::Unauthorized, "invalid or revoked token")
        })?;
    authorize_http_device(state, device, mutation).map_err(|error| reference_chat_refusal(&error))
}

fn authorize_http_device(
    state: &RemoteGatewayState,
    device: DeviceInfo,
    mutation: bool,
) -> Result<DeviceInfo, ScopeError> {
    authorize_agent_control(
        &device,
        mutation,
        state.agent_control_policy.permits(&device.id),
    )?;
    Ok(device)
}

/// [`http_device`] for the same-account machine-to-machine supervisor routes only (checkpoint,
/// release-to, observe, forwarded supervisor requests and fence pushes). A device the account
/// service vouched is an enrolled machine of this account ([`DeviceInfo::account_machine_id`],
/// set from the sealed grant offer) is not governed by the per-machine agent-control switch
/// or its allowlist; scope, permission and an explicit exclusion still apply. Every other
/// device, a phone or the web app included, follows [`http_device`] exactly. The refusal is
/// boxed: a `Response` is large, and callers return it as `*response`.
pub(crate) fn http_machine_peer(
    state: &RemoteGatewayState,
    headers: &HeaderMap,
    mutation: bool,
) -> Result<DeviceInfo, Box<Response>> {
    let token = extract_token(headers).ok_or_else(|| {
        Box::new(reference_chat_error(
            ScopeErrorCode::Unauthorized,
            "missing auth token",
        ))
    })?;
    let device = state.auth_manager.validate_token(&token).map_err(|_| {
        Box::new(reference_chat_error(
            ScopeErrorCode::Unauthorized,
            "invalid or revoked token",
        ))
    })?;
    authorize_http_machine_peer(state, device, mutation)
}

pub(crate) async fn http_machine_peer_async(
    state: &RemoteGatewayState,
    headers: &HeaderMap,
    mutation: bool,
) -> Result<DeviceInfo, Box<Response>> {
    let token = extract_token(headers).ok_or_else(|| {
        Box::new(reference_chat_error(
            ScopeErrorCode::Unauthorized,
            "missing auth token",
        ))
    })?;
    let device = state
        .auth_manager
        .validate_token_async(&token)
        .await
        .map_err(|_| {
            Box::new(reference_chat_error(
                ScopeErrorCode::Unauthorized,
                "invalid or revoked token",
            ))
        })?;
    authorize_http_machine_peer(state, device, mutation)
}

/// Whether agent control admits `device` on the same-account machine-to-machine surfaces
/// ([`http_machine_peer`] and the owner frames of the machine events socket): an enrolled
/// machine of this account ([`DeviceInfo::account_machine_id`]) unless the owner excluded it by
/// name, every other device by the switch and its allowlist.
pub(crate) fn machine_peer_permitted(
    policy: &crate::agent_control::policy::AgentControlPolicy,
    device: &DeviceInfo,
) -> bool {
    if device.account_machine_id.is_some() {
        !policy.excludes(&device.id)
    } else {
        policy.permits(&device.id)
    }
}

/// The refusal of a grant that lacks the account's same-machine mark, marked so a machine of the
/// account redeems one grant that carries it and asks again (`HolderLink::repair_refused`).
pub(crate) fn unvouched_grant_refusal(message: &str) -> Response {
    let mut details = serde_json::Map::new();
    details.insert(
        ferryx_agent_control_proto::policy::REFUSAL_DETAIL.into(),
        ferryx_agent_control_proto::policy::AGENT_CONTROL_REFUSAL.into(),
    );
    machine_error_with_details(StatusCode::FORBIDDEN, "FORBIDDEN", message, details)
}

fn authorize_http_machine_peer(
    state: &RemoteGatewayState,
    device: DeviceInfo,
    mutation: bool,
) -> Result<DeviceInfo, Box<Response>> {
    let allowed = machine_peer_permitted(&state.agent_control_policy, &device);
    // A grant without the account's same-machine mark refused only by the switch (or its
    // allowlist) is marked with a fixed detail a standby keys its grant repair on, so neither
    // the supervisor's own FORBIDDEN outcomes nor a permission refusal triggers it. An explicit
    // exclusion is never marked: a fresh grant would be a new, unexcluded device.
    let repairable = device.account_machine_id.is_none()
        && !state.agent_control_policy.excludes(&device.id)
        && authorize_agent_control(&device, mutation, true).is_ok();
    authorize_agent_control(&device, mutation, allowed).map_err(|error| {
        if repairable && !allowed {
            Box::new(unvouched_grant_refusal(&error.message))
        } else {
            Box::new(reference_chat_refusal(&error))
        }
    })?;
    Ok(device)
}

fn http_reauthorize(state: &Arc<RemoteGatewayState>, headers: &HeaderMap) -> AsyncAuthorizer {
    let token = extract_token(headers);
    let auth = Arc::clone(&state.auth_manager);
    let policy = Arc::clone(&state.agent_control_policy);
    Arc::new(reference_input::AsyncReferenceAuthorizer(move || {
        let token = token.clone();
        let auth = Arc::clone(&auth);
        let policy = Arc::clone(&policy);
        async move {
            let token = token.ok_or_else(|| {
                reference_chat_scope(ScopeErrorCode::Unauthorized, "the caller's token is gone")
            })?;
            let device = auth.validate_token_async(&token).await.map_err(|_| {
                reference_chat_scope(
                    ScopeErrorCode::Unauthorized,
                    "the caller's device is no longer authorized",
                )
            })?;
            authorize_agent_control(&device, true, policy.permits(&device.id))
        }
    }))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EventsQuery {
    #[serde(default)]
    after: u64,
    #[serde(default)]
    instance: Option<String>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct WaitQuery {
    until: String,
    #[serde(default)]
    after: u64,
    #[serde(default)]
    instance: Option<String>,
    timeout_ms: u64,
    #[serde(default)]
    revision: Option<String>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SendBody {
    text: String,
    #[serde(default)]
    request_id: Option<String>,
    /// Present on a delivery: send, then wait up to this long for this request's turn start.
    #[serde(default)]
    observe_ms: Option<u64>,
    /// A supervisor's lease fence and its account; absent on a person's send.
    #[serde(default)]
    supervisor_fence: Option<u64>,
    #[serde(default)]
    supervisor_account: Option<String>,
    /// The bot whose lease issued the fence; absent = `default`.
    #[serde(
        default,
        deserialize_with = "ferryx_agent_control_proto::fence::deserialize_optional_supervisor_id"
    )]
    supervisor_id: Option<String>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AnswerBody {
    prompt_id: String,
    screen_revision: String,
    answer: crate::remote::reference_chat::types::ReferencePromptAnswer,
    #[serde(default)]
    request_id: Option<String>,
    #[serde(default)]
    supervisor_fence: Option<u64>,
    #[serde(default)]
    supervisor_account: Option<String>,
    /// The bot whose lease issued the fence; absent = `default`.
    #[serde(
        default,
        deserialize_with = "ferryx_agent_control_proto::fence::deserialize_optional_supervisor_id"
    )]
    supervisor_id: Option<String>,
}

#[derive(serde::Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StopBody {
    #[serde(default)]
    request_id: Option<String>,
    #[serde(default)]
    supervisor_fence: Option<u64>,
    #[serde(default)]
    supervisor_account: Option<String>,
    /// The bot whose lease issued the fence; absent = `default`.
    #[serde(
        default,
        deserialize_with = "ferryx_agent_control_proto::fence::deserialize_optional_supervisor_id"
    )]
    supervisor_id: Option<String>,
}

fn query_error(rejection: QueryRejection) -> Response {
    reference_chat_error(
        ScopeErrorCode::InvalidRequest,
        format!("the query is not readable: {rejection}"),
    )
}

pub(crate) async fn http_sessions(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = http_device_async(&state, &headers, false).await {
        return response;
    }
    control_finish(handle(&state, AgentControlOp::List).await)
}

pub(crate) async fn http_session(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    AxumPath(session_id): AxumPath<String>,
) -> Response {
    if let Err(response) = http_device_async(&state, &headers, false).await {
        return response;
    }
    control_finish(handle(&state, AgentControlOp::Read { session_id }).await)
}

pub(crate) async fn http_events(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    query: Result<Query<EventsQuery>, QueryRejection>,
) -> Response {
    if let Err(response) = http_device_async(&state, &headers, false).await {
        return response;
    }
    let query = match query {
        Ok(Query(query)) => query,
        Err(rejection) => return query_error(rejection),
    };
    control_finish(
        handle(
            &state,
            AgentControlOp::Events {
                instance: query.instance,
                after: query.after,
            },
        )
        .await,
    )
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AckRequestBody {
    #[serde(default)]
    expected_episode: Option<String>,
}

pub(crate) async fn http_ack(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    AxumPath(session_id): AxumPath<String>,
    body: axum::body::Bytes,
) -> Response {
    let device = match http_device_async(&state, &headers, true).await {
        Ok(device) => device,
        Err(response) => return response,
    };
    let expected_episode = if body.is_empty() {
        None
    } else {
        match serde_json::from_slice::<AckRequestBody>(&body) {
            Ok(body) => body.expected_episode,
            Err(error) => {
                return (axum::http::StatusCode::BAD_REQUEST, error.to_string()).into_response()
            }
        }
    };
    control_finish(
        handle_as(
            &state,
            AgentControlOp::Acknowledge {
                session_id,
                expected_episode,
            },
            &device.id,
            None,
        )
        .await,
    )
}

pub(crate) async fn http_wait(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    AxumPath(session_id): AxumPath<String>,
    query: Result<Query<WaitQuery>, QueryRejection>,
) -> Response {
    if let Err(response) = http_device_async(&state, &headers, false).await {
        return response;
    }
    let query = match query {
        Ok(Query(query)) => query,
        Err(rejection) => return query_error(rejection),
    };
    control_finish(
        handle(
            &state,
            AgentControlOp::Wait {
                session_id,
                until: query.until,
                instance: query.instance,
                after_revision: query.revision,
                after: query.after,
                timeout_ms: query.timeout_ms,
            },
        )
        .await,
    )
}

pub(crate) async fn http_send(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    AxumPath(session_id): AxumPath<String>,
    body: Result<Json<SendBody>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let device = match http_device_async(&state, &headers, true).await {
        Ok(device) => device,
        Err(response) => return response,
    };
    let Json(body) = match body {
        Ok(body) => body,
        Err(_) => {
            return reference_chat_error(
                ScopeErrorCode::InvalidRequest,
                "the send body is not readable",
            )
        }
    };
    let authorize = http_reauthorize(&state, &headers);
    let op = match (body.observe_ms, body.request_id) {
        (Some(observe_ms), Some(request_id)) => AgentControlOp::Deliver {
            session_id,
            text: body.text,
            request_id,
            observe_ms,
        },
        (Some(_), None) => {
            return reference_chat_error(
                ScopeErrorCode::InvalidRequest,
                "a delivery needs its request id",
            )
        }
        (None, request_id) => AgentControlOp::Send {
            session_id,
            text: body.text,
            request_id,
        },
    };
    control_fenced(
        &state,
        op,
        &device.id,
        authorize,
        body.supervisor_fence,
        body.supervisor_account,
        body.supervisor_id,
    )
    .await
}

/// `POST /api/v1/agent-control/team/{opName}`: one team-machine operation, its payload's
/// camelCase fields as the body (what `paired_host::client` sends). The agent-control switch
/// governs every one of them but `ask` (A7); device scope and permission always apply.
// Mounted by `remote::server`'s router, which is outside this change.
#[allow(dead_code)]
pub(crate) async fn http_team(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    AxumPath(op_name): AxumPath<String>,
    body: Result<Json<serde_json::Value>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Ok(Json(mut body)) = body else {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "the team operation body is not readable",
        );
    };
    let Some(fields) = body.as_object_mut() else {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "the team operation body is not an object",
        );
    };
    let fence = fields
        .remove("supervisorFence")
        .and_then(|value| value.as_u64());
    let account = fields
        .remove("supervisorAccount")
        .and_then(|value| value.as_str().map(str::to_string));
    let supervisor_id = match fields.remove("supervisorId") {
        None => None,
        Some(value) => {
            match ferryx_agent_control_proto::fence::deserialize_optional_supervisor_id(value) {
                Ok(id) => id,
                Err(error) => {
                    return reference_chat_error(
                        ScopeErrorCode::InvalidRequest,
                        format!("invalid supervisorId: {error}"),
                    )
                }
            }
        }
    };
    fields.insert("op".into(), serde_json::json!(op_name));
    let op = match serde_json::from_value::<AgentControlOp>(body) {
        Ok(op)
            if op
                .team_machine_op()
                .is_some_and(|team| team.op_name() == op_name) =>
        {
            op
        }
        _ => {
            return reference_chat_error(
                ScopeErrorCode::InvalidRequest,
                "no team operation matches this body",
            )
        }
    };
    let Some(token) = extract_token(&headers) else {
        return reference_chat_error(ScopeErrorCode::Unauthorized, "missing auth token");
    };
    let Ok(device) = state.auth_manager.validate_token_async(&token).await else {
        return reference_chat_error(ScopeErrorCode::Unauthorized, "invalid or revoked token");
    };
    if let Err(error) = policy::authorize_agent_control_op(
        &device,
        &op,
        state.agent_control_policy.permits(&device.id),
    ) {
        return reference_chat_refusal(&error);
    }
    let auth = Arc::clone(&state.auth_manager);
    let switch = Arc::clone(&state.agent_control_policy);
    let checked = op.clone();
    let authorize: AsyncAuthorizer =
        Arc::new(reference_input::AsyncReferenceAuthorizer(move || {
            let token = token.clone();
            let auth = Arc::clone(&auth);
            let switch = Arc::clone(&switch);
            let checked = checked.clone();
            async move {
                let device = auth.validate_token_async(&token).await.map_err(|_| {
                    reference_chat_scope(
                        ScopeErrorCode::Unauthorized,
                        "the caller's device is no longer authorized",
                    )
                })?;
                policy::authorize_agent_control_op(&device, &checked, switch.permits(&device.id))
            }
        }));
    control_fenced(
        &state,
        op,
        &device.id,
        authorize,
        fence,
        account,
        supervisor_id,
    )
    .await
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SpawnBody {
    agent: String,
    cwd: String,
    #[serde(default)]
    workspace_id: Option<String>,
    #[serde(default)]
    parent_session_id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    prompt: Option<String>,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    request_id: String,
    #[serde(default)]
    supervisor_fence: Option<u64>,
    #[serde(default)]
    supervisor_account: Option<String>,
    /// The bot whose lease issued the fence; absent = `default`.
    #[serde(
        default,
        deserialize_with = "ferryx_agent_control_proto::fence::deserialize_optional_supervisor_id"
    )]
    supervisor_id: Option<String>,
}

/// `POST /api/v1/agent-control/spawn`: open an agent pane on this machine, optionally as the
/// child of one of its panes.
pub(crate) async fn http_spawn(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: Result<Json<SpawnBody>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let device = match http_device_async(&state, &headers, true).await {
        Ok(device) => device,
        Err(response) => return response,
    };
    let Json(body) = match body {
        Ok(body) => body,
        Err(_) => {
            return reference_chat_error(
                ScopeErrorCode::InvalidRequest,
                "the spawn body is not readable",
            )
        }
    };
    let authorize = http_reauthorize(&state, &headers);
    control_fenced(
        &state,
        AgentControlOp::Spawn {
            agent: body.agent,
            cwd: body.cwd,
            workspace_id: body.workspace_id,
            parent_session_id: body.parent_session_id,
            name: body.name,
            prompt: body.prompt,
            command: body.command,
            args: body.args,
            request_id: body.request_id,
        },
        &device.id,
        authorize,
        body.supervisor_fence,
        body.supervisor_account,
        body.supervisor_id,
    )
    .await
}

pub(crate) async fn http_answer(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    AxumPath(session_id): AxumPath<String>,
    body: Result<Json<AnswerBody>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let device = match http_device_async(&state, &headers, true).await {
        Ok(device) => device,
        Err(response) => return response,
    };
    let Json(body) = match body {
        Ok(body) => body,
        Err(_) => {
            return reference_chat_error(
                ScopeErrorCode::InvalidRequest,
                "the answer body is not readable",
            )
        }
    };
    let authorize = http_reauthorize(&state, &headers);
    control_fenced(
        &state,
        AgentControlOp::Answer {
            session_id,
            prompt_id: body.prompt_id,
            screen_revision: body.screen_revision,
            answer: body.answer,
            request_id: body.request_id,
        },
        &device.id,
        authorize,
        body.supervisor_fence,
        body.supervisor_account,
        body.supervisor_id,
    )
    .await
}

pub(crate) async fn http_stop(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    AxumPath(session_id): AxumPath<String>,
    body: axum::body::Bytes,
) -> Response {
    let device = match http_device_async(&state, &headers, true).await {
        Ok(device) => device,
        Err(response) => return response,
    };
    stop_session(&state, &headers, &device, None, session_id, body).await
}

/// The agent-control `Stop` for one pane, as one authorized device. `host_id` is the paired
/// computer that owns the pane, or `None` for this one.
async fn stop_session(
    state: &Arc<RemoteGatewayState>,
    headers: &HeaderMap,
    device: &DeviceInfo,
    host_id: Option<String>,
    session_id: String,
    body: axum::body::Bytes,
) -> Response {
    let body = if body.is_empty() {
        StopBody::default()
    } else {
        match serde_json::from_slice::<StopBody>(&body) {
            Ok(body) => body,
            Err(_) => {
                return reference_chat_error(
                    ScopeErrorCode::InvalidRequest,
                    "the stop body is not readable",
                )
            }
        }
    };
    let op = AgentControlOp::Stop {
        session_id,
        request_id: body.request_id,
    };
    control_ref_op(
        state,
        headers,
        device,
        host_id,
        op,
        body.supervisor_fence,
        body.supervisor_account,
        body.supervisor_id,
    )
    .await
}

/// One op for one authorized device: in-process for a pane on this computer, else forwarded to
/// the paired computer that owns it through the same paired-host forward the daemon's
/// `AgentControl { host_id: Some(..) }` request uses. A supervisor fence in the body is
/// ratcheted here before a local op runs, and carried to the paired computer, which ratchets it
/// before its op runs; a body without one is a person's or an older hub's and is never fenced.
async fn control_ref_op(
    state: &Arc<RemoteGatewayState>,
    headers: &HeaderMap,
    device: &DeviceInfo,
    host_id: Option<String>,
    op: AgentControlOp,
    fence: Option<u64>,
    account: Option<String>,
    supervisor_id: Option<String>,
) -> Response {
    let authorize = http_reauthorize(state, headers);
    match host_id {
        None => {
            control_fenced(
                state,
                op,
                &device.id,
                authorize,
                fence,
                account,
                supervisor_id,
            )
            .await
        }
        Some(host_id) => {
            let fence = match ferryx_agent_control_proto::fence::SupervisorFence::from_wire_for(
                fence,
                account,
                supervisor_id,
            ) {
                Ok(fence) => fence,
                Err(refusal) => return fence_refusal(&refusal),
            };
            control_finish(forward_as(state, host_id, op, &device.id, authorize, fence).await)
        }
    }
}

/// Forward one input op for a paired computer's pane, in-process, as one authorized device.
///
/// The device is re-authorized right before the forward and the call is audited once under its
/// id (the daemon's own owner-socket forward is not on this path, so there is no second line or
/// second `supervisor_changed`). The forward executes once: a lost answer is
/// `OPERATION_OUTCOME_UNKNOWN` and is never sent again. The request id is minted here when the
/// caller sent none. An owner answer joins this computer's answer history, looked up under the
/// paired host's session refs only.
async fn forward_as(
    state: &Arc<RemoteGatewayState>,
    host_id: String,
    mut op: AgentControlOp,
    actor: &str,
    authorize: AsyncAuthorizer,
    fence: Option<ferryx_agent_control_proto::fence::SupervisorFence>,
) -> Result<serde_json::Value, ScopeError> {
    match &mut op {
        AgentControlOp::Stop { request_id, .. } | AgentControlOp::Answer { request_id, .. } => {
            *request_id = Some(request_id_or_new(request_id.take()));
        }
        _ => {}
    }
    let owner_answer = crate::hub_runtime::panel_autonomy::forwarded_owner_answer_of(&host_id, &op);
    forward_with(state, host_id, op, actor, authorize, fence, owner_answer).await
}

/// The forward itself, with the owner answer to record already claimed (so it can be tested
/// against an autonomy service of its own instead of the process-wide one). The answer is
/// recorded only when the paired host accepted the op.
async fn forward_with(
    state: &Arc<RemoteGatewayState>,
    host_id: String,
    op: AgentControlOp,
    actor: &str,
    authorize: AsyncAuthorizer,
    fence: Option<ferryx_agent_control_proto::fence::SupervisorFence>,
    owner_answer: Option<crate::hub_runtime::panel_autonomy::PendingOwnerAnswer>,
) -> Result<serde_json::Value, ScopeError> {
    let result = match authorize.authorize().await {
        Err(error) => Err(error),
        Ok(()) => match state.paired_hosts() {
            None => Err(reference_chat_scope(
                ScopeErrorCode::InventoryIncomplete,
                "this computer has no paired-host service",
            )),
            Some(hosts) => forward_once(&hosts, &host_id, op.clone(), fence)
                .await
                .map_err(|failure| {
                    if failure.code == ferryx_agent_control_proto::SPAWN_LIMIT_CODE {
                        spawn_limit(failure.message)
                    } else if let Some(wire) = detail_wire_code(&failure.code) {
                        coded(forward_scope_code(&failure.code), wire, failure.message)
                    } else {
                        reference_chat_scope(forward_scope_code(&failure.code), failure.message)
                    }
                }),
        },
    };
    if let (Ok(_), Some(answer)) = (&result, owner_answer) {
        ferryx_foundation::task::spawn(answer.recorded());
    }
    record_audit(
        state,
        AuditRecord::for_op(
            actor,
            &op,
            match &result {
                Ok(_) => "OK".to_string(),
                Err(error) => control_wire_code(error).to_string(),
            },
        ),
    );
    result
}

/// The phone-facing code for a failed forward. The paired computer's own refusals keep their
/// typed code (stale screen, provider owned, not found...). Its credential or reachability
/// failures are this computer's unavailable service, never a 401/403 about the phone's token.
/// Anything unrecognised after the request left may have been applied, so it is outcome-unknown.
fn forward_scope_code(code: &str) -> ScopeErrorCode {
    match code {
        "INVALID_REQUEST" => ScopeErrorCode::InvalidRequest,
        "NOT_FOUND" => ScopeErrorCode::NotFound,
        "TARGET_EXPIRED" => ScopeErrorCode::TargetExpired,
        "CONTROL_CONFLICT" => ScopeErrorCode::ControlConflict,
        "REQUEST_CONFLICT" => ScopeErrorCode::RequestConflict,
        "PROVIDER_OWNED" => ScopeErrorCode::ProviderOwned,
        "UNSUPPORTED" | "PAIRED_HOST_CAPABILITY_UNAVAILABLE" | "AGENT_NOT_INSTALLED" => {
            ScopeErrorCode::Unsupported
        }
        // The paired host refused before it opened a pane: nothing ran there.
        "DAEMON_DRAINING" | "DAEMON_RETIRING" | "HANDOVER_BUSY" | "SPAWN_FAILED" => {
            ScopeErrorCode::InventoryIncomplete
        }
        "PAYLOAD_TOO_LARGE" => ScopeErrorCode::PayloadTooLarge,
        "CAPTURE_UNSUPPORTED" => ScopeErrorCode::CaptureUnsupported,
        "INVENTORY_INCOMPLETE"
        | "UNAUTHORIZED"
        | "FORBIDDEN"
        | "MACHINE_ACCESS_REQUIRED"
        | "REPAIR_REQUIRED"
        | "HOST_UNAVAILABLE"
        | "PERMISSION_DENIED"
        | "RATE_LIMITED"
        | "MACHINE_SERVICE_UNAVAILABLE"
        | "PAIRED_HOST_STALE_GENERATION"
        | "PAIRED_HOST_WRONG_MACHINE"
        | "PAIRED_HOST_REDIRECT_REJECTED" => ScopeErrorCode::InventoryIncomplete,
        _ => ScopeErrorCode::OperationOutcomeUnknown,
    }
}

/// A `<hostId>:<backendSessionId>` handle split for agent control: the paired host that owns the
/// pane (`None` when it is on this computer) and the backend session id. A handle for another
/// computer is never typed into a local pane that happens to share the backend id; it is
/// forwarded to that computer. `local_host_id` is this machine's configured id; the literal
/// `local` always names this machine.
pub(crate) fn agent_target(
    session_ref: &str,
    local_host_id: &str,
) -> Result<(Option<String>, String), ScopeError> {
    let parsed = ferryx_hub_proto::supervisor::panel_contract::SessionRef::parse(session_ref)
        .map_err(|error| reference_chat_scope(ScopeErrorCode::InvalidRequest, error.to_string()))?;
    let host = parsed.host_id();
    let host_id = (host != ferryx_hub_proto::agent_control::LOCAL_HOST_ID && host != local_host_id)
        .then(|| host.to_owned());
    Ok((host_id, parsed.backend_session_id().to_owned()))
}

/// `POST /api/v1/sessions/{sessionRef}/stop`: the provider's interrupt key, straight to agent
/// control. The hub and the engine are not on this path, so it works while either is down.
pub(crate) async fn http_session_ref_stop(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    AxumPath(session_ref): AxumPath<String>,
    body: axum::body::Bytes,
) -> Response {
    let device = match http_device_async(&state, &headers, true).await {
        Ok(device) => device,
        Err(response) => return response,
    };
    let (host_id, session_id) =
        match agent_target(&session_ref, &reference_files::reference_host_id()) {
            Ok(target) => target,
            Err(error) => return reference_chat_refusal(&error),
        };
    stop_session(&state, &headers, &device, host_id, session_id, body).await
}

/// `POST /api/v1/supervisor/decisions/{sessionRef}/answer` body: the owner's tap on one option.
/// `screenRevision` is the stale guard; the screen is re-read before any key is typed.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct DecisionAnswerBody {
    prompt_id: String,
    screen_revision: String,
    option_index: u32,
    #[serde(default)]
    request_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "ferryx_agent_control_proto::fence::deserialize_present_supervisor_id"
    )]
    supervisor_id: Option<String>,
}

/// The agent-control answer an owner's decision tap becomes: exactly one option, no gate.
pub(crate) fn decision_answer_op(session_id: String, body: DecisionAnswerBody) -> AgentControlOp {
    AgentControlOp::Answer {
        session_id,
        prompt_id: body.prompt_id,
        screen_revision: body.screen_revision,
        answer: reference_types::ReferencePromptAnswer {
            option_index: Some(body.option_index),
            ..Default::default()
        },
        request_id: body.request_id,
    }
}

pub(crate) async fn http_decision_answer(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    AxumPath(session_ref): AxumPath<String>,
    axum::extract::Query(query): axum::extract::Query<std::collections::HashMap<String, String>>,
    body: Result<Json<DecisionAnswerBody>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let device = match http_device_async(&state, &headers, true).await {
        Ok(device) => device,
        Err(response) => return response,
    };
    let Json(body) = match body {
        Ok(body) => body,
        Err(_) => {
            return reference_chat_error(
                ScopeErrorCode::InvalidRequest,
                "the body must be {promptId, screenRevision, optionIndex}",
            )
        }
    };
    let card = body
        .prompt_id
        .starts_with(ferryx_hub_proto::supervisor::recovery::CARD_PREFIX);
    #[cfg(feature = "hub")]
    {
        let supervisor_id = match crate::remote::supervisor_api::merge_bot_ids(
            query.get("supervisorId").cloned(),
            body.supervisor_id.clone(),
        ) {
            Ok(supervisor_id) => supervisor_id,
            Err(response) => return response,
        };
        let supervisor_id = supervisor_id.as_deref();
        if card || supervisor_id.is_some() {
            if let Err(response) = crate::remote::supervisor_api::require_hosted_bot_http(
                &state,
                supervisor_id,
                crate::hub_runtime::AbsentBot::Hosted,
            )
            .await
            {
                return response;
            }
        }
    }
    #[cfg(not(feature = "hub"))]
    let _ = &query;
    // A recovery card belongs to the scheduler, whichever computer its session is on, so it
    // is answered before the session ref is required to be local.
    if card {
        let op = decision_answer_op(session_ref.clone(), body);
        let result = recovery_card_answer(&op).await.unwrap_or_else(|| {
            Err(reference_chat_scope(
                ScopeErrorCode::NotFound,
                "that recovery card is no longer open",
            ))
        });
        record_audit(
            &state,
            AuditRecord::for_op(
                &device.id,
                &op,
                match &result {
                    Ok(_) => "OK".to_string(),
                    Err(error) => reference_chat_wire_code(error.code).to_string(),
                },
            ),
        );
        return control_finish(result);
    }
    let (host_id, session_id) =
        match agent_target(&session_ref, &reference_files::reference_host_id()) {
            Ok(target) => target,
            Err(error) => return reference_chat_refusal(&error),
        };
    control_ref_op(
        &state,
        &headers,
        &device,
        host_id,
        decision_answer_op(session_id, body),
        None,
        None,
        None,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "hub")]
    mod durable_tests {
        use super::*;
        include!("agent_control_service_durable_tests.rs");
    }
    include!("agent_control_service_order_tests.rs");
    use crate::remote::backend::RemoteSessionBackend as _;
    use crate::remote::reference_chat::types::ReferencePromptAnswer;

    #[test]
    fn a_multi_select_card_has_no_desktop_view_and_a_single_choice_card_does() {
        let multi = reference_prompts::detect_reference_prompt(
            "claude",
            include_str!("../../../crates/ferryx-remote-chat/src/fixtures/claude/prompt/question-tabs-multiselect.screen"),
        )
        .expect("the multi-select fixture is a card");
        assert!(multi.multi_select);
        assert!(prompt_view(&multi, "rev".into()).is_none());

        let single = reference_prompts::detect_reference_prompt(
            "claude",
            include_str!(
                "../../../crates/ferryx-remote-chat/src/fixtures/claude/prompt/question.screen"
            ),
        )
        .expect("the question fixture is a card");
        assert!(!single.multi_select);
        assert!(prompt_view(&single, "rev".into()).is_some());
    }
    #[test]
    fn a_session_ref_names_this_computer_or_the_paired_host_that_owns_the_pane() {
        assert_eq!(
            agent_target("local:pane-1", "studio").unwrap(),
            (None, "pane-1".into())
        );
        assert_eq!(
            agent_target("studio:pane-1", "studio").unwrap(),
            (None, "pane-1".into()),
            "this machine's configured host id names it too"
        );
        assert_eq!(
            agent_target("omarchy:pane:1", "studio").unwrap(),
            (Some("omarchy".into()), "pane:1".into()),
            "another computer's pane is forwarded to that computer, never typed into a local pane"
        );
        for bad in ["nohost", ":pane-1", "studio:", ""] {
            assert_eq!(
                agent_target(bad, "studio").unwrap_err().code,
                ScopeErrorCode::InvalidRequest,
                "{bad}"
            );
        }
    }

    #[test]
    fn a_decision_tap_is_exactly_one_option_with_the_stale_guard() {
        let body: DecisionAnswerBody = serde_json::from_value(serde_json::json!({
            "promptId": "p1", "screenRevision": "rev-3", "optionIndex": 1
        }))
        .unwrap();
        let AgentControlOp::Answer {
            session_id,
            prompt_id,
            screen_revision,
            answer,
            request_id,
        } = decision_answer_op("pane-1".into(), body)
        else {
            panic!("a decision tap is an answer");
        };
        assert_eq!(
            (
                session_id.as_str(),
                prompt_id.as_str(),
                screen_revision.as_str()
            ),
            ("pane-1", "p1", "rev-3")
        );
        assert_eq!(answer.option_index, Some(1));
        assert!(answer.is_single_choice());
        assert_eq!(request_id, None);
        for bad in [
            serde_json::json!({"promptId": "p", "optionIndex": 0}),
            serde_json::json!({"promptId": "p", "screenRevision": "r"}),
            serde_json::json!({"promptId": "p", "screenRevision": "r", "optionIndex": 0, "customText": "x"}),
        ] {
            assert!(
                serde_json::from_value::<DecisionAnswerBody>(bad.clone()).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn a_forward_failure_never_reaches_the_phone_as_its_own_401_and_unknown_is_outcome_unknown() {
        for code in [
            "UNAUTHORIZED",
            "FORBIDDEN",
            "MACHINE_ACCESS_REQUIRED",
            "REPAIR_REQUIRED",
            "HOST_UNAVAILABLE",
        ] {
            assert_eq!(
                forward_scope_code(code),
                ScopeErrorCode::InventoryIncomplete,
                "{code}"
            );
        }
        assert_eq!(
            forward_scope_code("REQUEST_CONFLICT"),
            ScopeErrorCode::RequestConflict
        );
        assert_eq!(
            forward_scope_code("PROVIDER_OWNED"),
            ScopeErrorCode::ProviderOwned
        );
        assert_eq!(forward_scope_code("NOT_FOUND"), ScopeErrorCode::NotFound);
        assert_eq!(
            forward_scope_code("OPERATION_OUTCOME_UNKNOWN"),
            ScopeErrorCode::OperationOutcomeUnknown
        );
        assert_eq!(
            forward_scope_code("PAIRED_HOST_INVALID_RESPONSE"),
            ScopeErrorCode::OperationOutcomeUnknown
        );
    }

    #[tokio::test]
    async fn a_forward_is_re_authorized_audited_once_under_the_device_and_mints_an_id_even_when_refused(
    ) {
        let (_backend, state) = pane("agent-control-forward-auth", CLAUDE_APPROVAL);
        let refuse: AsyncAuthorizer = Arc::new(|| -> Result<(), ScopeError> {
            Err(reference_chat_scope(
                ScopeErrorCode::Unauthorized,
                "the caller's device is no longer authorized",
            ))
        });
        let before = state.agent_control_audit.recent().len();

        let error = forward_as(
            &state,
            "omarchy".into(),
            AgentControlOp::Stop {
                session_id: "pane-9".into(),
                request_id: None,
            },
            "device-1",
            refuse,
            None,
        )
        .await
        .expect_err("the second authorization check refuses");

        assert_eq!(error.code, ScopeErrorCode::Unauthorized);
        let audit = state.agent_control_audit.recent();
        assert_eq!(audit.len(), before + 1, "exactly one audit line: {audit:?}");
        let line = audit.last().unwrap();
        assert_eq!(
            (
                line.device_id.as_str(),
                line.op.as_str(),
                line.code.as_str()
            ),
            ("device-1", "stop", "UNAUTHORIZED")
        );
        assert!(
            line.request_id.is_some(),
            "a stop with no request id gets one before it is forwarded"
        );
    }

    /// A fake paired host that advertises agent control and serves `extra`, paired through the
    /// real service and reached only over the end-to-end encrypted relay.
    async fn fake_paired_host(
        extra: axum::Router,
    ) -> (
        tempfile::TempDir,
        crate::paired_host::service::PairedHostService,
        crate::paired_host::inventory::HostView,
        crate::paired_host::test_e2e_relay::MockE2eRelay,
    ) {
        use axum::routing::get;
        let root = ferryx_foundation::blocking::run_blocking(|| Ok(tempfile::tempdir().unwrap()))
            .await
            .unwrap();
        let gateway = axum::Router::new()
            .route(
                "/api/v1/capabilities",
                get(|| async {
                    axum::Json(serde_json::json!({"apiVersion":1,"machineId":"a","daemonEpoch":"1","platform":"linux","accessScope":"machine","permission":"control","capabilities":["directoryBrowseV1","machineWorkspaceV1","agentControlRemoteV1"],"limits":{"directoryEntries":1000,"terminalSessions":64}}))
                }),
            )
            .merge(extra);
        let relay = crate::paired_host::test_e2e_relay::MockE2eRelay::spawn("a", gateway).await;
        let service = crate::paired_host::service::PairedHostService::open_test_loopback(
            root.path().join("data"),
        );
        let host = relay.pair(&service).await;
        (root, service, host, relay)
    }

    async fn close_fake_host(
        root: tempfile::TempDir,
        relay: crate::paired_host::test_e2e_relay::MockE2eRelay,
    ) {
        relay.shutdown().await;
        ferryx_foundation::blocking::run_blocking(move || {
            root.close().unwrap();
            Ok(())
        })
        .await
        .unwrap();
    }

    fn allow() -> AsyncAuthorizer {
        Arc::new(|| -> Result<(), ScopeError> { Ok(()) })
    }

    /// The paired host received the stop, then its reply was unreadable. The forward is not
    /// sent again, is outcome-unknown (409), and is audited once under the device.
    #[tokio::test]
    async fn a_stop_whose_reply_is_lost_after_delivery_is_outcome_unknown_and_never_resent() {
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&hits);
        let host = axum::Router::new().route(
            "/api/v1/agent-control/sessions/s-1/stop",
            axum::routing::post(move || {
                let counted = Arc::clone(&counted);
                async move {
                    counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    (axum::http::StatusCode::OK, "not json")
                }
            }),
        );
        let (root, service, view, relay) = fake_paired_host(host).await;
        let (_backend, state) = pane("agent-control-lost-reply", CLAUDE_APPROVAL);
        state.set_paired_hosts(service);

        let error = forward_as(
            &state,
            view.host_id.clone(),
            AgentControlOp::Stop {
                session_id: "s-1".into(),
                request_id: None,
            },
            "device-1",
            allow(),
            None,
        )
        .await
        .expect_err("an unreadable reply after delivery is not a success");

        assert_eq!(
            error.code,
            ScopeErrorCode::OperationOutcomeUnknown,
            "{}",
            error.message
        );
        assert_eq!(reference_chat_status(error.code), StatusCode::CONFLICT);
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the host saw exactly one stop"
        );
        let audit = state.agent_control_audit.recent();
        assert_eq!(audit.len(), 1, "{audit:?}");
        assert_eq!(
            (
                audit[0].device_id.as_str(),
                audit[0].op.as_str(),
                audit[0].code.as_str()
            ),
            (
                "device-1",
                "stop",
                crate::remote::reference_chat::types::REFERENCE_OUTCOME_UNKNOWN_CODE
            )
        );
        close_fake_host(root, relay).await;
    }

    #[cfg(feature = "hub")]
    struct SilentControl;

    #[cfg(feature = "hub")]
    #[async_trait::async_trait]
    impl ferryx_hub::supervisor::panel_contract::SessionControl for SilentControl {
        async fn stop(
            &self,
            _: &ferryx_hub::supervisor::panel_contract::SessionRef,
        ) -> ferryx_hub::error::Result<()> {
            Ok(())
        }
        async fn send(
            &self,
            _: &ferryx_hub::supervisor::panel_contract::SessionRef,
            _: &str,
        ) -> ferryx_hub::error::Result<()> {
            Ok(())
        }
        async fn answer(
            &self,
            _: &ferryx_hub::supervisor::panel_contract::SessionRef,
            _: &str,
            _: Option<&str>,
            _: usize,
        ) -> ferryx_hub::error::Result<Option<String>> {
            Ok(None)
        }
        async fn read_tail(
            &self,
            _: &ferryx_hub::supervisor::panel_contract::SessionRef,
            _: usize,
        ) -> ferryx_hub::error::Result<String> {
            Ok(String::new())
        }
    }

    /// Sends the summary of every action-log write to the test, in order.
    #[cfg(feature = "hub")]
    struct ActionTap(tokio::sync::mpsc::UnboundedSender<String>);

    #[cfg(feature = "hub")]
    impl ferryx_hub::supervisor::autonomy::PanelPublisher for ActionTap {
        fn decision(
            &self,
            _: &ferryx_hub::supervisor::panel_contract::SessionRef,
            _: Option<&ferryx_hub::supervisor::panel_contract::Escalation>,
        ) {
        }
        fn action(&self, action: &ferryx_hub::supervisor::panel_contract::ActionEntry) {
            let _ = self.0.send(action.summary.clone());
        }
        fn rules(&self, _: &[ferryx_hub::supervisor::panel_contract::StandingRule]) {}
    }

    #[cfg(feature = "hub")]
    fn omarchy_blocked() -> ferryx_hub::supervisor::panel_contract::FleetSession {
        use ferryx_hub::supervisor::panel_contract::{FleetSession, PendingPrompt, SessionRef};
        FleetSession {
            session_ref: SessionRef::new("omarchy", "s-1"),
            host_id: "omarchy".into(),
            host_label: "omarchy".into(),
            title: "ferryx".into(),
            cwd: "/nonexistent/forward-answer-test".into(),
            agent: "claude".into(),
            state: "blocked".into(),
            state_source: "screen".into(),
            screen_readable: true,
            event_sequence: None,
            fault_id: None,
            fault_at_ms: None,
            agent_reported_at_ms: None,
            output_at_ms: None,
            screen_working: None,
            state_since_ms: None,
            screen_changed_at_ms: None,
            pending_prompt: Some(PendingPrompt {
                origin: ferryx_hub::supervisor::panel_contract::PromptOrigin::Screen,
                replace_key: None,
                blocking: false,
                secret_meta: None,
                prompt_id: "p1".into(),
                kind: "question".into(),
                question: "Which package manager should I use?".into(),
                command: None,
                options: vec!["npm".into(), "pnpm".into()],
                screen_revision: Some("rev-1".into()),
            }),
            last_assistant_line: None,
            updated_at_ms: 1,
            stale: false,
            health: None,
            attention: None,
            reason: None,
            branch: None,
            episode_id: None,
            completed_at_ms: None,
            last_seen_at_ms: None,
            lease_expires_at_ms: None,
            outcome: None,
            workspace_id: None,
            settled_at_ms: None,
            snooze_until_ms: None,
            triage_revision: None,
            last_action: None,
            summary_text: None,
            summary_updated_at_ms: None,
            summary_stale: None,
            account_id: None,
            account_label: None,
            host_resource_ref: None,
            delivery_state: None,
            draft_held: None,
            unsupervised: None,
            turn_duration_ms: None,
        }
    }

    #[cfg(feature = "hub")]
    fn forwarded_tap() -> AgentControlOp {
        AgentControlOp::Answer {
            session_id: "s-1".into(),
            prompt_id: "p1".into(),
            screen_revision: "rev-1".into(),
            answer: ReferencePromptAnswer {
                option_index: Some(1),
                ..Default::default()
            },
            request_id: Some("tap-1".into()),
        }
    }

    /// A forwarded owner tap joins the answer history exactly when the paired host accepted it:
    /// recorded once on success, left unsettled on a stale screen and on a lost reply.
    #[cfg(feature = "hub")]
    #[tokio::test]
    async fn a_forwarded_owner_tap_is_recorded_only_when_the_paired_host_accepted_it() {
        use axum::routing::post;
        let answers = axum::Router::new().route(
            "/api/v1/agent-control/sessions/s-1/answer",
            post(|| async {
                axum::Json(serde_json::json!({"receipt": {"stage": "accepted", "target": {"hostId": "local", "backendSessionId": "s-1"}}}))
            }),
        );
        let conflict = axum::Router::new().route(
            "/api/v1/agent-control/sessions/s-2/answer",
            post(|| async {
                (
                    axum::http::StatusCode::CONFLICT,
                    axum::Json(serde_json::json!({"error": {"code": "REQUEST_CONFLICT", "message": "stale", "retryable": false, "requestId": "3941b9de-b16d-4d9a-ae0a-118f90fd91f4", "details": {}}})),
                )
            }),
        );
        let lost = axum::Router::new().route(
            "/api/v1/agent-control/sessions/s-3/answer",
            post(|| async { (axum::http::StatusCode::OK, "not json") }),
        );
        let (root, service, view, relay) =
            fake_paired_host(answers.merge(conflict).merge(lost)).await;
        let (_backend, state) = pane("agent-control-forward-history", CLAUDE_APPROVAL);
        state.set_paired_hosts(service);

        let pool = ferryx_hub::storage::memory().await.unwrap();
        let (tap, mut actions) = tokio::sync::mpsc::unbounded_channel();
        let autonomy = ferryx_hub::supervisor::autonomy::Autonomy::open(
            pool,
            Arc::new(SilentControl),
            Arc::new(ActionTap(tap)),
        )
        .await
        .unwrap();
        let claim = |op: &AgentControlOp| {
            crate::hub_runtime::panel_autonomy::owner_answer_with(
                &autonomy,
                Some(&view.host_id),
                op,
            )
        };
        // The prompt is tracked under the paired host's own session ref.
        let track = |session: &str| {
            let mut tracked = omarchy_blocked();
            tracked.session_ref =
                ferryx_hub::supervisor::panel_contract::SessionRef::new(&view.host_id, session);
            tracked.host_id = view.host_id.clone();
            tracked
        };
        autonomy.observe(&track("s-1")).await;

        let op = forwarded_tap();
        let pending = claim(&op).expect("the paired host's prompt is tracked");
        let accepted = forward_with(
            &state,
            view.host_id.clone(),
            op.clone(),
            "device-1",
            allow(),
            None,
            Some(pending),
        )
        .await
        .expect("the paired host accepted the tap");
        assert_eq!(accepted["receipt"]["stage"], "accepted", "{accepted}");
        let mut seen = Vec::new();
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while let Some(summary) = actions.recv().await {
                seen.push(summary);
                if seen.iter().any(|summary| summary == "You chose pnpm") {
                    break;
                }
            }
        })
        .await
        .expect("the owner's choice was recorded");
        assert_eq!(
            seen.iter()
                .filter(|summary| *summary == "You chose pnpm")
                .count(),
            1,
            "{seen:?}"
        );
        assert!(claim(&op).is_none(), "the prompt is settled: learned once");
        assert_eq!(state.agent_control_audit.recent().len(), 1);

        // A tap the host refuses as stale, and one whose reply is lost, record nothing and leave
        // the prompt claimable. Each prompt gets its own session id on the fixture host.
        for (session, expected) in [
            ("s-2", ScopeErrorCode::RequestConflict),
            ("s-3", ScopeErrorCode::OperationOutcomeUnknown),
        ] {
            autonomy.observe(&track(session)).await;
            let mut refused = forwarded_tap();
            if let AgentControlOp::Answer { session_id, .. } = &mut refused {
                *session_id = session.into();
            }
            let pending = claim(&refused).expect("tracked and unsettled");
            let error = forward_with(
                &state,
                view.host_id.clone(),
                refused.clone(),
                "device-1",
                allow(),
                None,
                Some(pending),
            )
            .await
            .expect_err("not accepted");
            assert_eq!(error.code, expected, "{session}: {}", error.message);
            assert!(
                claim(&refused).is_some(),
                "{session}: nothing was recorded, the prompt is still open"
            );
        }
        while let Ok(summary) = actions.try_recv() {
            assert_ne!(
                summary, "You chose pnpm",
                "a refused or lost tap recorded an owner choice"
            );
        }
        close_fake_host(root, relay).await;
    }

    #[tokio::test]
    async fn a_stop_by_session_ref_interrupts_the_pane_with_no_hub_open() {
        let session_id = "agent-control-stop-by-ref";
        let (backend, state) = pane(session_id, CLAUDE_APPROVAL);
        // No hub is open in this test, so a stop that needed one could not succeed.
        assert!(!crate::hub_runtime::supervisor_available());
        let (host_id, backend_id) = agent_target(&format!("local:{session_id}"), "local").unwrap();
        assert_eq!(host_id, None);

        let result = handle_as(
            &state,
            AgentControlOp::Stop {
                session_id: backend_id,
                request_id: None,
            },
            "device-1",
            None,
        )
        .await
        .expect("the stop is accepted");

        assert_eq!(result["receipt"]["stage"], "accepted", "{result}");
        assert_eq!(
            backend.writes.lock().expect("writes").clone(),
            vec![b"\x1b".to_vec()]
        );
        assert!(
            backend.signals.lock().expect("signals").is_empty(),
            "stop never signals the process"
        );
        let audit = state.agent_control_audit.latest(1);
        assert_eq!(
            (
                audit[0].op.as_str(),
                audit[0].device_id.as_str(),
                audit[0].code.as_str()
            ),
            ("stop", "device-1", "OK")
        );
    }

    #[tokio::test]
    async fn a_decision_tap_on_a_stale_screen_is_a_typed_conflict_and_types_nothing() {
        let session_id = "agent-control-decision-stale";
        let (backend, state) = pane(session_id, CLAUDE_APPROVAL);
        let (prompt_id, revision) = pending_prompt(&state, session_id).await;
        let tap = |revision: &str| {
            let body = DecisionAnswerBody {
                prompt_id: prompt_id.clone(),
                screen_revision: revision.to_string(),
                option_index: 0,
                request_id: None,
                supervisor_id: None,
            };
            decision_answer_op(session_id.to_string(), body)
        };

        let stale = handle_as(&state, tap("not-the-current-revision"), "device-1", None)
            .await
            .expect_err("a stale revision is refused");
        assert_eq!(
            stale.code,
            ScopeErrorCode::RequestConflict,
            "{}",
            stale.message
        );
        assert!(
            backend.writes.lock().expect("writes").is_empty(),
            "nothing typed on a stale tap"
        );
        assert_eq!(
            state.agent_control_audit.latest(1)[0].code,
            "REQUEST_CONFLICT"
        );

        handle_as(&state, tap(&revision), "device-1", None)
            .await
            .expect("the current revision is typed");
        assert!(!backend.writes.lock().expect("writes").is_empty());
        assert_eq!(state.agent_control_audit.latest(1)[0].op, "answer");
    }

    #[test]
    fn a_remote_receipt_carries_the_paired_host_id_and_other_results_do_not() {
        let mut receipt = serde_json::json!({
            "receipt": {
                "requestId": "r1",
                "target": {
                    "hostId": "local",
                    "ownerId": "owner",
                    "epoch": "1",
                    "backendSessionId": "pane-1"
                },
                "stage": "accepted"
            }
        });
        stamp_remote_receipt_host(&mut receipt, "https://relay.example/host/other");
        assert_eq!(
            receipt["receipt"]["target"]["hostId"],
            "https://relay.example/host/other"
        );
        assert_eq!(receipt["receipt"]["target"]["backendSessionId"], "pane-1");

        let mut listed = serde_json::json!({"sessions": [{"sessionId": "pane-1"}]});
        stamp_remote_receipt_host(&mut listed, "https://relay.example/host/other");
        assert!(listed.get("receipt").is_none());
        assert_eq!(listed["sessions"][0]["sessionId"], "pane-1");
    }

    fn turn(
        role: reference_types::ReferenceTurnRole,
        parts: Vec<reference_types::ReferencePart>,
    ) -> reference_types::ReferenceTurn {
        reference_types::ReferenceTurn {
            role,
            started_at: None,
            ended_at: None,
            source: None,
            parts,
            abandoned: None,
            id: None,
            meta: None,
        }
    }

    fn text(text: &str) -> reference_types::ReferencePart {
        reference_types::ReferencePart::Text {
            text: text.to_string(),
            phase: None,
            id: None,
        }
    }

    #[test]
    fn the_last_assistant_line_is_the_newest_assistant_text_cut_to_the_cap() {
        use reference_types::ReferenceTurnRole::{Assistant, User};
        assert_eq!(last_assistant_line_of(&[]), None);
        let turns = vec![
            turn(Assistant, vec![text("older answer")]),
            turn(Assistant, vec![text("First line\n\nSecond line  \n\n")]),
            turn(User, vec![text("a later user message")]),
        ];
        assert_eq!(
            last_assistant_line_of(&turns).as_deref(),
            Some("Second line")
        );
        let long = vec![turn(Assistant, vec![text(&"x".repeat(500))])];
        assert_eq!(
            last_assistant_line_of(&long).map(|line| line.chars().count()),
            Some(LAST_ASSISTANT_LINE_MAX_CHARS)
        );
        let no_text = vec![turn(
            Assistant,
            vec![reference_types::ReferencePart::Thinking {
                text: "hmm".into(),
                id: None,
            }],
        )];
        assert_eq!(last_assistant_line_of(&no_text), None);
    }

    #[tokio::test]
    async fn a_list_entry_carries_the_last_assistant_line_key_null_when_unavailable() {
        let session_id = "agent-control-last-line";
        let (_backend, state) = pane(session_id, CLAUDE_APPROVAL);
        let listed = handle(&state, AgentControlOp::List).await.expect("list");
        let entry = &listed["sessions"][0];
        assert!(entry.get("lastAssistantLine").is_some(), "{listed}");
        assert!(
            entry["lastAssistantLine"].is_null(),
            "a pane with no transcript has no line: {listed}"
        );
        let read = handle(
            &state,
            AgentControlOp::Read {
                session_id: session_id.to_string(),
            },
        )
        .await
        .expect("read");
        assert!(read["session"].get("lastAssistantLine").is_some(), "{read}");
    }

    #[tokio::test]
    async fn list_excludes_paired_proxy_sessions() {
        let proxy_id = "daemon-session:paired-proxy-1";
        let (_proxy_backend, proxy_state) = pane(proxy_id, CLAUDE_APPROVAL);
        let listed_proxy = handle(&proxy_state, AgentControlOp::List)
            .await
            .expect("list");
        let proxy_sessions = listed_proxy["sessions"].as_array().expect("sessions array");
        assert!(
            proxy_sessions.is_empty(),
            "paired proxy sessions must not appear in local AgentControlOp::List: {listed_proxy}"
        );

        let local_id = "local-pane-1";
        let (_local_backend, local_state) = pane(local_id, CLAUDE_APPROVAL);
        let listed_local = handle(&local_state, AgentControlOp::List)
            .await
            .expect("list");
        let local_sessions = listed_local["sessions"].as_array().expect("sessions array");
        assert_eq!(local_sessions.len(), 1, "{listed_local}");
        assert_eq!(local_sessions[0]["sessionId"], local_id);
    }

    fn reading(
        session_id: &str,
        state: AgentControlState,
        source: AgentStateSource,
    ) -> events::ObservationDraft {
        events::ObservationDraft {
            session_id: session_id.to_string(),
            state,
            state_source: source,
            tier: AgentTier::Native,
            prompt_id: None,
            kind: None,
            screen_revision: None,
            workspace_id: None,
            outcome: None,
            lease_expires_at_ms: None,
            interrupted: false,
        }
    }

    #[tokio::test]
    async fn a_plain_shell_has_no_return_or_lease_metadata() {
        let id = "fleet-plain-shell";
        let (_backend, state) = pane(id, "$ ");
        let observed = observe(&state, id).await.unwrap();
        assert_eq!(observed.entry["attention"]["group"], "seen");
        for key in [
            "episodeId",
            "completedAtMs",
            "lastSeenAtMs",
            "leaseExpiresAtMs",
            "outcome",
        ] {
            assert_eq!(
                observed.entry.get(key),
                Some(&serde_json::Value::Null),
                "{key}"
            );
        }
    }

    #[tokio::test]
    async fn passive_reads_preserve_the_verified_lease_even_after_expiry() {
        use std::sync::atomic::{AtomicI64, Ordering};
        let id = "fleet-verified-lease";
        let (_backend, mut state) = pane(id, "$ ");
        let now = Arc::new(AtomicI64::new(observed_at_ms()));
        let clock = Arc::clone(&now);
        Arc::get_mut(&mut state).unwrap().agent_events = Arc::new(
            events::AgentEventBus::with_clock(16, Box::new(move || clock.load(Ordering::SeqCst))),
        );
        let revision = observe(&state, id).await.unwrap().entry["screenRevision"]
            .as_str()
            .unwrap()
            .to_string();
        let expires = now.load(Ordering::SeqCst) + 5_000;
        state.agent_events.publish(events::ObservationDraft {
            screen_revision: Some(revision),
            lease_expires_at_ms: Some(expires),
            ..reading(id, AgentControlState::Working, AgentStateSource::Provider)
        });
        state.agent_events.set_verified_lease(id, Some(expires));
        let before = observe(&state, id).await.unwrap();
        assert_eq!(before.entry["state"], "working");
        assert_eq!(before.entry["leaseExpiresAtMs"], expires);
        now.store(expires + 1, Ordering::SeqCst);
        let after = observe(&state, id).await.unwrap();
        assert_eq!(after.entry["leaseExpiresAtMs"], expires);
        assert_eq!(state.agent_events.verified_lease(id), Some(expires));
        let fleet = ferryx_hub_proto::fleet::merge_sessions(
            &std::collections::HashMap::new(),
            &[ferryx_hub_proto::fleet::InventoryEntry {
                host_id: "h".into(),
                sessions: vec![after.entry],
                error: None,
                stale: false,
            }],
            1,
        );
        assert_eq!(fleet[0].lease_expires_at_ms, Some(expires));
        state.agent_events.set_verified_lease(id, None);
        assert!(observe(&state, id).await.unwrap().entry["leaseExpiresAtMs"].is_null());
    }

    #[tokio::test]
    async fn a_mid_turn_failure_has_an_error_outcome_and_return_timestamp() {
        let id = "fleet-mid-turn-failure";
        let (root, _backend, state) = durable_prompt_pane(id, "$ ").await;
        let revision = observe(&state, id).await.unwrap().entry["screenRevision"]
            .as_str()
            .unwrap()
            .to_string();
        let seen = state.agent_events.publish(events::ObservationDraft {
            screen_revision: Some(revision),
            ..reading(id, AgentControlState::Idle, AgentStateSource::Provider)
        });
        state
            .machine_services
            .as_ref()
            .unwrap()
            .sessions
            .agent_state_hub()
            .publish_canonical(crate::daemon::agent_state::AgentState {
                session_id: id.into(),
                state: "idle".into(),
                agent: Some("omo".into()),
                provider_session: None,
                detail: None,
                origin: crate::daemon::protocol::AgentStateOrigin::ProcessReleased,
                outcome: Some(crate::daemon::protocol::AgentOutcome::Error),
                kind: None,
            });
        assert!(state
            .machine_services
            .as_ref()
            .unwrap()
            .sessions
            .agent_control_failed(id));
        assert_eq!(
            state.agent_events.completed_at_ms(id),
            None,
            "exercise the failure fallback"
        );
        let observed = observe(&state, id).await.unwrap();
        assert_eq!(observed.entry["outcome"], "error");
        assert!(seen.state_since_ms.is_some());
        assert_eq!(
            observed.entry["completedAtMs"],
            serde_json::json!(seen.state_since_ms)
        );
        assert_eq!(observed.entry["attention"]["group"], "needsYou");
        let fleet = ferryx_hub_proto::fleet::merge_sessions(
            &std::collections::HashMap::new(),
            &[ferryx_hub_proto::fleet::InventoryEntry {
                host_id: "h".into(),
                sessions: vec![observed.entry],
                error: None,
                stale: false,
            }],
            1,
        );
        assert_eq!(fleet[0].outcome.as_deref(), Some("error"));
        assert_eq!(fleet[0].completed_at_ms, seen.state_since_ms);
        ferryx_foundation::blocking::run_blocking(move || {
            drop(root);
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_blocked_turn_completes_with_episode_and_return_metadata() {
        let id = "fleet-blocked-return";
        let (_backend, state) = pane(id, "$ ");
        for status in [
            AgentControlState::Working,
            AgentControlState::Blocked,
            AgentControlState::Idle,
        ] {
            state
                .agent_events
                .publish(reading(id, status, AgentStateSource::Provider));
        }
        let observed = observe(&state, id).await.unwrap();
        let completed = state
            .agent_events
            .completed_at_ms(id)
            .expect("the turn completed");
        let episode = state
            .agent_events
            .episode_id(id)
            .expect("a completion episode");
        assert_eq!(observed.entry["completedAtMs"], completed);
        assert_eq!(observed.entry["episodeId"], episode);
        assert_eq!(observed.entry["attention"]["group"], "unread");
        assert!(observed.entry["leaseExpiresAtMs"].is_null());
        state.agent_events.acknowledge(id);
        let acknowledged = observe(&state, id).await.unwrap();
        assert_eq!(
            acknowledged.entry["lastSeenAtMs"],
            serde_json::json!(state.agent_events.last_seen_at_ms(id))
        );
        assert!(acknowledged.entry["lastSeenAtMs"].is_i64());
        let fleet = ferryx_hub_proto::fleet::merge_sessions(
            &std::collections::HashMap::new(),
            &[ferryx_hub_proto::fleet::InventoryEntry {
                host_id: "h".into(),
                sessions: vec![acknowledged.entry.clone()],
                error: None,
                stale: false,
            }],
            1,
        );
        assert_eq!(fleet[0].episode_id.as_deref(), Some(episode.as_str()));
        assert_eq!(fleet[0].completed_at_ms, Some(completed));
        assert_eq!(
            fleet[0].last_seen_at_ms,
            state.agent_events.last_seen_at_ms(id)
        );
        assert_eq!(fleet[0].workspace_id, None);
    }

    #[tokio::test]
    async fn a_provider_working_to_idle_edge_with_no_outcome_is_unread() {
        let session_id = "agent-control-attention-edge";
        let (_backend, state) = pane(session_id, "$ ");
        let attention = |read: &serde_json::Value| read["session"]["attention"].clone();
        let before = handle(
            &state,
            AgentControlOp::Read {
                session_id: session_id.to_string(),
            },
        )
        .await
        .expect("read");
        assert_eq!(attention(&before)["axes"]["completion"], "none", "{before}");
        assert_ne!(attention(&before)["group"], "unread", "{before}");

        state.agent_events.publish(reading(
            session_id,
            AgentControlState::Working,
            AgentStateSource::Provider,
        ));
        state.agent_events.publish(reading(
            session_id,
            AgentControlState::Idle,
            AgentStateSource::Provider,
        ));
        let after = handle(
            &state,
            AgentControlOp::Read {
                session_id: session_id.to_string(),
            },
        )
        .await
        .expect("read");
        let attention = attention(&after);
        assert_eq!(attention["axes"]["completion"], "reported", "{after}");
        assert_eq!(attention["axes"]["read"], "unread", "{after}");
        assert_eq!(attention["axes"]["ownership"], "owner", "{after}");
        assert_eq!(attention["group"], "unread", "{after}");

        state.agent_events.publish(reading(
            session_id,
            AgentControlState::Working,
            AgentStateSource::Provider,
        ));
        let again = state.agent_events.completion(session_id);
        assert_eq!(again, None, "a new turn ends the completion episode");
    }

    #[tokio::test]
    async fn delayed_episode_ack_keeps_the_new_completion_unread() {
        let id = "episode-ack-race";
        let (_backend, state) = pane(id, "$ ");
        state.agent_events.publish(events::ObservationDraft {
            prompt_id: Some("a".into()),
            ..reading(id, AgentControlState::Blocked, AgentStateSource::Provider)
        });
        let episode_a = state.agent_events.episode_id(id).unwrap();
        state.agent_events.publish(reading(
            id,
            AgentControlState::Working,
            AgentStateSource::Provider,
        ));
        state.agent_events.publish(reading(
            id,
            AgentControlState::Idle,
            AgentStateSource::Provider,
        ));
        let episode_b = state.agent_events.episode_id(id).unwrap();
        assert_ne!(episode_a, episode_b);
        let body: AckRequestBody =
            serde_json::from_value(serde_json::json!({ "expectedEpisode": episode_a })).unwrap();
        acknowledge_outcome_episode(&state, id, body.expected_episode.as_deref())
            .await
            .unwrap();
        assert!(
            !state.agent_events.read_state(id),
            "B was never seen by the caller"
        );
        acknowledge_outcome_episode(&state, id, Some(&episode_b))
            .await
            .unwrap();
        assert!(state.agent_events.read_state(id));
    }

    #[tokio::test]
    async fn no_mirror_ack_still_marks_the_observing_daemon_read() {
        let id = "episode-ack-no-mirror";
        let (_backend, state) = pane(id, "$ ");
        state.agent_events.publish(reading(
            id,
            AgentControlState::Working,
            AgentStateSource::Provider,
        ));
        state.agent_events.publish(reading(
            id,
            AgentControlState::Idle,
            AgentStateSource::Provider,
        ));
        assert!(acknowledge_read_episode(&state, id, None));
        assert!(state.agent_events.read_state(id));
    }

    #[tokio::test]
    async fn an_acknowledged_completion_is_seen_until_the_next_one() {
        let session_id = "agent-control-attention-acked-completion";
        let (_backend, state) = pane(session_id, "$ ");
        let read = |state: Arc<RemoteGatewayState>| async move {
            let read = handle(
                &state,
                AgentControlOp::Read {
                    session_id: session_id.to_string(),
                },
            )
            .await
            .expect("read");
            read["session"]["attention"].clone()
        };
        state.agent_events.publish(reading(
            session_id,
            AgentControlState::Working,
            AgentStateSource::Provider,
        ));
        state.agent_events.publish(reading(
            session_id,
            AgentControlState::Idle,
            AgentStateSource::Provider,
        ));
        assert_eq!(read(Arc::clone(&state)).await["group"], "unread");

        let acked = handle(
            &state,
            AgentControlOp::Acknowledge {
                session_id: session_id.to_string(),
                expected_episode: None,
            },
        )
        .await
        .expect("ack");
        assert_eq!(acked["session"]["read"], true, "{acked}");
        let seen = read(Arc::clone(&state)).await;
        assert_eq!(seen["axes"]["completion"], "reported", "{seen}");
        assert_eq!(seen["axes"]["read"], "read", "{seen}");
        assert_eq!(seen["group"], "seen", "{seen}");
        let frame = crate::hub_runtime::local_fleet_session(&state, session_id)
            .await
            .expect("the pane");
        let frame = serde_json::to_value(frame.attention).unwrap();
        assert_eq!(
            frame["group"], "seen",
            "the panel frame reads the same read state: {frame}"
        );

        state.agent_events.publish(reading(
            session_id,
            AgentControlState::Working,
            AgentStateSource::Provider,
        ));
        state.agent_events.publish(reading(
            session_id,
            AgentControlState::Idle,
            AgentStateSource::Provider,
        ));
        assert_eq!(
            read(Arc::clone(&state)).await["group"],
            "unread",
            "a new completion starts unread"
        );
    }

    #[tokio::test]
    async fn an_acknowledged_open_prompt_is_seen_until_a_new_prompt_id() {
        let session_id = "agent-control-attention-acked-prompt";
        let (_backend, state) = pane(session_id, CLAUDE_APPROVAL);
        let prompt = |prompt_id: &str| events::ObservationDraft {
            prompt_id: Some(prompt_id.to_string()),
            kind: Some("approval".into()),
            ..reading(
                session_id,
                AgentControlState::Blocked,
                AgentStateSource::Screen,
            )
        };
        let read = |state: Arc<RemoteGatewayState>| async move {
            let read = handle(
                &state,
                AgentControlOp::Read {
                    session_id: session_id.to_string(),
                },
            )
            .await
            .expect("read");
            read["session"].clone()
        };
        state.agent_events.publish(prompt("p1"));
        assert_eq!(
            read(Arc::clone(&state)).await["attention"]["group"],
            "needsYou"
        );

        handle(
            &state,
            AgentControlOp::Acknowledge {
                session_id: session_id.to_string(),
                expected_episode: None,
            },
        )
        .await
        .expect("ack");
        let seen = read(Arc::clone(&state)).await;
        assert_eq!(
            seen["attention"]["axes"]["demand"], "approval",
            "the prompt stays open: {seen}"
        );
        assert!(
            seen["pending"].is_object(),
            "an ack never answers the prompt: {seen}"
        );
        assert_eq!(seen["attention"]["group"], "seen", "{seen}");
        state.agent_events.publish(prompt("p1"));
        assert_eq!(
            read(Arc::clone(&state)).await["attention"]["group"],
            "seen",
            "the same prompt stays seen"
        );

        state.agent_events.publish(prompt("p2"));
        assert_eq!(
            read(Arc::clone(&state)).await["attention"]["group"],
            "needsYou",
            "a new prompt id needs you again"
        );
    }

    #[tokio::test]
    async fn attention_of_a_pane_with_an_open_approval_needs_you() {
        let session_id = "agent-control-attention-approval";
        let (_backend, state) = pane(session_id, CLAUDE_APPROVAL);
        let listed = handle(&state, AgentControlOp::List).await.expect("list");
        let attention = &listed["sessions"][0]["attention"];
        assert_eq!(attention["axes"]["demand"], "approval", "{listed}");
        assert_eq!(attention["axes"]["activity"], "stopped", "{listed}");
        assert_eq!(attention["group"], "needsYou", "{listed}");
    }

    #[test]
    fn attention_axes_map_prompt_kinds_failure_and_state() {
        use ferryx_hub_proto::supervisor::panel_contract::{
            AttentionActivity, AttentionCompletion, AttentionDemand, AttentionOwnership,
            AttentionRead,
        };
        use reference_types::ReferencePromptKind as K;
        let axes = |state, pending, failed, completed| {
            attention_axes(
                state,
                pending,
                failed,
                completed,
                AttentionRead::Unread,
                AttentionOwnership::Owner,
                None,
            )
        };
        assert_eq!(
            axes(AgentControlState::Blocked, Some(K::Question), false, false).demand,
            AttentionDemand::Question
        );
        assert_eq!(
            axes(AgentControlState::Blocked, Some(K::Menu), false, false).demand,
            AttentionDemand::Question
        );
        assert_eq!(
            axes(AgentControlState::Blocked, Some(K::Approval), true, false).demand,
            AttentionDemand::Approval
        );
        assert_eq!(
            axes(AgentControlState::Blocked, Some(K::Plan), false, false).demand,
            AttentionDemand::Approval
        );
        assert_eq!(
            axes(AgentControlState::Idle, None, true, false).demand,
            AttentionDemand::Error
        );
        assert_eq!(
            axes(AgentControlState::Idle, None, false, false).demand,
            AttentionDemand::None
        );
        assert_eq!(
            axes(AgentControlState::Working, None, false, false).activity,
            AttentionActivity::Working
        );
        assert_eq!(
            axes(AgentControlState::Unknown, None, false, false).activity,
            AttentionActivity::Unknown
        );
        assert_eq!(
            axes(AgentControlState::Idle, None, false, true).completion,
            AttentionCompletion::Reported
        );
    }

    #[test]
    fn inbox_asks_map_to_a_question_or_an_unread_report() {
        use ferryx_hub_proto::supervisor::panel_contract::{
            AttentionCompletion, AttentionDemand, AttentionOwnership, AttentionRead,
        };
        let axes = |inbox| {
            attention_axes(
                AgentControlState::Working,
                None,
                false,
                false,
                AttentionRead::Read,
                AttentionOwnership::Owner,
                inbox,
            )
        };
        let blocking = axes(Some(InboxDemand::Blocking));
        assert_eq!(blocking.demand, AttentionDemand::Question);
        let report = axes(Some(InboxDemand::NonBlocking));
        assert_eq!(
            (report.demand, report.completion, report.read),
            (
                AttentionDemand::None,
                AttentionCompletion::Reported,
                AttentionRead::Unread
            )
        );
        let none = axes(None);
        assert_eq!(
            (none.demand, none.completion, none.read),
            (
                AttentionDemand::None,
                AttentionCompletion::None,
                AttentionRead::Read
            )
        );
    }

    #[test]
    fn a_held_human_draft_refuses_supervisor_input_with_its_code() {
        let input = reference_input::ReferenceInputQueue::new();
        assert!(refuse_if_human_typing_at(&input, "draft-pane", 1).is_ok());
        input.observe_human_input("draft-pane", b"half a thought");
        let refused =
            refuse_if_human_typing_at(&input, "draft-pane", 1).expect_err("a draft refuses");
        assert_eq!(refused.code, ScopeErrorCode::ControlConflict);
        assert_eq!(refused.details["refusalCode"], "HUMAN_DRAFT_PRESENT");
        input.observe_human_input("draft-pane", b"\r");
        assert!(
            refuse_if_human_typing_at(&input, "draft-pane", 1).is_ok(),
            "Enter submits the draft"
        );

        note_human_keystrokes_bytes("draft-pane-global", b"draft");
        assert_eq!(
            reference_chat_runtime()
                .input
                .check_human_draft_before_write("draft-pane-global"),
            Err(reference_input::RefusalCode::HumanDraftPresent)
        );
        reference_chat_runtime()
            .input
            .clear_draft_override("draft-pane-global");
    }

    #[test]
    fn the_switch_governs_every_team_op_but_ask() {
        use crate::agent_control::{AskPayload, ScheduledSendPayload, SendMode};
        let device = DeviceInfo {
            id: "dev-1".into(),
            name: "phone".into(),
            permission: DevicePermission::Control,
            access_scope: DeviceAccessScope::Machine,
            created_at: 0,
            last_seen_at: 0,
            revoked: false,
            installation_id: None,
            attach_public_key: None,
            account_machine_id: None,
            ssh_login_grant: false,
        };
        let ask = AgentControlOp::Ask(AskPayload {
            request_id: "ask-1".into(),
            session_id: "pane".into(),
            question: "Ship it?".into(),
            options: Vec::new(),
            expires_at_ms: None,
            hold: Default::default(),
        });
        let send = AgentControlOp::ScheduledSend(ScheduledSendPayload {
            request_id: "send-1".into(),
            session_id: "pane".into(),
            text: "go".into(),
            mode: SendMode::AfterTurn,
        });
        assert!(
            policy::authorize_agent_control_op(&device, &ask, false).is_ok(),
            "A7: ask works with the switch off"
        );
        assert_eq!(
            policy::authorize_agent_control_op(&device, &send, false)
                .unwrap_err()
                .code,
            ScopeErrorCode::Forbidden
        );
        assert!(policy::authorize_agent_control_op(&device, &send, true).is_ok());
    }

    #[test]
    fn stale_remote_working_detector_only_trips_for_silent_ssh_provider_working() {
        let start = 1_000_000;
        let stale_now = start + REMOTE_WORKING_STALE_MS;
        assert!(is_stale_remote_working(
            true,
            AgentControlState::Working,
            AgentStateSource::Provider,
            Some(start),
            None,
            stale_now,
        ));
        assert!(
            !is_stale_remote_working(
                true,
                AgentControlState::Working,
                AgentStateSource::Provider,
                Some(start),
                Some(stale_now - 60_000),
                stale_now,
            ),
            "recent screen output keeps an active remote turn working"
        );
        assert!(
            !is_stale_remote_working(
                false,
                AgentControlState::Working,
                AgentStateSource::Provider,
                Some(start),
                None,
                stale_now,
            ),
            "local sessions rely on the foreground process observer, not a remote TTL"
        );
    }

    #[tokio::test]
    async fn an_explicit_completion_survives_the_provider_signal_clearing() {
        let session_id = "agent-control-empty-shell-no-unread";
        let (_backend, state) = pane(session_id, "$ ");
        state.agent_events.publish(reading(
            session_id,
            AgentControlState::Working,
            AgentStateSource::Provider,
        ));
        state.agent_events.publish(reading(
            session_id,
            AgentControlState::Idle,
            AgentStateSource::Provider,
        ));
        // The provider signal clears, but the explicit completion is still a genuine signal.
        state.agent_events.publish(reading(
            session_id,
            AgentControlState::Unknown,
            AgentStateSource::None,
        ));
        let after = handle(
            &state,
            AgentControlOp::Read {
                session_id: session_id.to_string(),
            },
        )
        .await
        .expect("read");
        assert_eq!(
            after["session"]["attention"]["axes"]["completion"], "reported",
            "{after}"
        );
        assert_eq!(after["session"]["attention"]["group"], "unread", "{after}");
    }

    #[cfg(feature = "hub")]
    struct InertControl;

    #[cfg(feature = "hub")]
    #[async_trait::async_trait]
    impl ferryx_hub::supervisor::panel_contract::SessionControl for InertControl {
        async fn stop(
            &self,
            _: &ferryx_hub::supervisor::panel_contract::SessionRef,
        ) -> ferryx_hub::error::Result<()> {
            Ok(())
        }
        async fn send(
            &self,
            _: &ferryx_hub::supervisor::panel_contract::SessionRef,
            _: &str,
        ) -> ferryx_hub::error::Result<()> {
            Ok(())
        }
        async fn answer(
            &self,
            _: &ferryx_hub::supervisor::panel_contract::SessionRef,
            _: &str,
            _: Option<&str>,
            _: usize,
        ) -> ferryx_hub::error::Result<Option<String>> {
            Err(ferryx_hub::error::HubError::message(
                "this test never answers",
            ))
        }
        async fn read_tail(
            &self,
            _: &ferryx_hub::supervisor::panel_contract::SessionRef,
            _: usize,
        ) -> ferryx_hub::error::Result<String> {
            Ok(String::new())
        }
    }

    /// Autonomy over an in-memory hub whose owner channel refreshes this computer's panes.
    #[cfg(feature = "hub")]
    async fn refreshing_autonomy(
        state: &Arc<RemoteGatewayState>,
    ) -> Arc<ferryx_hub::supervisor::autonomy::Autonomy> {
        use crate::hub_runtime::panel_autonomy::{OwnerChannel, SessionRefresh};
        let pool = ferryx_hub::storage::memory().await.unwrap();
        let slot: Arc<std::sync::OnceLock<Arc<ferryx_hub::supervisor::autonomy::Autonomy>>> =
            Arc::default();
        let sources = {
            let slot = Arc::clone(&slot);
            Arc::new(move || {
                slot.get().map_or_else(Default::default, |autonomy| {
                    ferryx_hub::fleet::PanelSources {
                        log: Some(autonomy.action_log()),
                        rules: Some(autonomy.rule_store()),
                        escalations: Some(autonomy.escalation_source()),
                        work: None,
                    }
                })
            })
        };
        let channel = OwnerChannel {
            sessions: Some(SessionRefresh {
                state: Arc::downgrade(state),
                sources,
            }),
        };
        let autonomy = ferryx_hub::supervisor::autonomy::Autonomy::open(
            pool,
            Arc::new(InertControl),
            Arc::new(channel),
        )
        .await
        .unwrap();
        let _ = slot.set(Arc::clone(&autonomy));
        autonomy
    }

    /// The next `panel.session` frame for `session_ref` on the process-wide owner channel.
    #[cfg(feature = "hub")]
    async fn next_panel_session(
        frames: &mut tokio::sync::broadcast::Receiver<serde_json::Value>,
        session_ref: &str,
    ) -> serde_json::Value {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                match frames.recv().await {
                    Ok(frame)
                        if frame["type"] == "panel.session"
                            && frame["sessionRef"] == session_ref =>
                    {
                        return frame["session"].clone()
                    }
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        panic!("the owner channel closed")
                    }
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("no panel.session for {session_ref}"))
    }

    #[cfg(feature = "hub")]
    fn local_ref(session_id: &str) -> ferryx_hub::supervisor::panel_contract::SessionRef {
        ferryx_hub::supervisor::panel_contract::SessionRef::new(
            &reference_files::reference_host_id(),
            session_id,
        )
    }

    #[cfg(feature = "hub")]
    #[tokio::test]
    async fn a_decision_opened_or_resolved_emits_an_overlaid_panel_session() {
        let session_id = format!("attention-decision-{}", uuid::Uuid::new_v4().simple());
        let (_backend, state) = pane(&session_id, CLAUDE_APPROVAL);
        let autonomy = refreshing_autonomy(&state).await;
        let session_ref = local_ref(&session_id);
        let mut frames = crate::hub_runtime::subscribe_panel_events();
        let sequence = state.agent_events.head();

        let mut session = crate::hub_runtime::local_fleet_session(&state, &session_id)
            .await
            .expect("the pane");
        session.session_ref = session_ref.clone();
        autonomy.observe(&session).await;
        assert_eq!(
            autonomy.escalation_source().pending().await.unwrap().len(),
            1,
            "a decision opened"
        );
        let opened = next_panel_session(&mut frames, session_ref.as_str()).await;
        assert_eq!(
            opened["attention"]["axes"]["ownership"], "owner",
            "{opened}"
        );
        assert_eq!(opened["attention"]["group"], "needsYou", "{opened}");

        autonomy.clear(&session_ref);
        let resolved = next_panel_session(&mut frames, session_ref.as_str()).await;
        assert_eq!(resolved["attention"]["group"], "needsYou", "{resolved}");
        assert_eq!(
            resolved["state"], opened["state"],
            "the agent state did not move"
        );
        assert_eq!(
            state.agent_events.head(),
            sequence,
            "no agent reading was published"
        );
    }

    #[cfg(feature = "hub")]
    #[tokio::test]
    async fn a_handling_entry_ending_emits_an_overlaid_panel_session() {
        use ferryx_hub::supervisor::panel_contract::{ActionEntry, ActionKind};
        let session_id = format!("attention-handling-{}", uuid::Uuid::new_v4().simple());
        let (_backend, state) = pane(&session_id, CLAUDE_APPROVAL);
        let autonomy = refreshing_autonomy(&state).await;
        let session_ref = local_ref(&session_id);
        let mut frames = crate::hub_runtime::subscribe_panel_events();
        let sequence = state.agent_events.head();
        let entry = |live| ActionEntry {
            id: 0,
            incident_key: format!("recovery:{session_id}"),
            session_ref: Some(session_ref.clone()),
            kind: ActionKind::Retried,
            summary: "Retrying".into(),
            basis: "default rule".into(),
            evidence: Vec::new(),
            undo: None,
            live,
            created_at_ms: 1,
            updated_at_ms: observed_at_ms(),
        };

        autonomy
            .action_log()
            .upsert_incident(entry(true))
            .await
            .unwrap();
        let handled = next_panel_session(&mut frames, session_ref.as_str()).await;
        assert_eq!(
            handled["attention"]["axes"]["ownership"], "supervisor",
            "{handled}"
        );
        assert_eq!(handled["attention"]["group"], "seen", "{handled}");

        autonomy
            .action_log()
            .upsert_incident(entry(false))
            .await
            .unwrap();
        let ended = next_panel_session(&mut frames, session_ref.as_str()).await;
        assert_eq!(ended["attention"]["axes"]["ownership"], "owner", "{ended}");
        assert_eq!(ended["attention"]["group"], "needsYou", "{ended}");
        assert_eq!(
            ended["state"], handled["state"],
            "the agent state did not move"
        );
        assert_eq!(
            state.agent_events.head(),
            sequence,
            "no agent reading was published"
        );
    }

    #[test]
    fn reason_prompt_question_wins_over_last_line_and_cause() {
        assert_eq!(
            session_reason(
                Some("Run the migration?"),
                Some("I wrote the plan"),
                Some("Waiting for input")
            )
            .as_deref(),
            Some("Run the migration?")
        );
    }

    #[test]
    fn reason_falls_back_to_the_last_line_then_the_stop_cause() {
        assert_eq!(
            session_reason(None, Some("  All tests pass\n "), Some("Finished its turn")).as_deref(),
            Some("All tests pass")
        );
        assert_eq!(
            session_reason(Some("  "), None, Some("Finished its turn")).as_deref(),
            Some("Finished its turn")
        );
        assert_eq!(
            stop_cause(AgentControlState::Blocked, false, false),
            Some("Waiting for input")
        );
        assert_eq!(
            stop_cause(AgentControlState::Idle, false, true),
            Some("Finished its turn")
        );
        assert_eq!(
            stop_cause(AgentControlState::Working, true, false),
            Some("The agent exited in the middle of a turn")
        );
        assert_eq!(stop_cause(AgentControlState::Working, false, false), None);
        assert_eq!(
            session_reason(None, None, None),
            None,
            "nothing to say is null, never empty"
        );
    }

    #[test]
    fn reason_is_one_line_capped_at_200_chars() {
        let long = format!("{}\nsecond line", "é".repeat(300));
        let reason = session_reason(Some(&long), None, None).expect("a reason");
        assert_eq!(reason.chars().count(), LAST_ASSISTANT_LINE_MAX_CHARS);
        assert!(!reason.contains('\n'));
    }

    #[test]
    fn reason_screen_line_skips_rules_glyphs_and_empty_input_boxes() {
        let screen = "❯ build it\n⏺ Building the relay\n  Done.\n✻ Worked for 3s · done 4:04 PM\n────────\n> \n────────\n  ⏸ manual mode on\n";
        assert_eq!(last_screen_line(screen).as_deref(), Some("Done."));
        assert_eq!(last_screen_line("────\n\n"), None);
    }

    /// Every captured agent screen, with the line it must yield. Reviewed by hand against each
    /// fixture: a `Some` is the last line of the agent's reply in the newest whole turn, and
    /// every other screen (banners, tips, footers, status bars, model or path lines, token
    /// counts, menus, spinners) is `None`, so its reason falls back to the stop cause.
    fn golden_screens() -> Vec<(&'static str, &'static str, Option<&'static str>)> {
        macro_rules! golden {
            ($name:literal, $line:expr) => {
                (
                    $name,
                    include_str!(concat!(
                        "../../../crates/ferryx-agent-detect/src/fixtures/screens/",
                        $name,
                        ".screen"
                    )),
                    $line,
                )
            };
        }
        vec![
            golden!("agy/idle", None),
            golden!("agy/lc-idle", None),
            golden!("agy/lc-working", None),
            golden!("agy/resume", None),
            golden!("agy/trust", None),
            golden!("agy/working", None),
            golden!("aider/approval-add-file", None),
            golden!("aider/approval-gitignore-confirm", None),
            golden!("aider/approval-run-shell", None),
            golden!("aider/idle-after-turn", None),
            golden!("aider/idle", None),
            golden!("aider/login-wall", None),
            golden!("aider/working-commit-message", None),
            golden!("aider/working-waiting-spinner", None),
            golden!("claude/after-turn-idle", Some("plain ls.")),
            golden!("claude/approval", None),
            golden!("claude/done", Some("The serena MCP server failed to connect (timed out after 30s). It doesn't affect this ls command.")),
            golden!("claude/idle", None),
            golden!("claude/lc-working", None),
            golden!("claude/local1-idle", None),
            golden!("claude/local1-working", None),
            golden!("claude/resumed", Some("contains the current date: Thu Oct 22 16:04:12 KST 2026.")),
            golden!("claude/trust", None),
            golden!("claude/trust-legacy", None),
            golden!("claude/working", Some("contains the current date: Thu Oct 22 16:04:12 KST 2026.")),
            golden!("cline/after-turn-idle", None),
            golden!("cline/approval", None),
            golden!("cline/idle-after-turn", None),
            golden!("cline/idle", None),
            golden!("cline/lc-working", None),
            golden!("cline/resumed", None),
            golden!("cline/working", None),
            golden!("codex/after-turn-idle", Some("b.py")),
            golden!("codex/approval", None),
            golden!("codex/done", Some("Command completed successfully.")),
            golden!("codex/idle", None),
            golden!("codex/lc-working", None),
            golden!("codex/local1-working", None),
            golden!("codex/resumed", Some("Command completed successfully.")),
            golden!("codex/working", None),
            golden!("copilot/after-turn", None),
            golden!("copilot/approval", None),
            golden!("copilot/idle", None),
            golden!("copilot/local3-idle", None),
            golden!("copilot/local3-working", None),
            golden!("copilot/resumed", None),
            golden!("copilot/working-modelfail", None),
            golden!("copilot/working", None),
            golden!("crush/after-allow", None),
            golden!("crush/approval", None),
            golden!("crush/idle-after-turn", None),
            golden!("crush/idle", None),
            golden!("crush/resumed-session", None),
            golden!("crush/working", None),
            golden!("cursor-agent/live-approval", None),
            golden!("cursor-agent/live-idle", None),
            golden!("cursor-agent/live-running", None),
            golden!("cursor-agent/live-trust", None),
            golden!("cursor-agent/live-working", None),
            golden!("cursor-agent/live2-approval", None),
            golden!("cursor-agent/live2-trust", None),
            golden!("cursor-agent/login-required", None),
            golden!("droid/login-device-auth", None),
            golden!("droid/login-wall", None),
            golden!("gjc/after-answer", None),
            golden!("gjc/approval-ask", None),
            golden!("gjc/idle-after-turn", None),
            golden!("gjc/idle", None),
            golden!("gjc/working", None),
            golden!("grok/after-approve", None),
            golden!("grok/approval", None),
            golden!("grok/idle-after-turn", None),
            golden!("grok/idle", None),
            golden!("grok/login-wall", None),
            golden!("grok/resumed", None),
            golden!("grok/trust-folder", None),
            golden!("grok/working", None),
            golden!("kimi/idle", None),
            golden!("kimi/resume", None),
            golden!("kimi/working", None),
            golden!("omp/approval", None),
            golden!("omp/idle-after-cancel-retry", None),
            golden!("omp/idle-after-interrupt", None),
            golden!("omp/idle-after-turn", None),
            golden!("omp/idle-no-model", None),
            golden!("omp/idle-resumed", None),
            golden!("omp/idle", None),
            golden!("omp/question-multi", None),
            golden!("omp/question-single", None),
            golden!("omp/working-2", None),
            golden!("omp/working", None),
            golden!("opencode/approval", None),
            golden!("opencode/done", None),
            golden!("opencode/idle", None),
            golden!("opencode/lc-approval", None),
            golden!("opencode/lc-working", None),
            golden!("opencode/local1-working", None),
            golden!("opencode/resumed", None),
            golden!("opencode/working", None),
            golden!("pi/approval", None),
            golden!("pi/done", None),
            golden!("pi/idle", None),
            golden!("pi/lc-idle-no-model", None),
            golden!("pi/local1-idle", None),
            golden!("pi/resumed", None),
            golden!("pi/working", None),
        ]
    }

    #[test]
    fn reason_screen_line_matches_the_reviewed_line_of_every_agent_fixture() {
        let golden = golden_screens();
        let on_disk = std::fs::read_dir(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../crates/ferryx-agent-detect/src/fixtures/screens"
        ))
        .expect("the fixture directory")
        .flat_map(|agent| {
            std::fs::read_dir(agent.expect("an agent dir").path()).expect("its screens")
        })
        .filter(|file| {
            file.as_ref()
                .is_ok_and(|file| file.path().extension().is_some_and(|ext| ext == "screen"))
        })
        .count();
        assert_eq!(
            golden.len(),
            on_disk,
            "every fixture screen has a reviewed row"
        );
        const CHROME: &[&str] = &[
            "for shortcuts",
            "mode on",
            "esc to",
            "ctrl+",
            "shift+tab",
            "Tip:",
            "warnings",
            "tok/s",
            "context:",
            "(1x)",
            "128K",
            "Type your message",
            "/model",
            "/private/",
            "Changelog",
            "Working (",
            "Thinking",
        ];
        let mut wrong = Vec::new();
        for (name, screen, expected) in &golden {
            let line = last_screen_line(screen);
            if line.as_deref() != *expected {
                wrong.push(format!("{name}: got {line:?}, want {expected:?}"));
            }
            if let Some(line) = &line {
                assert!(
                    screen.lines().any(|row| row.contains(line.as_str())),
                    "{name}: {line:?} is on the screen"
                );
                for chrome in CHROME {
                    assert!(
                        !line.contains(chrome),
                        "{name}: chrome {chrome:?} was taken: {line:?}"
                    );
                }
            }
        }
        assert!(
            wrong.is_empty(),
            "{} of {} fixtures differ:\n{}",
            wrong.len(),
            golden.len(),
            wrong.join("\n")
        );
        assert!(
            golden.iter().any(|(_, _, line)| line.is_some()),
            "the table has transcript lines"
        );
    }

    #[test]
    fn reason_screen_line_ignores_quotes_and_needs_the_newest_turn() {
        let quoted = "❯ check the doc\n⏺ It says:\n  > keep the relay\n  So the relay stays.\n✻ Worked for 3s · done 4:04 PM\n";
        assert_eq!(
            last_screen_line(quoted).as_deref(),
            Some("So the relay stays."),
            "an indented > is a quote, not the input"
        );
        let newer = "❯ first\n⏺ First reply.\n✻ Worked for 3s · done 4:04 PM\n❯ second\n⏺ Thinking about it\n";
        assert_eq!(
            last_screen_line(newer),
            None,
            "a newer turn without its timing line has no finished reply"
        );
        assert_eq!(
            last_screen_line("⏺ A reply with no user turn above it\n✻ done 4:04 PM\n"),
            None
        );
    }

    #[test]
    fn reason_with_nothing_above_the_input_box_falls_to_the_stop_cause() {
        let screen = "\n\n────────\n❯ \n────────\n  ⏸ manual mode on · ? for shortcuts\n";
        assert_eq!(last_screen_line(screen), None);
        let codex = "  4:08 PM\n\n› Ask Codex to do anything\n\n  GPT-5.6-Luna medium · /tmp/x\n";
        assert_eq!(
            last_screen_line(codex),
            None,
            "a timing line alone is not the agent's line"
        );
        let cause = stop_cause(AgentControlState::Idle, false, true);
        assert_eq!(
            session_reason(None, last_screen_line(screen).as_deref(), cause).as_deref(),
            Some("Finished its turn")
        );
    }

    #[tokio::test]
    async fn reason_of_a_pane_with_a_question_is_the_question() {
        let session_id = "agent-control-reason-prompt";
        let (_backend, state) = pane(session_id, CLAUDE_APPROVAL);
        let read = handle(
            &state,
            AgentControlOp::Read {
                session_id: session_id.to_string(),
            },
        )
        .await
        .expect("read");
        let session = &read["session"];
        let pending = &session["pending"];
        let question = pending["question"]
            .as_str()
            .filter(|q| !q.trim().is_empty())
            .or(pending["title"].as_str())
            .expect("a prompt");
        assert_eq!(
            session["reason"].as_str(),
            session_reason(Some(question), None, None).as_deref(),
            "{read}"
        );
        assert!(
            session["reason"]
                .as_str()
                .is_some_and(|reason| !reason.is_empty()),
            "{read}"
        );
    }

    #[tokio::test]
    async fn reason_of_a_session_without_a_transcript_uses_the_screen_line() {
        let session_id = "agent-control-reason-screen";
        let (_backend, state) = pane(session_id, CLAUDE_TURN);
        let read = handle(
            &state,
            AgentControlOp::Read {
                session_id: session_id.to_string(),
            },
        )
        .await
        .expect("read");
        let session = &read["session"];
        assert!(session["agent"].is_string(), "an agent is detected: {read}");
        assert!(session["pending"].is_null(), "{read}");
        assert!(session["lastAssistantLine"].is_null(), "{read}");
        assert_eq!(session["reason"], "It has README.md and src.", "{read}");
    }

    #[tokio::test]
    async fn reason_of_a_plain_shell_pane_is_null_not_empty() {
        let session_id = "agent-control-reason-shell";
        let (_backend, state) = pane(session_id, "$ ls\nREADME.md\n$ ");
        let listed = handle(&state, AgentControlOp::List).await.expect("list");
        let entry = &listed["sessions"][0];
        assert!(entry["agent"].is_null(), "{listed}");
        assert!(
            entry.get("reason").is_some_and(serde_json::Value::is_null),
            "{listed}"
        );
        let fleet = ferryx_hub_proto::fleet::merge_sessions(
            &std::collections::HashMap::new(),
            &[ferryx_hub_proto::fleet::InventoryEntry {
                host_id: "h".into(),
                sessions: vec![entry.clone()],
                error: None,
                stale: false,
            }],
            1,
        );
        assert_eq!(fleet[0].reason, None);
    }

    #[tokio::test]
    async fn a_mutation_path_observation_never_reads_the_history_store() {
        let session_id = "agent-control-no-line-on-mutation";
        let (_backend, state) = pane(session_id, CLAUDE_APPROVAL);
        let plain = observe(&state, session_id).await.expect("observe");
        assert!(
            plain.entry.get("lastAssistantLine").is_none(),
            "{}",
            plain.entry
        );
        let with_line = observe_with_line(&state, session_id)
            .await
            .expect("observe with line");
        assert!(
            with_line.entry.get("lastAssistantLine").is_some(),
            "{}",
            with_line.entry
        );
        for entry in [&plain.entry, &with_line.entry] {
            assert!(
                entry["observedAt"].as_i64().is_some_and(|at| at > 0),
                "{entry}"
            );
        }
    }

    const CLAUDE_APPROVAL: &str = include_str!(
        "../../../crates/ferryx-remote-chat/src/fixtures/claude/prompt/approval-command.screen"
    );
    /// A finished Claude turn that fits the 100x30 test pane whole: user echo, reply, timing line,
    /// input box and footer.
    const CLAUDE_TURN: &str = "❯ list it\n\n⏺ Listed the directory.\n  It has README.md and src.\n\n✻ Baked for 4s · done 4:03 PM\n\n\n────────────────────────────────────────\n❯\n────────────────────────────────────────\n  ⏸ manual mode on · ? for shortcuts · ← for agents\n";

    /// One pane showing a fixed screen; every write and every signal it is handed is recorded.
    /// A pane built with `moved` frames redraws its menu highlight as the arrow keys land.
    struct FixedPane {
        session_id: String,
        screen: Vec<u8>,
        /// The screen once the highlight is `k + 1` rows down, as a live agent's menu redraws it.
        moved: Vec<Vec<u8>>,
        writes: std::sync::Mutex<Vec<Vec<u8>>>,
        /// Every write as it is handed over, so a test can wait on a specific one.
        written: Option<tokio::sync::mpsc::UnboundedSender<Vec<u8>>>,
        signals: std::sync::Mutex<Vec<crate::terminal::TerminalSignal>>,
        fail_writes: std::sync::atomic::AtomicBool,
        write_attempts: std::sync::atomic::AtomicUsize,
    }

    impl crate::remote::backend::RemoteSessionBackend for FixedPane {
        fn list_sessions(&self) -> futures_util::future::BoxFuture<'_, Vec<String>> {
            Box::pin(async move { vec![self.session_id.clone()] })
        }
        fn describe_session<'a>(
            &'a self,
            session_id: &'a str,
        ) -> futures_util::future::BoxFuture<'a, Result<RemoteSessionDetails, String>> {
            Box::pin(async move {
                if session_id != self.session_id {
                    return Err("unknown session".to_string());
                }
                Ok(RemoteSessionDetails {
                    session_id: self.session_id.clone(),
                    workspace_id: None,
                    worktree_label: None,
                    worktree_path: None,
                    running: true,
                    cols: 100,
                    rows: 30,
                    hub_owned: false,
                })
            })
        }
        fn attach_with_sequence<'a>(
            &'a self,
            _session_id: &'a str,
            _after_sequence: Option<u64>,
        ) -> futures_util::future::BoxFuture<'a, Result<crate::terminal::SessionAttachment, String>>
        {
            Box::pin(async move {
                let (sender, receiver) = tokio::sync::broadcast::channel(1);
                std::mem::forget(sender);
                let writes = self.writes.lock().expect("writes");
                let screen =
                    crate::test_support::screen_after_moves(&self.screen, &self.moved, &writes);
                Ok(crate::terminal::SessionAttachment {
                    snapshot: crate::terminal::AttachmentSnapshot {
                        session_id: self.session_id.clone(),
                        history_start_sequence: Some(1),
                        history_end_sequence: Some(crate::test_support::pane_end_sequence(&writes)),
                        history: screen.clone(),
                        history_segments: vec![crate::terminal::HistorySegment {
                            cols: Some(100),
                            rows: Some(30),
                            bytes: screen,
                        }],
                        gap: None,
                        history_incomplete: false,
                    },
                    receiver,
                })
            })
        }
        fn write_input<'a>(
            &'a self,
            _session_id: &'a str,
            data: &'a [u8],
        ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
            self.write_attempts
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.fail_writes.load(std::sync::atomic::Ordering::SeqCst) {
                return Box::pin(async { Err("the write failed".to_string()) });
            }
            self.writes.lock().expect("writes").push(data.to_vec());
            if let Some(written) = &self.written {
                let _ = written.send(data.to_vec());
            }
            Box::pin(async { Ok(()) })
        }
        fn resize<'a>(
            &'a self,
            _session_id: &'a str,
            _cols: u16,
            _rows: u16,
        ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
            Box::pin(async { Err("this pane never resizes".to_string()) })
        }
        fn signal<'a>(
            &'a self,
            _session_id: &'a str,
            signal: crate::terminal::TerminalSignal,
        ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
            self.signals.lock().expect("signals").push(signal);
            Box::pin(async { Ok(()) })
        }
    }

    /// A pane whose menu highlight follows the arrow keys written to it: `moved[k]` is the screen
    /// once the highlight is `k + 1` rows down (see `test_support::highlight_moved_down`).
    fn moving_pane_backend(
        session_id: &str,
        screen: &str,
        moved: Vec<String>,
    ) -> (
        Arc<FixedPane>,
        tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
    ) {
        let pane_bytes = |screen: &str| screen.trim_end().replace('\n', "\r\n").into_bytes();
        let (written, writes) = tokio::sync::mpsc::unbounded_channel();
        let backend = Arc::new(FixedPane {
            session_id: session_id.to_string(),
            screen: pane_bytes(screen),
            moved: moved
                .iter()
                .map(|frame| pane_bytes(frame.as_str()))
                .collect(),
            writes: std::sync::Mutex::new(Vec::new()),
            written: Some(written),
            signals: std::sync::Mutex::new(Vec::new()),
            fail_writes: std::sync::atomic::AtomicBool::new(false),
            write_attempts: std::sync::atomic::AtomicUsize::new(0),
        });
        (backend, writes)
    }

    fn gateway_over(
        backend: &Arc<FixedPane>,
        services: Option<Arc<crate::daemon::MachineServices>>,
    ) -> Arc<RemoteGatewayState> {
        let mut state = RemoteGatewayState::new_with_backend(
            Arc::clone(backend) as Arc<dyn crate::remote::backend::RemoteSessionBackend>,
            crate::worktree::registry::WorkspaceRegistry::new(),
        );
        state.machine_services = services;
        Arc::new(state)
    }

    fn pane(session_id: &str, screen: &str) -> (Arc<FixedPane>, Arc<RemoteGatewayState>) {
        moving_pane(session_id, screen, Vec::new())
    }

    fn moving_pane(
        session_id: &str,
        screen: &str,
        moved: Vec<String>,
    ) -> (Arc<FixedPane>, Arc<RemoteGatewayState>) {
        let (backend, _writes) = moving_pane_backend(session_id, screen, moved);
        let state = gateway_over(&backend, None);
        (backend, state)
    }

    /// The pending prompt a read reports, and the revision it was read from.
    async fn pending_prompt(state: &Arc<RemoteGatewayState>, session_id: &str) -> (String, String) {
        let read = handle(
            state,
            AgentControlOp::Read {
                session_id: session_id.to_string(),
            },
        )
        .await
        .expect("read");
        let session = &read["session"];
        assert_eq!(session["agent"], "claude", "{read}");
        assert_eq!(session["state"], "blocked", "{read}");
        assert_eq!(session["stateSource"], "screen", "{read}");
        let prompt_id = session["pending"]["id"]
            .as_str()
            .expect("a pending prompt")
            .to_string();
        let revision = session["screenRevision"]
            .as_str()
            .expect("a screen revision")
            .to_string();
        (prompt_id, revision)
    }

    fn answer(
        session_id: &str,
        prompt_id: &str,
        revision: &str,
        request_id: Option<&str>,
    ) -> AgentControlOp {
        AgentControlOp::Answer {
            session_id: session_id.to_string(),
            prompt_id: prompt_id.to_string(),
            screen_revision: revision.to_string(),
            answer: ReferencePromptAnswer {
                option_index: Some(0),
                ..Default::default()
            },
            request_id: request_id.map(str::to_string),
        }
    }

    #[tokio::test]
    async fn an_answer_to_the_prompt_on_the_screen_is_typed() {
        let session_id = "agent-control-answer-ok";
        let (backend, state) = pane(session_id, CLAUDE_APPROVAL);
        let (prompt_id, revision) = pending_prompt(&state, session_id).await;

        let result = handle(&state, answer(session_id, &prompt_id, &revision, None))
            .await
            .expect("the answer is accepted");

        assert_eq!(result["receipt"]["stage"], "accepted", "{result}");
        assert!(
            !backend.writes.lock().expect("writes").is_empty(),
            "an accepted answer typed its keys"
        );
        let replay = handle(
            &state,
            answer(
                session_id,
                &prompt_id,
                &revision,
                Some("agent-control-answer-replay"),
            ),
        )
        .await
        .expect_err("a card is answered once");
        assert_eq!(
            replay.code,
            ScopeErrorCode::RequestConflict,
            "{}",
            replay.message
        );
    }

    #[tokio::test]
    async fn an_answer_for_a_screen_that_moved_on_types_nothing() {
        let session_id = "agent-control-answer-stale";
        let (backend, state) = pane(session_id, CLAUDE_APPROVAL);
        let (prompt_id, _) = pending_prompt(&state, session_id).await;

        let error = handle(
            &state,
            answer(session_id, &prompt_id, "not-the-current-revision", None),
        )
        .await
        .expect_err("a stale revision is refused");

        assert_eq!(
            error.code,
            ScopeErrorCode::RequestConflict,
            "{}",
            error.message
        );
        assert!(
            backend.writes.lock().expect("writes").is_empty(),
            "a refused answer typed nothing"
        );
    }

    #[tokio::test]
    async fn a_pane_no_prompt_reader_knows_cannot_be_answered() {
        let session_id = "agent-control-answer-shell";
        let (backend, state) = pane(session_id, "$ ");

        let error = handle(&state, answer(session_id, "any", "any", None))
            .await
            .expect_err("no reader knows a shell");

        assert_eq!(error.code, ScopeErrorCode::Unsupported, "{}", error.message);
        assert!(
            backend.writes.lock().expect("writes").is_empty(),
            "nothing was typed"
        );
    }

    /// A shell pane whose gateway has a companion store in a temp dir.
    fn team_pane(session_id: &str) -> (Arc<FixedPane>, Arc<RemoteGatewayState>, tempfile::TempDir) {
        let (backend, state) = pane(session_id, "$ ");
        let dir = tempfile::tempdir().expect("temp dir");
        use_team_machine_store_for_test(&state, dir.path().join(TEAM_MACHINE_STATE_FILE));
        (backend, state, dir)
    }

    #[tokio::test]
    async fn an_ask_opens_an_inbox_report_and_its_answer_is_mailed_not_typed_now() {
        use crate::agent_control::{AskPayload, InboxAnswerPayload};
        let session_id = "team-ask";
        let (backend, state, _dir) = team_pane(session_id);
        let asked = handle(
            &state,
            AgentControlOp::Ask(AskPayload {
                request_id: "ask-1".into(),
                session_id: session_id.into(),
                question: "Ship it?".into(),
                options: vec!["yes".into(), "no".into()],
                expires_at_ms: None,
                hold: Default::default(),
            }),
        )
        .await
        .expect("the ask opens");
        let item_id = asked["inbox"]["itemId"]
            .as_str()
            .expect("an item id")
            .to_string();
        let team = team_machine(&state).await.expect("the team machine");
        assert_eq!(
            team.open_asks.lock().get(session_id).copied(),
            Some(InboxDemand::NonBlocking)
        );

        let answered = handle(
            &state,
            AgentControlOp::InboxAnswer(InboxAnswerPayload {
                request_id: "answer-1".into(),
                ask_id: item_id.clone(),
                answer: String::new(),
                option_index: Some(0),
                sealed_payload: None,
            }),
        )
        .await
        .expect("the answer is recorded");
        assert_eq!(answered["inbox"]["status"], "answered", "{answered}");
        assert!(
            !answered["delivery"].is_null(),
            "a non-blocking answer becomes mail: {answered}"
        );
        assert!(team.open_asks.lock().get(session_id).is_none());
        let row = team
            .worker
            .store()
            .get(&format!("inbox-mail:{item_id}"))
            .expect("read")
            .expect("one mail row");
        assert!(
            row.text.ends_with(&format!("({item_id}): yes")),
            "{}",
            row.text
        );
        assert!(
            backend.writes.lock().expect("writes").is_empty(),
            "a pane never read idle is not typed into"
        );
    }

    /// The inbox item id `request_id` opens (the inbox derives it from the request id).
    fn inbox_item_id(request_id: &str) -> String {
        use sha2::{Digest, Sha256};
        format!("inbox-v1:{:x}", Sha256::digest(request_id.as_bytes()))
    }

    /// Waits for the inbox signal of one item: its ask was opened (or otherwise changed).
    async fn inbox_changed(changes: &mut tokio::sync::watch::Receiver<()>) {
        tokio::time::timeout(std::time::Duration::from_secs(10), changes.changed())
            .await
            .expect("the inbox item changes in time")
            .expect("the inbox signal stays open");
    }

    fn ask_payload(
        request_id: &str,
        session_id: &str,
        options: &[&str],
    ) -> ferryx_agent_control_proto::AskPayload {
        ferryx_agent_control_proto::AskPayload {
            request_id: request_id.into(),
            session_id: session_id.into(),
            question: "Deploy now?".into(),
            options: options.iter().map(|option| option.to_string()).collect(),
            expires_at_ms: None,
            hold: Default::default(),
        }
    }

    #[tokio::test]
    async fn team_ask_blocking_question_holds_and_returns_answer_and_honors_replace_key() {
        use crate::agent_control::{AskHold, InboxAnswerPayload};
        let session_id = "team-ask-held";
        let (backend, state, _dir) = team_pane(session_id);
        let team = team_machine(&state).await.expect("the team machine");
        let (first_id, second_id) = (inbox_item_id("ask-held-1"), inbox_item_id("ask-held-2"));
        let mut first_changes = team.inbox.subscribe(&first_id);
        let mut second_changes = team.inbox.subscribe(&second_id);
        let held = |request_id: &str| {
            let state = Arc::clone(&state);
            let payload = ask_payload(request_id, session_id, &["yes", "no"]);
            let hold = AskHold {
                blocking: true,
                replace_key: Some("deploy".into()),
                secret_request: None,
            };
            tokio::spawn(async move { team_ask(&state, payload, hold).await })
        };

        let first = held("ask-held-1");
        inbox_changed(&mut first_changes).await;
        let second = held("ask-held-2");
        inbox_changed(&mut second_changes).await;
        let replaced = first
            .await
            .expect("the first ask task")
            .expect_err("a replaced ask releases its caller");
        assert_eq!(
            replaced.code,
            ScopeErrorCode::RequestConflict,
            "{}",
            replaced.message
        );
        assert!(
            replaced.message.contains(&second_id),
            "the caller learns which ask replaced it: {}",
            replaced.message
        );

        let answered = handle(
            &state,
            AgentControlOp::InboxAnswer(InboxAnswerPayload {
                request_id: "answer-held".into(),
                ask_id: second_id.clone(),
                answer: String::new(),
                option_index: Some(1),
                sealed_payload: None,
            }),
        )
        .await
        .expect("the answer is recorded");
        assert!(
            answered["delivery"].is_null(),
            "a held caller gets the answer, not the mailbox: {answered}"
        );

        let reply = second
            .await
            .expect("the second ask task")
            .expect("the held ask returns its answer");
        assert_eq!(reply["inbox"]["itemId"], second_id.as_str(), "{reply}");
        assert_eq!(reply["inbox"]["status"], "answered", "{reply}");
        assert_eq!(reply["inbox"]["answer"], "no", "{reply}");
        assert_eq!(reply["inbox"]["selectedOption"], 1, "{reply}");
        assert!(team
            .worker
            .store()
            .get(&format!("inbox-mail:{second_id}"))
            .expect("read")
            .is_none());
        assert!(
            backend.writes.lock().expect("writes").is_empty(),
            "an ask types nothing into the pane"
        );
    }

    #[tokio::test]
    async fn team_ask_blocking_secret_request_returns_sealed_envelope_and_refuses_no_wait() {
        use crate::agent_control::inbox::{AnswerPayload, SealedSecretEnvelope};
        use crate::agent_control::secret_seal::{self, RecipientKey};
        use crate::agent_control::{AskHold, AskSecretRequest, InboxAnswerPayload};
        use base64::{engine::general_purpose::STANDARD, Engine as _};
        const MACHINE: [u8; 32] = [7; 32];
        let session_id = "team-ask-secret";
        let (backend, state, _dir) = team_pane(session_id);
        let team = team_machine(&state).await.expect("the team machine");
        let key = RecipientKey::generate();
        let secret_hold = |blocking: bool| AskHold {
            blocking,
            replace_key: None,
            secret_request: Some(AskSecretRequest {
                secret_name: "GITHUB_TOKEN".into(),
                ephemeral_pubkey_b64: key.public_b64(),
                machine_attach_pubkey_b64: STANDARD.encode(MACHINE),
            }),
        };

        let refused = team_ask(
            &state,
            ask_payload("ask-secret-no-wait", session_id, &[]),
            secret_hold(false),
        )
        .await
        .expect_err("a secret request that would not wait is refused");
        assert_eq!(
            refused.code,
            ScopeErrorCode::InvalidRequest,
            "{}",
            refused.message
        );

        let item_id = inbox_item_id("ask-secret-1");
        let mut changes = team.inbox.subscribe(&item_id);
        let held = {
            let state = Arc::clone(&state);
            let hold = secret_hold(true);
            tokio::spawn(async move {
                team_ask(&state, ask_payload("ask-secret-1", session_id, &[]), hold).await
            })
        };
        inbox_changed(&mut changes).await;

        let plaintext = handle(
            &state,
            AgentControlOp::InboxAnswer(InboxAnswerPayload {
                request_id: "answer-plain".into(),
                ask_id: item_id.clone(),
                answer: "hunter2".into(),
                option_index: None,
                sealed_payload: None,
            }),
        )
        .await
        .expect_err("plaintext never answers a secret request");
        assert_eq!(
            plaintext.code,
            ScopeErrorCode::InvalidRequest,
            "{}",
            plaintext.message
        );

        let sealed = secret_seal::seal(
            &MACHINE,
            &item_id,
            "GITHUB_TOKEN",
            &key.public_bytes(),
            b"s3cr3t",
        )
        .expect("seal");
        let item = {
            let inbox = team.inbox.clone();
            let id = item_id.clone();
            team_blocking(move || inbox.get(&id).map_err(inbox_scope_error))
                .await
                .expect("the open item")
        };
        let answer = AnswerPayload {
            answer: None,
            sealed_payload: Some(sealed.clone()),
        };
        let answered = record_inbox_answer(&state, &team, item, "answer-sealed".into(), answer)
            .await
            .expect("the sealed answer is recorded");
        assert!(
            answered["delivery"].is_null(),
            "a secret answer is never mail: {answered}"
        );

        let reply = held
            .await
            .expect("the ask task")
            .expect("the held ask returns the sealed envelope");
        assert_eq!(reply["inbox"]["status"], "answered", "{reply}");
        assert!(
            reply["inbox"].get("answer").is_none(),
            "no plaintext field: {reply}"
        );
        assert!(
            !reply.to_string().contains("s3cr3t"),
            "the reply carries only ciphertext"
        );
        let envelope: SealedSecretEnvelope =
            serde_json::from_value(reply["inbox"]["sealedPayload"].clone())
                .expect("a sealed envelope");
        assert!(
            envelope == sealed,
            "the responder's envelope is returned unchanged"
        );
        let opened = secret_seal::open(&envelope, &MACHINE, &item_id, "GITHUB_TOKEN", &key)
            .expect("it opens");
        assert_eq!(opened.as_slice(), b"s3cr3t");
        assert!(team
            .worker
            .store()
            .get(&format!("inbox-mail:{item_id}"))
            .expect("read")
            .is_none());
        assert!(
            backend.writes.lock().expect("writes").is_empty(),
            "a secret ask types nothing into the pane"
        );
    }

    #[tokio::test]
    async fn a_stale_triage_undo_is_a_request_conflict_and_the_mark_persists() {
        use crate::agent_control::{TriagePayload, TriageState};
        let session_id = "team-triage";
        let (_backend, state, dir) = team_pane(session_id);
        let triage = |request_id: &str, state: TriageState, revision: u64| {
            AgentControlOp::Triage(TriagePayload {
                request_id: request_id.into(),
                session_id: session_id.into(),
                state,
                snooze_until_ms: None,
                expected_episode: None,
                expected_revision: Some(revision),
            })
        };
        let done = handle(&state, triage("done-1", TriageState::Done, 0))
            .await
            .expect("done");
        assert_eq!(done["session"]["triage"]["state"], "done", "{done}");
        assert_eq!(done["session"]["triage"]["triageRevision"], 1, "{done}");

        let stale = handle(&state, triage("undo-stale", TriageState::Open, 0))
            .await
            .expect_err("a stale undo");
        assert_eq!(
            stale.code,
            ScopeErrorCode::RequestConflict,
            "{}",
            stale.message
        );
        assert_eq!(
            state.agent_events.triage(session_id).state(),
            TriageState::Done,
            "a refused undo changed nothing"
        );

        let undone = handle(&state, triage("undo-1", TriageState::Open, 1))
            .await
            .expect("undo");
        assert_eq!(undone["session"]["triage"]["state"], "open", "{undone}");
        let stored = crate::remote::companion_state::CompanionStateStore::open(
            dir.path().join(TEAM_MACHINE_STATE_FILE),
        )
        .expect("store")
        .snapshot()
        .expect("snapshot");
        let mark = &stored.session_triage[session_id];
        assert_eq!((mark.revision, mark.settled_at_ms), (2, None));
    }

    #[tokio::test]
    async fn a_scheduled_send_to_a_busy_pane_queues_and_types_nothing() {
        use crate::agent_control::{ClearUnknownDraftPayload, ScheduledSendPayload, SendMode};
        let session_id = "team-send";
        let (backend, state, _dir) = team_pane(session_id);
        let queued = handle(
            &state,
            AgentControlOp::ScheduledSend(ScheduledSendPayload {
                request_id: "send-1".into(),
                session_id: session_id.into(),
                text: "run the tests".into(),
                mode: SendMode::AfterTurn,
            }),
        )
        .await
        .expect("the send is queued");
        assert_eq!(queued["requestId"], "send-1", "{queued}");
        assert!(!queued["delivery"].is_null(), "{queued}");
        assert!(
            backend.writes.lock().expect("writes").is_empty(),
            "a pane never read idle is not typed into"
        );

        let cleared = handle(
            &state,
            AgentControlOp::ClearUnknownDraft(ClearUnknownDraftPayload {
                request_id: "clear-1".into(),
                session_id: session_id.into(),
                draft_request_id: "never-sent".into(),
            }),
        )
        .await
        .expect("clearing types nothing");
        assert_eq!(cleared["cleared"], true, "{cleared}");
        assert!(backend.writes.lock().expect("writes").is_empty());
    }

    /// The daemon's own send dispatcher, with its `mutation.failed` events handed to the test.
    struct RecordingDispatcher {
        inner: DaemonSendDispatcher,
        failed: tokio::sync::mpsc::UnboundedSender<
            crate::remote::machine_protocol::MutationFailedEvent,
        >,
    }

    impl crate::agent_control::send_queue::SendDispatcher for RecordingDispatcher {
        fn deliver(
            &self,
            row: crate::agent_control::send_queue::QueuedSend,
        ) -> futures_util::future::BoxFuture<
            'static,
            crate::agent_control::send_queue::DispatchOutcome,
        > {
            crate::agent_control::send_queue::SendDispatcher::deliver(&self.inner, row)
        }

        fn interrupt(
            &self,
            session_id: String,
            request_id: String,
        ) -> futures_util::future::BoxFuture<'static, Result<(), String>> {
            crate::agent_control::send_queue::SendDispatcher::interrupt(
                &self.inner,
                session_id,
                request_id,
            )
        }

        fn draft_hold(
            &self,
            session_id: &str,
        ) -> Option<crate::agent_control::send_queue::QueueReason> {
            crate::agent_control::send_queue::SendDispatcher::draft_hold(&self.inner, session_id)
        }

        fn alive(&self, session_id: String) -> futures_util::future::BoxFuture<'static, bool> {
            crate::agent_control::send_queue::SendDispatcher::alive(&self.inner, session_id)
        }

        fn mutation_failed(&self, event: crate::remote::machine_protocol::MutationFailedEvent) {
            let _ = self.failed.send(event);
        }
    }

    /// Queues a paired device's send to a pane that never read idle, lets `withdraw` take the
    /// device's authority away, then makes the pane ready: the drain must refuse the row before
    /// its first byte, fail it `UNAUTHORIZED` and tell clients, and audit it under the device.
    async fn a_withdrawn_sender_is_refused_at_drain(
        session_id: &str,
        expected_audit_code: &str,
        withdraw: impl FnOnce(&RemoteGatewayState, &str),
    ) {
        use crate::agent_control::send_queue::{
            SendDispatcher, SendQueueStore, SendQueueWorker, SendStatus, UNAUTHORIZED,
        };
        use crate::agent_control::{ScheduledSendPayload, SendMode};
        let (backend, state) = pane(session_id, "$ ");
        state
            .set_agent_control(true, Vec::new())
            .expect("enable in memory");
        let pin = state
            .auth_manager
            .issue_test_grant(
                crate::remote::auth::DevicePermission::Control,
                crate::remote::auth::DeviceAccessScope::Machine,
            )
            .expect("machine control pin");
        let (_token, device) = state
            .auth_manager
            .exchange_pairing_code(&pin, "hub")
            .expect("exchange");
        let dir = tempfile::tempdir().expect("temp dir");
        let store = Arc::new(
            crate::remote::companion_state::CompanionStateStore::open(
                dir.path().join(TEAM_MACHINE_STATE_FILE),
            )
            .expect("store"),
        );
        let (failed, mut failures) = tokio::sync::mpsc::unbounded_channel();
        let dispatcher: Arc<dyn SendDispatcher> = Arc::new(RecordingDispatcher {
            inner: DaemonSendDispatcher {
                state: Arc::downgrade(&state),
            },
            failed,
        });
        let worker = SendQueueWorker::new(
            SendQueueStore::new(store),
            None,
            Arc::clone(&state.agent_events),
            dispatcher,
            Arc::new(|| reference_input::SystemReferenceClock.now_ms()),
        );
        let queued = worker
            .submit(
                ScheduledSendPayload {
                    request_id: "late-1".into(),
                    session_id: session_id.into(),
                    text: "run the tests".into(),
                    mode: SendMode::AfterTurn,
                },
                Some(device.id.clone()),
            )
            .await
            .expect("the send is queued");
        assert!(
            matches!(queued.status, SendStatus::Queued { .. }),
            "a pane never read idle holds the send"
        );
        assert_eq!(
            queued.submitted_by_device_id.as_deref(),
            Some(device.id.as_str())
        );

        withdraw(&*state, &device.id);
        // Ready before the worker starts, so its startup drain is the drain under test.
        state.agent_events.publish(reading(
            session_id,
            AgentControlState::Idle,
            AgentStateSource::Screen,
        ));
        tokio::spawn(Arc::clone(&worker).run());
        let event = tokio::time::timeout(std::time::Duration::from_secs(10), failures.recv())
            .await
            .expect("the drain settles the row")
            .expect("a mutation.failed event");
        assert_eq!(
            (
                event.request_id.as_str(),
                event.kind.as_str(),
                event.code.as_str()
            ),
            ("late-1", "scheduledSend", UNAUTHORIZED)
        );
        let row = worker
            .store()
            .get("late-1")
            .expect("read")
            .expect("the row");
        assert!(matches!(row.status, SendStatus::Failed { ref code, .. } if code == UNAUTHORIZED));
        assert_eq!(
            backend
                .write_attempts
                .load(std::sync::atomic::Ordering::SeqCst),
            0,
            "zero bytes typed"
        );
        assert!(backend.writes.lock().expect("writes").is_empty());
        let audit = state.agent_control_audit.recent();
        let record = audit.last().expect("the refused delivery is audited");
        assert_eq!(
            (record.device_id.as_str(), record.code.as_str()),
            (device.id.as_str(), expected_audit_code)
        );
    }

    #[tokio::test]
    async fn a_scheduled_send_is_refused_at_drain_once_agent_control_is_off() {
        a_withdrawn_sender_is_refused_at_drain(
            "team-send-switch-off",
            "FORBIDDEN",
            |state, _device_id| {
                state
                    .set_agent_control(false, Vec::new())
                    .expect("disable in memory");
            },
        )
        .await;
    }

    #[tokio::test]
    async fn a_scheduled_send_is_refused_at_drain_once_its_device_is_revoked() {
        a_withdrawn_sender_is_refused_at_drain(
            "team-send-revoked",
            "UNAUTHORIZED",
            |state, device_id| {
                assert!(state.auth_manager.revoke_device(device_id).expect("revoke"));
            },
        )
        .await;
    }

    #[tokio::test]
    async fn stop_presses_the_interrupt_key_and_never_signals() {
        let session_id = "agent-control-stop";
        let (backend, state) = pane(session_id, CLAUDE_APPROVAL);

        handle(
            &state,
            AgentControlOp::Stop {
                session_id: session_id.to_string(),
                request_id: None,
            },
        )
        .await
        .expect("stop is accepted");

        assert_eq!(
            backend.writes.lock().expect("writes").clone(),
            vec![b"\x1b".to_vec()]
        );
        assert!(
            backend.signals.lock().expect("signals").is_empty(),
            "stop must never signal the process"
        );
        assert!(backend
            .list_sessions()
            .await
            .contains(&session_id.to_string()));
    }

    #[tokio::test]
    async fn a_person_who_just_typed_blocks_supervisor_input() {
        let session_id = "agent-control-human-typing";
        let (backend, state) = pane(session_id, "$ ");
        reference_chat_runtime()
            .input
            .note_raw_input(session_id, reference_input::SystemReferenceClock.now_ms());

        let error = handle(
            &state,
            AgentControlOp::Send {
                session_id: session_id.to_string(),
                text: "echo hi".into(),
                request_id: Some("human-1".into()),
            },
        )
        .await
        .expect_err("a recent keystroke is a conflict");

        assert_eq!(
            error.code,
            ScopeErrorCode::ControlConflict,
            "{}",
            error.message
        );
        assert_eq!(
            backend
                .write_attempts
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        assert!(backend.writes.lock().expect("writes").is_empty());
    }

    #[tokio::test]
    async fn typing_in_another_pane_does_not_allow_a_supervisor_send_after_500ms() {
        let session_id = "agent-control-human-cross-pane";
        let (backend, state) = pane(session_id, "$ ");
        let now = reference_input::SystemReferenceClock.now_ms();
        let input = &reference_chat_runtime().input;
        // Model A's key, then B's key 500ms later without sleeping. B's note used to prune
        // A's stamp, letting the real Send path write into a pane a person was still using.
        input.note_raw_input(session_id, now - 500);
        input.note_raw_input("agent-control-human-cross-pane-other", now);

        let error = handle(&state, send_op(session_id, "human-cross-pane-send"))
            .await
            .expect_err("another pane's input must not bypass the human-typing guard");

        assert_eq!(
            error.code,
            ScopeErrorCode::ControlConflict,
            "{}",
            error.message
        );
        assert_eq!(
            backend
                .write_attempts
                .load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the supervisor must never reach the backend writer"
        );
        assert!(backend.writes.lock().expect("writes").is_empty());
        assert!(backend.signals.lock().expect("signals").is_empty());
    }

    #[test]
    fn the_cross_pane_human_typing_guard_expires_at_exactly_its_window() {
        let input = reference_input::ReferenceInputQueue::new();
        let typed_at = 1_000;
        input.note_raw_input("human-boundary-a", typed_at);
        input.note_raw_input("human-boundary-b", typed_at + 500);

        for elapsed in [500, policy::HUMAN_TYPING_WINDOW_MS - 1] {
            let error = refuse_if_human_typing_at(&input, "human-boundary-a", typed_at + elapsed)
                .expect_err("A remains protected even though B was typed into");
            assert_eq!(
                error.code,
                ScopeErrorCode::ControlConflict,
                "elapsed={elapsed}"
            );
        }
        // No new note prunes A here: the guard itself must stop refusing at the boundary.
        assert_eq!(input.last_raw_input_ms("human-boundary-a"), Some(typed_at));
        for elapsed in [
            policy::HUMAN_TYPING_WINDOW_MS,
            policy::HUMAN_TYPING_WINDOW_MS + 1,
        ] {
            assert!(
                refuse_if_human_typing_at(&input, "human-boundary-a", typed_at + elapsed).is_ok(),
                "elapsed={elapsed}"
            );
        }
        assert!(refuse_if_human_typing_at(&input, "never-typed", typed_at).is_ok());
    }

    #[tokio::test]
    async fn an_outcome_unknown_send_is_not_retried() {
        let session_id = "agent-control-outcome-unknown";
        let (backend, state) = pane(session_id, "$ ");
        backend
            .fail_writes
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let op = AgentControlOp::Send {
            session_id: session_id.to_string(),
            text: "echo hi".into(),
            request_id: Some("unknown-1".into()),
        };

        let first = handle(&state, op.clone())
            .await
            .expect_err("the write failed");
        assert_eq!(
            first.code,
            ScopeErrorCode::OperationOutcomeUnknown,
            "{}",
            first.message
        );
        let attempts = backend
            .write_attempts
            .load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(attempts, 1);

        let second = handle(&state, op)
            .await
            .expect_err("the same id is not typed again");
        assert_eq!(
            second.code,
            ScopeErrorCode::OperationOutcomeUnknown,
            "{}",
            second.message
        );
        assert_eq!(
            backend
                .write_attempts
                .load(std::sync::atomic::Ordering::SeqCst),
            attempts,
            "outcome-unknown is held and never replayed"
        );
    }

    #[tokio::test]
    async fn a_revoked_authorizer_types_nothing() {
        let session_id = "agent-control-revoked-midway";
        let (backend, state) = pane(session_id, "$ ");
        let authorize = Arc::new(|| {
            Err(reference_chat_scope(
                ScopeErrorCode::Unauthorized,
                "the caller's device is no longer authorized",
            ))
        });

        let error = handle_as(
            &state,
            AgentControlOp::Send {
                session_id: session_id.to_string(),
                text: "echo hi".into(),
                request_id: Some("revoked-1".into()),
            },
            "dev-revoked",
            Some(authorize),
        )
        .await
        .expect_err("a revoke before the first byte types nothing");

        assert_eq!(
            error.code,
            ScopeErrorCode::Unauthorized,
            "{}",
            error.message
        );
        assert!(backend.writes.lock().expect("writes").is_empty());
        let audit = state.agent_control_audit.recent();
        let record = audit.last().expect("the refusal is audited");
        assert_eq!(record.device_id, "dev-revoked");
        assert_eq!(record.op, "send");
        assert_eq!(record.code, "UNAUTHORIZED");
    }

    /// A device holding a machine Control grant is refused until the owner turns agent control on.
    #[tokio::test]
    async fn a_disabled_policy_refuses_injection() {
        let session_id = "agent-control-disabled-policy";
        let (backend, state) = pane(session_id, "$ ");
        let pin = state
            .auth_manager
            .issue_test_grant(
                crate::remote::auth::DevicePermission::Control,
                crate::remote::auth::DeviceAccessScope::Machine,
            )
            .expect("machine control pin");
        let (token, _device) = state
            .auth_manager
            .exchange_pairing_code(&pin, "hub")
            .expect("exchange");
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {token}").parse().expect("header"),
        );
        let send = |request_id: &str| {
            Ok(Json(SendBody {
                text: "echo hi".into(),
                request_id: Some(request_id.into()),
                observe_ms: None,
                supervisor_fence: None,
                supervisor_account: None,
                supervisor_id: None,
            }))
        };

        assert!(
            !state.agent_control_policy.enabled(),
            "agent control is off on a fresh state"
        );
        let refused = http_send(
            State(Arc::clone(&state)),
            headers.clone(),
            AxumPath(session_id.to_string()),
            send("disabled-1"),
        )
        .await;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        let body: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(refused.into_body(), 64 * 1024)
                .await
                .expect("body"),
        )
        .expect("json");
        assert_eq!(body["error"]["code"], "FORBIDDEN", "{body}");
        assert_eq!(
            backend
                .write_attempts
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        assert!(backend.writes.lock().expect("writes").is_empty());

        state
            .set_agent_control(true, Vec::new())
            .expect("enable in memory");
        let accepted = http_send(
            State(Arc::clone(&state)),
            headers,
            AxumPath(session_id.to_string()),
            send("enabled-1"),
        )
        .await;
        assert_eq!(accepted.status(), StatusCode::OK);
        assert!(
            !backend.writes.lock().expect("writes").is_empty(),
            "the enabled send typed its keys"
        );
    }

    fn supervisor(
        account: &str,
        fence: u64,
    ) -> Option<ferryx_agent_control_proto::fence::SupervisorFence> {
        Some(ferryx_agent_control_proto::fence::SupervisorFence::new(
            account, fence,
        ))
    }

    fn send_op(session_id: &str, request_id: &str) -> AgentControlOp {
        AgentControlOp::Send {
            session_id: session_id.to_string(),
            text: "echo hi".into(),
            request_id: Some(request_id.into()),
        }
    }

    fn error_code(response: &crate::daemon::protocol::DaemonResponse) -> Option<&str> {
        match response {
            crate::daemon::protocol::DaemonResponse::Error { code, .. } => code.as_deref(),
            _ => None,
        }
    }

    #[tokio::test]
    async fn a_stale_supervisor_fence_is_refused_and_leaves_the_pane_untouched() {
        let session_id = "agent-control-fence-stale";
        let (backend, state) = pane(session_id, "$ ");

        let newer = handle_fenced(
            &state,
            send_op(session_id, "fence-2"),
            supervisor("user-1", 2),
        )
        .await;
        assert!(
            matches!(
                newer,
                crate::daemon::protocol::DaemonResponse::AgentControlOk { .. }
            ),
            "{newer:?}"
        );
        let typed = backend
            .write_attempts
            .load(std::sync::atomic::Ordering::SeqCst);
        assert!(typed > 0, "the current holder's send typed");

        let stale = handle_fenced(
            &state,
            send_op(session_id, "fence-1"),
            supervisor("user-1", 1),
        )
        .await;
        assert_eq!(
            error_code(&stale),
            Some("STALE_SUPERVISOR_FENCE"),
            "{stale:?}"
        );
        assert_eq!(
            backend
                .write_attempts
                .load(std::sync::atomic::Ordering::SeqCst),
            typed,
            "a stale supervisor typed nothing"
        );
        assert_eq!(state.supervisor_fence.max_for("user-1").await, 2);
        let audit = state.agent_control_audit.recent();
        assert_eq!(
            audit.last().expect("the refusal is audited").code,
            "STALE_SUPERVISOR_FENCE"
        );
    }

    #[tokio::test]
    async fn an_equal_fence_passes_and_a_request_without_one_is_never_fenced() {
        let session_id = "agent-control-fence-manual";
        let (backend, state) = pane(session_id, "$ ");
        state
            .supervisor_fence
            .admit(&supervisor("user-1", 9).unwrap())
            .await
            .unwrap();

        let same = handle_fenced(
            &state,
            send_op(session_id, "fence-9"),
            supervisor("user-1", 9),
        )
        .await;
        assert!(
            matches!(
                same,
                crate::daemon::protocol::DaemonResponse::AgentControlOk { .. }
            ),
            "the holder's own fence is not stale: {same:?}"
        );
        let after_holder = backend
            .write_attempts
            .load(std::sync::atomic::Ordering::SeqCst);
        // A person's or an older hub's request carries no fence: accepted after the max rose.
        let manual = handle_fenced(&state, send_op(session_id, "manual-1"), None).await;
        assert!(
            matches!(
                manual,
                crate::daemon::protocol::DaemonResponse::AgentControlOk { .. }
            ),
            "{manual:?}"
        );
        assert!(
            backend
                .write_attempts
                .load(std::sync::atomic::Ordering::SeqCst)
                > after_holder
        );
    }

    #[tokio::test]
    async fn a_paired_send_with_a_stale_fence_is_refused_before_typing() {
        let session_id = "agent-control-fence-paired";
        let (backend, state) = pane(session_id, "$ ");
        state
            .set_agent_control(true, Vec::new())
            .expect("enable in memory");
        let pin = state
            .auth_manager
            .issue_test_grant(
                crate::remote::auth::DevicePermission::Control,
                crate::remote::auth::DeviceAccessScope::Machine,
            )
            .expect("machine control pin");
        let (token, _device) = state
            .auth_manager
            .exchange_pairing_code(&pin, "hub")
            .expect("exchange");
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {token}").parse().expect("header"),
        );
        let pushed = http_supervisor_fence(
            State(Arc::clone(&state)),
            headers.clone(),
            Ok(Json(FenceBody {
                account: "user-1".into(),
                fence: 5,
                supervisor_id: None,
            })),
        )
        .await;
        assert_eq!(pushed.status(), StatusCode::OK);

        let refused = http_send(
            State(Arc::clone(&state)),
            headers.clone(),
            AxumPath(session_id.to_string()),
            Ok(Json(SendBody {
                text: "echo hi".into(),
                request_id: Some("paired-stale".into()),
                observe_ms: None,
                supervisor_fence: Some(4),
                supervisor_account: Some("user-1".into()),
                supervisor_id: None,
            })),
        )
        .await;
        assert_eq!(refused.status(), StatusCode::CONFLICT);
        let body: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(refused.into_body(), 64 * 1024)
                .await
                .expect("body"),
        )
        .expect("json");
        assert_eq!(body["error"]["code"], "STALE_SUPERVISOR_FENCE", "{body}");
        assert_eq!(
            backend
                .write_attempts
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );

        // A lower fence push is refused too: the old holder cannot lower the maximum.
        let lowered = http_supervisor_fence(
            State(Arc::clone(&state)),
            headers.clone(),
            Ok(Json(FenceBody {
                account: "user-1".into(),
                fence: 3,
                supervisor_id: None,
            })),
        )
        .await;
        assert_eq!(lowered.status(), StatusCode::CONFLICT);

        // Another bot's lease has its own fence sequence: its first fence is not stale
        // against the default bot's maximum, and the answer names the bot.
        let work = http_supervisor_fence(
            State(Arc::clone(&state)),
            headers.clone(),
            Ok(Json(FenceBody {
                account: "user-1".into(),
                fence: 1,
                supervisor_id: Some("work".into()),
            })),
        )
        .await;
        assert_eq!(work.status(), StatusCode::OK);
        let body: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(work.into_body(), 64 * 1024)
                .await
                .expect("body"),
        )
        .expect("json");
        assert_eq!(
            body,
            serde_json::json!({ "account": "user-1", "fence": 1, "supervisorId": "work" })
        );
        assert_eq!(state.supervisor_fence.max_for("user-1").await, 5);
        // A malformed bot id is refused before anything is typed.
        let malformed = http_send(
            State(Arc::clone(&state)),
            headers.clone(),
            AxumPath(session_id.to_string()),
            Ok(Json(SendBody {
                text: "echo hi".into(),
                request_id: Some("paired-malformed".into()),
                observe_ms: None,
                supervisor_fence: Some(9),
                supervisor_account: Some("user-1".into()),
                supervisor_id: Some("../work".into()),
            })),
        )
        .await;
        assert_ne!(malformed.status(), StatusCode::OK);
        let body: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(malformed.into_body(), 64 * 1024)
                .await
                .expect("body"),
        )
        .expect("json");
        assert_eq!(body["error"]["code"], "INVALID_REQUEST", "{body}");
        assert_eq!(
            backend
                .write_attempts
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );

        let manual = http_send(
            State(Arc::clone(&state)),
            headers,
            AxumPath(session_id.to_string()),
            Ok(Json(SendBody {
                text: "echo hi".into(),
                request_id: Some("paired-manual".into()),
                observe_ms: None,
                supervisor_fence: None,
                supervisor_account: None,
                supervisor_id: None,
            })),
        )
        .await;
        assert_eq!(
            manual.status(),
            StatusCode::OK,
            "a send without a fence is never fenced"
        );
    }

    #[tokio::test]
    async fn http_team_refuses_non_string_supervisor_id() {
        let session_id = "agent-control-team-bad-bot";
        let (_backend, state) = pane(session_id, "$ ");
        state
            .set_agent_control(true, Vec::new())
            .expect("enable in memory");
        let pin = state
            .auth_manager
            .issue_test_grant(
                crate::remote::auth::DevicePermission::Control,
                crate::remote::auth::DeviceAccessScope::Machine,
            )
            .expect("machine control pin");
        let (token, _device) = state
            .auth_manager
            .exchange_pairing_code(&pin, "hub")
            .expect("exchange");
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {token}").parse().expect("header"),
        );
        let overlong = "a".repeat(33);
        for bad in [
            serde_json::json!(null),
            serde_json::json!(123),
            serde_json::json!(true),
            serde_json::json!([]),
            serde_json::json!({}),
            serde_json::json!(""),
            serde_json::json!("Work"),
            serde_json::json!("../x"),
            serde_json::json!("1abc"),
            serde_json::json!(overlong),
        ] {
            let response = http_team(
                State(Arc::clone(&state)),
                headers.clone(),
                AxumPath("triage".to_string()),
                Ok(Json(serde_json::json!({
                    "requestId": "r-bad-bot",
                    "sessionId": session_id,
                    "state": "done",
                    "supervisorId": bad,
                }))),
            )
            .await;
            assert_ne!(response.status(), StatusCode::OK, "accepted {bad}");
            let body: serde_json::Value = serde_json::from_slice(
                &axum::body::to_bytes(response.into_body(), 64 * 1024)
                    .await
                    .expect("body"),
            )
            .expect("json");
            assert_eq!(body["error"]["code"], "INVALID_REQUEST", "{bad}: {body}");
        }
    }

    #[tokio::test]
    async fn events_and_wait_replay_a_gap_and_a_matching_reading() {
        let session_id = "agent-control-gap";
        let (_backend, state) = pane(session_id, "$ ");
        for index in 0..=events::AGENT_EVENT_RETAIN {
            state.agent_events.publish(events::ObservationDraft {
                session_id: session_id.to_string(),
                state: if index % 2 == 0 {
                    AgentControlState::Working
                } else {
                    AgentControlState::Idle
                },
                state_source: AgentStateSource::Screen,
                tier: AgentTier::Screen,
                prompt_id: None,
                kind: None,
                screen_revision: Some(format!("rev-{index}")),
                workspace_id: None,
                outcome: None,
                lease_expires_at_ms: None,
                interrupted: false,
            });
        }

        let gapped = handle(
            &state,
            AgentControlOp::Events {
                instance: None,
                after: 0,
            },
        )
        .await
        .expect("a fallen cursor is still a successful replay");
        assert_eq!(gapped["gap"], true, "{gapped}");
        assert!(!gapped["snapshot"].as_array().unwrap().is_empty());

        let waited = handle(
            &state,
            AgentControlOp::Wait {
                session_id: session_id.to_string(),
                until: "any".into(),
                instance: None,
                after_revision: None,
                after: 0,
                timeout_ms: 1_000,
            },
        )
        .await
        .expect("wait reports the gap instead of blocking");
        assert_eq!(waited["gap"], true, "{waited}");

        let latest = state.agent_events.latest(session_id).unwrap();
        let tail = handle(
            &state,
            AgentControlOp::Events {
                instance: Some(state.agent_events.instance().to_owned()),
                after: latest.sequence.saturating_sub(1),
            },
        )
        .await
        .expect("a cursor inside the tail replays");
        assert_eq!(tail["gap"], false, "{tail}");
        assert!(!tail["events"].as_array().unwrap().is_empty());
    }

    const CODEX_APPROVAL: &str =
        include_str!("../../../crates/ferryx-remote-chat/src/fixtures/codex/approval-command.txt");

    /// A Slack approval click answers the card that is on the pane. The click carries the
    /// prompt id and the screen revision the owner saw, and the answer goes through the
    /// same handler as every other agent-control answer.
    #[cfg(feature = "hub")]
    #[tokio::test]
    async fn a_slack_approval_answers_a_claude_card_and_a_codex_card() {
        for (session_id, screen) in [
            ("slack-approval-claude", CLAUDE_APPROVAL),
            ("slack-approval-codex", CODEX_APPROVAL),
        ] {
            let (backend, state) = pane(session_id, screen);
            let read = handle(
                &state,
                AgentControlOp::Read {
                    session_id: session_id.to_string(),
                },
            )
            .await
            .expect("read");
            let prompt_id = read["session"]["pending"]["id"]
                .as_str()
                .unwrap_or_else(|| panic!("pending prompt: {read}"))
                .to_string();
            let revision = read["session"]["screenRevision"]
                .as_str()
                .unwrap_or_else(|| panic!("revision: {read}"))
                .to_string();
            let payload = serde_json::json!({
                "type": "block_actions",
                "user": {"id": "UOWNER"},
                "actions": [{
                    "value": format!("ferryx:approval:{session_id}:{prompt_id}:{revision}:0:once")
                }]
            });
            let op = ferryx_hub::chat::approval::slack_approval_op(&payload, "UOWNER", "local")
                .expect("owner click")
                .expect("an approval op");
            let mapped = crate::hub_runtime::to_agent_control_op(&op).expect("daemon op");
            let result = handle(&state, mapped)
                .await
                .expect("the slack approval is typed");
            assert_eq!(result["receipt"]["stage"], "accepted", "{result}");
            assert!(
                !backend.writes.lock().expect("writes").is_empty(),
                "{session_id} typed the approval"
            );
        }
    }

    const CODEX_MENU: &str =
        include_str!("../../../crates/ferryx-remote-chat/src/fixtures/codex/menu.txt");

    async fn desktop_prompt(
        state: &Arc<RemoteGatewayState>,
        session_id: &str,
    ) -> crate::daemon::protocol::AgentPromptView {
        prompt_get(state, session_id, Some("codex".into()))
            .await
            .expect("the screen is readable")
            .expect("the menu is a prompt")
    }

    /// Keep the real daemon journal, but use the deterministic screen backend for prompt reads.
    async fn durable_prompt_pane(
        session_id: &str,
        screen: &str,
    ) -> (tempfile::TempDir, Arc<FixedPane>, Arc<RemoteGatewayState>) {
        let (root, services) = ferryx_foundation::blocking::run_blocking(|| {
            let root = tempfile::tempdir().expect("temporary daemon root");
            let server = crate::daemon::server::DaemonServer::new_with_paths(
                Some(root.path().join("config")),
                Some(root.path().join("auth")),
            );
            let services = server
                .remote_state()
                .machine_services
                .clone()
                .expect("daemon services");
            Ok((root, services))
        })
        .await
        .expect("daemon journal");
        let (backend, mut state) = pane(session_id, screen);
        Arc::get_mut(&mut state)
            .expect("unpublished gateway")
            .machine_services = Some(services);
        (root, backend, state)
    }

    fn stored_prompt(revision: String) -> crate::daemon::protocol::AgentPromptView {
        crate::daemon::protocol::AgentPromptView {
            prompt_id: "durable-card".into(),
            screen_revision: revision,
            question: "Resume the pending operation?".into(),
            options: vec![crate::daemon::protocol::AgentPromptViewOption {
                key: "0".into(),
                label: "Resume".into(),
            }],
            kind: crate::daemon::protocol::AgentPromptViewKind::Approval,
            needs_confirmation: true,
            answer_status: None,
        }
    }

    async fn store_prompt(
        state: &Arc<RemoteGatewayState>,
        session_id: &str,
        view: &crate::daemon::protocol::AgentPromptView,
    ) {
        let input = pending_input_of(session_id, view);
        on_pending_journal(state, move |journal| {
            crate::agent_control::pending_input::open(journal, input, pending_now_secs())
        })
        .await
        .expect("journal installed")
        .expect("card persisted");
    }

    /// A gateway over `screen` whose journal lives in `root`, as a daemon (re)started on that root
    /// would open it. Two calls with one root are two incarnations of one journal.
    async fn durable_pane_at(
        root: &std::path::Path,
        session_id: &str,
        screen: &str,
    ) -> (Arc<FixedPane>, Arc<RemoteGatewayState>) {
        let root = root.to_path_buf();
        let services = ferryx_foundation::blocking::run_blocking(move || {
            let server = crate::daemon::server::DaemonServer::new_with_paths(
                Some(root.join("config")),
                Some(root.join("auth")),
            );
            Ok(server
                .remote_state()
                .machine_services
                .clone()
                .expect("daemon services"))
        })
        .await
        .expect("daemon journal");
        let (backend, mut state) = pane(session_id, screen);
        Arc::get_mut(&mut state)
            .expect("unpublished gateway")
            .machine_services = Some(services);
        (backend, state)
    }

    fn recorded_card(
        state: &Arc<RemoteGatewayState>,
        prompt_id: &str,
    ) -> crate::agent_control::pending_input::PendingInput {
        crate::agent_control::pending_input::get(
            &state
                .machine_services
                .as_ref()
                .expect("daemon journal")
                .workspaces
                .journal,
            prompt_id,
        )
        .expect("journal readable")
        .expect("the read recorded the card")
    }

    #[tokio::test]
    async fn a_generic_read_records_the_card_and_types_nothing() {
        let root = tempfile::tempdir().expect("root");
        let session_id = "agent-control-durable-read";
        let (backend, state) = durable_pane_at(root.path(), session_id, CLAUDE_APPROVAL).await;

        let read = handle(
            &state,
            AgentControlOp::Read {
                session_id: session_id.into(),
            },
        )
        .await
        .expect("read");
        let prompt_id = read["session"]["pending"]["id"]
            .as_str()
            .expect("a card")
            .to_string();
        let revision = read["session"]["screenRevision"]
            .as_str()
            .expect("a revision")
            .to_string();

        let stored = recorded_card(&state, &prompt_id);
        assert!(stored.is_open(), "the read leaves the card answerable");
        assert_eq!(stored.session_id, session_id);
        assert_eq!(
            stored.screen_revision, revision,
            "bound to the screen the read reported"
        );
        assert!(stored.attempt.is_none(), "a read only records the card");
        assert_eq!(
            backend
                .write_attempts
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
    }

    #[tokio::test]
    async fn an_identical_retry_after_a_restart_returns_the_first_receipt_and_types_nothing() {
        let root = tempfile::tempdir().expect("root");
        let session_id = "agent-control-durable-restart";

        let (typed, state) = durable_pane_at(root.path(), session_id, CLAUDE_APPROVAL).await;
        let read = handle(
            &state,
            AgentControlOp::Read {
                session_id: session_id.into(),
            },
        )
        .await
        .expect("read");
        let prompt_id = read["session"]["pending"]["id"]
            .as_str()
            .expect("a card")
            .to_string();
        let revision = read["session"]["screenRevision"]
            .as_str()
            .expect("a revision")
            .to_string();

        let accepted = handle(
            &state,
            answer(session_id, &prompt_id, &revision, Some("r1")),
        )
        .await
        .expect("the answered card is typed");
        assert_eq!(accepted["receipt"]["stage"], "accepted", "{accepted}");
        assert_eq!(accepted["receipt"]["requestId"], "r1", "{accepted}");
        assert!(
            !typed.writes.lock().expect("writes").is_empty(),
            "the first answer typed"
        );
        assert!(
            recorded_card(&state, &prompt_id).resolution.is_some(),
            "the delivery is resolved"
        );
        drop(state);

        let (restarted, next) = durable_pane_at(root.path(), session_id, CLAUDE_APPROVAL).await;
        let retried = handle(&next, answer(session_id, &prompt_id, &revision, Some("r2")))
            .await
            .expect("an identical retry is answered from the journal");

        assert_eq!(
            retried["receipt"]["requestId"], "r1",
            "the first attempt's id, not the retry's: {retried}"
        );
        assert_eq!(
            retried, accepted,
            "a retry replays the receipt the delivery produced"
        );
        assert_eq!(
            restarted
                .write_attempts
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        assert!(
            restarted.writes.lock().expect("writes").is_empty(),
            "a replayed answer types nothing"
        );
    }

    #[tokio::test]
    async fn a_conflicting_answer_after_a_restart_is_refused_and_types_nothing() {
        let root = tempfile::tempdir().expect("root");
        let session_id = "agent-control-durable-conflict";

        let (typed, state) = durable_pane_at(root.path(), session_id, CLAUDE_APPROVAL).await;
        let read = handle(
            &state,
            AgentControlOp::Read {
                session_id: session_id.into(),
            },
        )
        .await
        .expect("read");
        let prompt_id = read["session"]["pending"]["id"]
            .as_str()
            .expect("a card")
            .to_string();
        let revision = read["session"]["screenRevision"]
            .as_str()
            .expect("a revision")
            .to_string();
        handle(
            &state,
            answer(session_id, &prompt_id, &revision, Some("r1")),
        )
        .await
        .expect("the answered card is typed");
        assert!(
            !typed.writes.lock().expect("writes").is_empty(),
            "the first answer typed"
        );
        drop(state);

        let (restarted, next) = durable_pane_at(root.path(), session_id, CLAUDE_APPROVAL).await;
        let other = AgentControlOp::Answer {
            session_id: session_id.into(),
            prompt_id: prompt_id.clone(),
            screen_revision: revision,
            answer: ReferencePromptAnswer {
                option_index: Some(1),
                ..Default::default()
            },
            request_id: Some("r2".into()),
        };
        let error = handle(&next, other)
            .await
            .expect_err("a second, different answer is refused");

        assert_eq!(
            error.code,
            ScopeErrorCode::RequestConflict,
            "{}",
            error.message
        );
        assert_eq!(
            restarted
                .write_attempts
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        assert!(
            restarted.writes.lock().expect("writes").is_empty(),
            "the refused answer typed nothing"
        );
        let settled = recorded_card(&next, &prompt_id);
        assert_eq!(
            settled.attempt.and_then(|attempt| attempt.outcome),
            Some("accepted".to_string())
        );
    }

    #[tokio::test]
    async fn a_definitely_untyped_answer_leaves_the_card_answerable() {
        let root = tempfile::tempdir().expect("root");
        let session_id = "agent-control-durable-not-typed";
        let (backend, state) = durable_pane_at(root.path(), session_id, CLAUDE_APPROVAL).await;
        let read = handle(
            &state,
            AgentControlOp::Read {
                session_id: session_id.into(),
            },
        )
        .await
        .expect("read");
        let prompt_id = read["session"]["pending"]["id"]
            .as_str()
            .expect("a card")
            .to_string();
        let revision = read["session"]["screenRevision"]
            .as_str()
            .expect("a revision")
            .to_string();

        let refused = handle(
            &state,
            answer(
                session_id,
                &prompt_id,
                "a-revision-the-pane-moved-past",
                Some("r1"),
            ),
        )
        .await
        .expect_err("a stale revision is refused before a key");
        assert_eq!(
            refused.code,
            ScopeErrorCode::RequestConflict,
            "{}",
            refused.message
        );
        assert_eq!(
            backend
                .write_attempts
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        let stored = recorded_card(&state, &prompt_id);
        assert!(
            stored.is_open(),
            "a refusal before the write leaves the question open"
        );
        assert!(
            stored.attempt.is_none(),
            "an untyped attempt is cleared, so anyone may claim again"
        );

        let accepted = handle(
            &state,
            answer(session_id, &prompt_id, &revision, Some("r2")),
        )
        .await
        .expect("the corrected retry is typed");
        assert_eq!(accepted["receipt"]["stage"], "accepted", "{accepted}");
        assert_eq!(accepted["receipt"]["requestId"], "r2", "{accepted}");
        assert!(!backend.writes.lock().expect("writes").is_empty());
    }

    #[tokio::test]
    async fn an_unresolved_attempt_is_never_typed_again_under_another_request_id() {
        let root = tempfile::tempdir().expect("root");
        let session_id = "agent-control-durable-ambiguous";
        let (backend, state) = durable_pane_at(root.path(), session_id, CLAUDE_APPROVAL).await;
        let read = handle(
            &state,
            AgentControlOp::Read {
                session_id: session_id.into(),
            },
        )
        .await
        .expect("read");
        let prompt_id = read["session"]["pending"]["id"]
            .as_str()
            .expect("a card")
            .to_string();
        let revision = read["session"]["screenRevision"]
            .as_str()
            .expect("a revision")
            .to_string();
        let claimed = crate::agent_control::pending_input::claim_for_delivery(
            &state
                .machine_services
                .as_ref()
                .expect("journal")
                .workspaces
                .journal,
            &prompt_id,
            session_id,
            "the-attempt-that-died",
            &serde_json::json!({ "optionIndex": 0 }),
            pending_now_secs(),
        )
        .expect("claim");
        assert_eq!(claimed, crate::agent_control::pending_input::Claim::Claimed);

        let error = handle(
            &state,
            answer(session_id, &prompt_id, &revision, Some("r2")),
        )
        .await
        .expect_err("an unresolved attempt is not permission to type again");

        assert_eq!(
            error.code,
            ScopeErrorCode::ControlConflict,
            "{}",
            error.message
        );
        let same_id = handle(
            &state,
            answer(
                session_id,
                &prompt_id,
                &revision,
                Some("the-attempt-that-died"),
            ),
        )
        .await
        .expect_err("reusing the unresolved attempt's own id is not a second write either");
        assert_eq!(
            same_id.code,
            ScopeErrorCode::ControlConflict,
            "{}",
            same_id.message
        );
        assert_eq!(
            backend
                .write_attempts
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        assert!(
            backend.writes.lock().expect("writes").is_empty(),
            "nothing was typed"
        );
    }

    #[tokio::test]
    async fn agent_prompt_get_returns_the_stored_card_when_live_detection_finds_nothing() {
        let session_id = "agent-prompt-durable-fallback";
        let (_root, backend, state) = durable_prompt_pane(session_id, "$ ").await;
        let snapshot = reference_chat_snapshot_screen(&state, &control_target(&state, session_id))
            .await
            .expect("screen snapshot");
        let stored = stored_prompt(snapshot.revision);
        store_prompt(&state, session_id, &stored).await;

        let actual = prompt_get(&state, session_id, Some("codex".into()))
            .await
            .expect("readable journal")
            .expect("stored card");

        assert_eq!(
            actual, stored,
            "every existing wire field survives the fallback"
        );
        // A second read must not lose the row to the no-live-card reconciliation.
        assert_eq!(
            prompt_get(&state, session_id, None)
                .await
                .expect("readable"),
            Some(stored)
        );
        assert!(backend.writes.lock().expect("writes").is_empty());
    }

    #[tokio::test]
    async fn agent_prompt_get_prioritizes_ambiguous_card_then_reveals_live_card_after_dismissal() {
        let session_id = "agent-prompt-live-wins";
        let (_root, backend, state) = durable_prompt_pane(session_id, CODEX_MENU).await;
        let live = desktop_prompt(&state, session_id).await;
        let stored = stored_prompt(live.screen_revision.clone());
        assert_ne!(stored.prompt_id, live.prompt_id);
        store_prompt(&state, session_id, &stored).await;
        let journal = &state.machine_services.as_ref().unwrap().workspaces.journal;
        crate::agent_control::pending_input::claim(
            journal,
            &stored.prompt_id,
            session_id,
            "request-ambiguous-live",
            &serde_json::json!({"optionIndex": 0}),
            pending_now_secs(),
        )
        .unwrap();

        let first = desktop_prompt(&state, session_id).await;
        assert_eq!(first.prompt_id, stored.prompt_id);
        assert_eq!(first.screen_revision, stored.screen_revision);
        assert_eq!(first.answer_status.as_deref(), Some("outcomeUnknown"));
        crate::agent_control::pending_input::dismiss_ambiguous_for_screen(
            journal,
            &stored.prompt_id,
            session_id,
            &stored.screen_revision,
            pending_now_secs(),
        )
        .unwrap();
        let next = desktop_prompt(&state, session_id).await;
        assert_eq!(next.prompt_id, live.prompt_id);
        assert_eq!(next.screen_revision, live.screen_revision);
        assert_eq!(next.answer_status, None);
        assert!(backend.writes.lock().expect("writes").is_empty());
    }

    #[tokio::test]
    async fn agent_prompt_get_returns_an_ambiguous_card_when_the_screen_revision_changes() {
        let session_id = "agent-prompt-other-screen";
        let (_root, _backend, state) = durable_prompt_pane(session_id, "$ ").await;
        let snapshot = reference_chat_snapshot_screen(&state, &control_target(&state, session_id))
            .await
            .expect("screen snapshot");
        let stored = stored_prompt(format!("{}-different", snapshot.revision));
        store_prompt(&state, session_id, &stored).await;
        let input = crate::agent_control::pending_input::get(
            &state.machine_services.as_ref().unwrap().workspaces.journal,
            &stored.prompt_id,
        )
        .unwrap()
        .unwrap();
        crate::agent_control::pending_input::claim(
            &state.machine_services.as_ref().unwrap().workspaces.journal,
            &stored.prompt_id,
            session_id,
            "request-ambiguous",
            &serde_json::json!({"optionIndex": 0}),
            input.opened_at + 1,
        )
        .unwrap();

        let visible = prompt_get(&state, session_id, Some("codex".into()))
            .await
            .expect("readable")
            .expect("ambiguous card remains visible");
        assert_eq!(visible.prompt_id, stored.prompt_id);
        assert_eq!(
            visible.screen_revision, stored.screen_revision,
            "never authorize against the changed screen"
        );
        assert_eq!(visible.answer_status.as_deref(), Some("outcomeUnknown"));
    }

    fn pick(key: &str) -> crate::daemon::protocol::AgentPromptAnswerInput {
        crate::daemon::protocol::AgentPromptAnswerInput {
            key: Some(key.into()),
            text: None,
        }
    }

    #[tokio::test]
    async fn agent_prompt_get_reads_a_three_option_menu_as_a_choice() {
        let session_id = "agent-prompt-get-menu";
        let (backend, state) = pane(session_id, CODEX_MENU);

        let prompt = desktop_prompt(&state, session_id).await;

        assert_eq!(
            prompt.kind,
            crate::daemon::protocol::AgentPromptViewKind::Choice
        );
        let keys: Vec<&str> = prompt
            .options
            .iter()
            .map(|option| option.key.as_str())
            .collect();
        assert_eq!(keys, vec!["0", "1", "2"]);
        assert!(!prompt.prompt_id.is_empty() && !prompt.screen_revision.is_empty());
        let wire = serde_json::to_value(&prompt).expect("wire");
        assert_eq!(wire["kind"], "choice", "{wire}");
        // The update menu is a Menu card: picking an option is confirmed first, as on the phone.
        assert!(prompt.needs_confirmation);
        assert_eq!(wire["needsConfirmation"], true, "{wire}");
        assert_eq!(wire["options"].as_array().map(Vec::len), Some(3), "{wire}");
        assert!(
            wire["promptId"].is_string() && wire["screenRevision"].is_string(),
            "{wire}"
        );
        assert!(
            backend.writes.lock().expect("writes").is_empty(),
            "a read types nothing"
        );

        let (_shell, idle) = pane("agent-prompt-get-shell", "$ ");
        assert_eq!(
            prompt_get(&idle, "agent-prompt-get-shell", None)
                .await
                .expect("readable"),
            None
        );
    }

    #[tokio::test]
    async fn agent_prompt_answer_with_a_stale_revision_is_refused_and_types_nothing() {
        let session_id = "agent-prompt-answer-stale";
        let (backend, state) = pane(session_id, CODEX_MENU);
        let prompt = desktop_prompt(&state, session_id).await;

        let error = prompt_answer(
            &state,
            session_id.into(),
            prompt.prompt_id,
            "not-the-current-revision".into(),
            pick("2"),
            Some("codex".into()),
        )
        .await
        .expect_err("a stale revision is refused");

        assert_eq!(
            error.code,
            ScopeErrorCode::RequestConflict,
            "{}",
            error.message
        );
        match error_response(error) {
            crate::daemon::protocol::DaemonResponse::Error { code, .. } => {
                assert_eq!(code.as_deref(), Some("REQUEST_CONFLICT"));
            }
            other => panic!("a refusal is an error response: {other:?}"),
        }
        assert_eq!(
            backend
                .write_attempts
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        assert!(
            backend.writes.lock().expect("writes").is_empty(),
            "a refused answer typed nothing"
        );
    }

    #[tokio::test]
    async fn agent_prompt_answer_with_the_current_revision_writes_the_option_key() {
        let session_id = "agent-prompt-answer-current";
        // The menu redraws its highlight as each Down lands, as Codex does.
        let moved = crate::test_support::highlight_moved_down(
            CODEX_MENU,
            '\u{203a}',
            &["1. Update now", "2. Skip", "3. Skip until next version"],
        );
        let (backend, state) = moving_pane(session_id, CODEX_MENU, moved);
        let prompt = desktop_prompt(&state, session_id).await;

        let receipt = prompt_answer(
            &state,
            session_id.into(),
            prompt.prompt_id,
            prompt.screen_revision,
            pick("2"),
            Some("codex".into()),
        )
        .await
        .expect("the answer is typed");

        assert_eq!(receipt.target.backend_session_id, session_id);
        // The cursor starts on row 1, so the third option is two rows down, then Enter.
        assert_eq!(
            backend.writes.lock().expect("writes").clone(),
            vec![b"\x1b[B".to_vec(), b"\x1b[B".to_vec(), b"\r".to_vec()]
        );
    }

    const CLAUDE_QUESTION: &str = include_str!(
        "../../../crates/ferryx-remote-chat/src/fixtures/claude/prompt/question.screen"
    );

    /// Answer the claude question card, which takes typed text on its "Type something." row,
    /// with `text`. Each call is its own pane, so the single-use ledger never decides it.
    async fn answer_claude_question_with(
        session_id: &str,
        text: String,
    ) -> (
        Arc<FixedPane>,
        Result<crate::scoped_contracts::DeliveryReceipt, ScopeError>,
    ) {
        // The question redraws its highlight as each Down lands, as Claude does.
        let moved = crate::test_support::highlight_moved_down(
            CLAUDE_QUESTION,
            '\u{276f}',
            &["1. LM-O", "2. YCB-V", "3. T-LESS", "4. Type something."],
        );
        let (backend, state) = moving_pane(session_id, CLAUDE_QUESTION, moved);
        let prompt = prompt_get(&state, session_id, Some("claude".into()))
            .await
            .expect("the screen is readable")
            .expect("the question is a prompt");
        let result = prompt_answer(
            &state,
            session_id.into(),
            prompt.prompt_id,
            prompt.screen_revision,
            crate::daemon::protocol::AgentPromptAnswerInput {
                key: None,
                text: Some(text),
            },
            Some("claude".into()),
        )
        .await;
        (backend, result)
    }

    fn assert_refused_untyped(
        backend: &FixedPane,
        result: Result<crate::scoped_contracts::DeliveryReceipt, ScopeError>,
    ) {
        let error = result.expect_err("text over the cap is refused");
        assert_eq!(
            error.code,
            ScopeErrorCode::InvalidRequest,
            "{}",
            error.message
        );
        assert_eq!(
            backend
                .write_attempts
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        assert!(
            backend.writes.lock().expect("writes").is_empty(),
            "a refused answer typed nothing"
        );
    }

    #[tokio::test]
    async fn agent_prompt_answer_text_at_the_cap_is_typed() {
        let text = "a".repeat(policy::AGENT_CONTROL_HTTP_BODY_MAX);
        let (backend, result) =
            answer_claude_question_with("agent-prompt-answer-at-cap", text.clone()).await;

        result.expect("text of exactly the cap is accepted");
        let writes = backend.writes.lock().expect("writes").clone();
        assert!(
            writes.iter().any(|write| write == text.as_bytes()),
            "the whole text was typed"
        );
    }

    #[tokio::test]
    async fn agent_prompt_answer_text_over_the_cap_is_refused_and_types_nothing() {
        let text = "a".repeat(policy::AGENT_CONTROL_HTTP_BODY_MAX + 1);
        let (backend, result) =
            answer_claude_question_with("agent-prompt-answer-over-cap", text).await;

        assert_refused_untyped(&backend, result);
    }

    #[tokio::test]
    async fn agent_prompt_answer_multibyte_text_over_the_byte_cap_is_refused() {
        // Three bytes a character: over the cap in bytes, well under it in characters.
        let text = "\u{AC00}".repeat(policy::AGENT_CONTROL_HTTP_BODY_MAX / 3 + 1);
        assert!(text.len() > policy::AGENT_CONTROL_HTTP_BODY_MAX);
        assert!(text.chars().count() < policy::AGENT_CONTROL_HTTP_BODY_MAX);
        let (backend, result) =
            answer_claude_question_with("agent-prompt-answer-multibyte", text).await;

        assert_refused_untyped(&backend, result);
    }

    #[test]
    fn agent_prompt_requests_travel_in_camel_case() {
        let request = crate::daemon::protocol::DaemonRequest::AgentPromptAnswer {
            session_id: "s".into(),
            prompt_id: "p".into(),
            screen_revision: "r".into(),
            answer: pick("1"),
            registry_id: None,
        };
        let wire = serde_json::to_value(&request).expect("wire");
        assert_eq!(wire["type"], "agentPromptAnswer", "{wire}");
        assert_eq!(wire["screenRevision"], "r", "{wire}");
        assert_eq!(wire["answer"]["key"], "1", "{wire}");
        let get: crate::daemon::protocol::DaemonRequest =
            serde_json::from_value(serde_json::json!({"type": "agentPromptGet", "sessionId": "s"}))
                .expect("a get without a registry id parses");
        assert!(matches!(
            get,
            crate::daemon::protocol::DaemonRequest::AgentPromptGet {
                registry_id: None,
                ..
            }
        ));
        let view = crate::daemon::protocol::AgentPromptView {
            prompt_id: "p".into(),
            screen_revision: "r".into(),
            question: "q".into(),
            options: Vec::new(),
            kind: crate::daemon::protocol::AgentPromptViewKind::FreeText,
            needs_confirmation: false,
            answer_status: None,
        };
        let wire = serde_json::to_value(&view).expect("wire");
        assert_eq!(wire["needsConfirmation"], false, "{wire}");
        assert_eq!(wire["kind"], "freeText", "{wire}");
    }

    #[test]
    fn agent_control_service_worktree_branch_reads_the_checked_out_branch() {
        let root = tempfile::tempdir().unwrap();
        crate::worktree::git::run_git(root.path(), &["init", "--quiet", "-b", "feat/pr-lane"])
            .unwrap();
        assert_eq!(
            worktree_branch(root.path()).as_deref(),
            Some("feat/pr-lane")
        );
        let plain = tempfile::tempdir().unwrap();
        assert_eq!(
            worktree_branch(&plain.path().join("missing")),
            None,
            "not a worktree"
        );
    }

    /// The branch comes from HEAD files, never from a git subprocess: a linked worktree's `.git`
    /// file is followed to its admin directory, a subdirectory finds its worktree, and a detached
    /// HEAD has no branch.
    #[test]
    fn agent_control_service_worktree_branch_follows_linked_worktrees_and_detached_heads() {
        let root = tempfile::tempdir().unwrap();
        let main = root.path().join("main");
        std::fs::create_dir_all(main.join("src")).unwrap();
        let git = |dir: &std::path::Path, args: &[&str]| {
            crate::worktree::git::run_git(dir, args).unwrap()
        };
        git(&main, &["init", "--quiet", "-b", "main"]);
        git(
            &main,
            &[
                "-c",
                "user.name=T",
                "-c",
                "user.email=t@e",
                "commit",
                "--quiet",
                "--allow-empty",
                "--no-gpg-sign",
                "-m",
                "init",
            ],
        );
        assert_eq!(
            worktree_branch(&main.join("src")).as_deref(),
            Some("main"),
            "a subdirectory"
        );
        let linked = root.path().join("linked");
        git(
            &main,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                "ferryx/ws/lane",
                linked.to_str().unwrap(),
            ],
        );
        assert!(
            linked.join(".git").is_file(),
            "a linked worktree has a .git file"
        );
        assert_eq!(worktree_branch(&linked).as_deref(), Some("ferryx/ws/lane"));
        assert_eq!(
            worktree_branch(&main).as_deref(),
            Some("main"),
            "each worktree has its own HEAD"
        );
        git(&linked, &["checkout", "--quiet", "--detach"]);
        assert_eq!(worktree_branch(&linked), None, "detached");
        std::fs::write(linked.join(".git"), "gitdir: missing-admin\n").unwrap();
        assert_eq!(worktree_branch(&linked), None, "a dangling gitdir");
    }

    /// A reftable repository's HEAD file is the stub `ref: refs/heads/.invalid`; its real branch
    /// comes from git. Needs a git that can create reftable repositories (2.45+).
    #[test]
    fn agent_control_service_worktree_branch_asks_git_in_a_reftable_repository() {
        let root = tempfile::tempdir().unwrap();
        let init = [
            "init",
            "--quiet",
            "--ref-format=reftable",
            "-b",
            "feat/reftable",
        ];
        if let Err(error) = crate::worktree::git::run_git(root.path(), &init) {
            println!("skipped: this git cannot create a reftable repository: {error:?}");
            return;
        }
        let head = std::fs::read_to_string(root.path().join(".git").join("HEAD")).unwrap();
        assert_eq!(
            crate::remote::repo_discovery::parse_branch(&head).as_deref(),
            Some(".invalid"),
            "the HEAD file is the reftable stub"
        );
        assert_eq!(
            worktree_branch(root.path()).as_deref(),
            Some("feat/reftable")
        );
    }

    static RESOLVES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    fn counting_resolve(_: &std::path::Path) -> Option<String> {
        RESOLVES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Some("feat/cached".to_string())
    }

    #[tokio::test]
    async fn agent_control_service_worktree_branch_is_cached_per_path() {
        let cache = WorktreeBranchCache::new();
        let path = std::path::Path::new("/repo/one");
        for _ in 0..5 {
            assert_eq!(
                cache.branch(path, counting_resolve).await.as_deref(),
                Some("feat/cached")
            );
        }
        assert_eq!(
            RESOLVES.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "one HEAD read per path within the TTL"
        );
        cache
            .branch(std::path::Path::new("/repo/two"), counting_resolve)
            .await;
        assert_eq!(
            RESOLVES.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "another path resolves on its own"
        );
    }

    /// A real daemon with one registered git workspace, for the spawn op.
    async fn spawn_fixture() -> (
        tempfile::TempDir,
        crate::daemon::server::DaemonServer,
        String,
    ) {
        ferryx_foundation::blocking::run_blocking(|| {
            let root = tempfile::tempdir().unwrap();
            let project = root.path().join("project");
            std::fs::create_dir_all(&project).unwrap();
            for args in [
                vec!["init"],
                vec!["config", "user.name", "Test"],
                vec!["config", "user.email", "test@example.com"],
            ] {
                crate::worktree::git::run_git(&project, &args).unwrap();
            }
            std::fs::write(project.join("init.txt"), b"init").unwrap();
            crate::worktree::git::run_git(&project, &["add", "init.txt"]).unwrap();
            crate::worktree::git::run_git(&project, &["commit", "--no-gpg-sign", "-m", "init"])
                .unwrap();
            let server = crate::daemon::server::DaemonServer::new_with_paths(
                Some(root.path().join("config")),
                Some(root.path().join("auth")),
            );
            server
                .handle_register_workspace("spawn-ws", project.to_str().unwrap())
                .unwrap();
            let cwd = std::fs::canonicalize(&project)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            Ok((root, server, cwd))
        })
        .await
        .unwrap()
    }

    /// A long-lived stand-in agent process, so a spawned pane stays live for the test.
    fn sleeper() -> (String, Vec<String>) {
        if cfg!(windows) {
            (
                "cmd.exe".into(),
                vec!["/c".into(), "ping -n 120 127.0.0.1 >NUL".into()],
            )
        } else {
            ("/bin/sh".into(), vec!["-c".into(), "sleep 120".into()])
        }
    }

    fn spawn_op(
        cwd: &str,
        parent: Option<&str>,
        workspace: Option<&str>,
        request_id: &str,
    ) -> AgentControlOp {
        let (command, args) = sleeper();
        AgentControlOp::Spawn {
            agent: "claude".into(),
            cwd: cwd.to_string(),
            workspace_id: workspace.map(str::to_string),
            parent_session_id: parent.map(str::to_string),
            name: Some(format!("worker-{request_id}")),
            prompt: None,
            command: Some(command),
            args,
            request_id: request_id.to_string(),
        }
    }

    fn spawned_id(value: &serde_json::Value) -> String {
        value["session"]["sessionId"]
            .as_str()
            .expect("a spawned session id")
            .to_string()
    }

    /// Closes every pane the test spawned, then re-raises the body's panic. A failing test must
    /// fail, not wait out its live stand-in agents.
    async fn finish(
        server: &crate::daemon::server::DaemonServer,
        outcome: std::thread::Result<()>,
    ) {
        for id in server.remote_state().session_backend.list_sessions().await {
            let _ = server.terminal_service().close_session(&id).await;
        }
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    }

    #[tokio::test]
    async fn spawn_an_unknown_agent_is_unsupported() {
        let (_root, server, cwd) = spawn_fixture().await;
        let mut op = spawn_op(&cwd, None, Some("spawn-ws"), "unknown-agent");
        if let AgentControlOp::Spawn { agent, .. } = &mut op {
            *agent = "nobody".into();
        }
        let error = handle(server.remote_state(), op)
            .await
            .expect_err("an unknown agent is refused");
        assert_eq!(error.code, ScopeErrorCode::Unsupported);
        assert_eq!(
            crate::agent_control::exit_code_for(control_wire_code(&error)),
            crate::agent_control::EXIT_REFUSED
        );
    }

    #[tokio::test]
    async fn spawn_without_parent_or_workspace_is_invalid() {
        let (_root, server, cwd) = spawn_fixture().await;
        let error = handle(
            server.remote_state(),
            spawn_op(&cwd, None, None, "no-workspace"),
        )
        .await
        .expect_err("a root spawn needs a workspace");
        assert_eq!(error.code, ScopeErrorCode::InvalidRequest);
    }

    #[tokio::test]
    async fn spawn_takes_the_parents_workspace_stores_lineage_and_announces_the_pane() {
        let (_root, server, cwd) = spawn_fixture().await;
        use futures_util::FutureExt as _;
        let outcome = std::panic::AssertUnwindSafe(async {
            let state = server.remote_state();
            let announced = Arc::new(std::sync::Mutex::new(Vec::new()));
            let sink = Arc::clone(&announced);
            state.set_desktop_event_sink(Arc::new(move |event, payload| {
                if event == AGENT_SPAWNED_EVENT {
                    sink.lock().unwrap().push(payload);
                }
            }));
            let root = spawned_id(
                &handle(state, spawn_op(&cwd, None, Some("spawn-ws"), "root"))
                    .await
                    .expect("root spawn"),
            );
            let child_reply = handle(state, spawn_op(&cwd, Some(&root), None, "child"))
                .await
                .expect("child spawn");
            let child = spawned_id(&child_reply);
            assert_eq!(child_reply["session"]["parent"], serde_json::json!(root));
            assert_eq!(child_reply["session"]["depth"], 1);

            let services = state.machine_services.as_ref().unwrap();
            assert_eq!(
                services.sessions.lineage_for(&root),
                None,
                "a root pane has no lineage"
            );
            let lineage = services
                .sessions
                .lineage_for(&child)
                .expect("the child's lineage is stored");
            assert_eq!((lineage.parent.as_str(), lineage.depth), (root.as_str(), 1));

            let read = handle(
                state,
                AgentControlOp::Read {
                    session_id: child.clone(),
                },
            )
            .await
            .expect("read the child");
            assert_eq!(
                read["session"]["workspaceId"], "spawn-ws",
                "the child inherits the parent's workspace"
            );
            assert_eq!(read["session"]["parent"], serde_json::json!(root));
            assert_eq!(read["session"]["depth"], 1);
            assert_eq!(read["session"]["ownership"], "delegated");
            let listed = handle(state, AgentControlOp::List).await.expect("list");
            let root_entry = listed["sessions"]
                .as_array()
                .unwrap()
                .iter()
                .find(|entry| entry["sessionId"] == root.as_str())
                .cloned()
                .expect("root listed");
            assert_eq!(root_entry["parent"], serde_json::Value::Null);
            assert_eq!(root_entry["depth"], 0);
            assert_eq!(root_entry["ownership"], "owner");

            let events = announced.lock().unwrap().clone();
            let child_event = events
                .iter()
                .find(|event| event["sessionId"] == child.as_str())
                .expect("the child is announced");
            assert_eq!(child_event["parentSessionId"], serde_json::json!(root));
            assert_eq!(child_event["workspaceId"], "spawn-ws");

            // A retry of the same request answers with the pane it already created.
            let again = handle(state, spawn_op(&cwd, Some(&root), None, "child"))
                .await
                .expect("retry");
            assert_eq!(spawned_id(&again), child);
        })
        .catch_unwind()
        .await;
        finish(&server, outcome).await;
    }

    #[tokio::test]
    async fn spawn_depth_cap_refuses_a_grandchilds_child_with_spawn_limit() {
        let (_root, server, cwd) = spawn_fixture().await;
        use futures_util::FutureExt as _;
        let outcome = std::panic::AssertUnwindSafe(async {
            let state = server.remote_state();
            let root = spawned_id(
                &handle(state, spawn_op(&cwd, None, Some("spawn-ws"), "d-root"))
                    .await
                    .unwrap(),
            );
            let first = spawned_id(
                &handle(state, spawn_op(&cwd, Some(&root), None, "d-1"))
                    .await
                    .unwrap(),
            );
            let second_reply = handle(state, spawn_op(&cwd, Some(&first), None, "d-2"))
                .await
                .expect("depth 2 is allowed");
            assert_eq!(second_reply["session"]["depth"], 2);
            let second = spawned_id(&second_reply);
            let error = handle(state, spawn_op(&cwd, Some(&second), None, "d-3"))
                .await
                .expect_err("depth 3 is refused");
            assert_eq!(
                control_wire_code(&error),
                ferryx_agent_control_proto::SPAWN_LIMIT_CODE
            );
            assert_eq!(
                crate::agent_control::exit_code_for(control_wire_code(&error)),
                crate::agent_control::EXIT_REFUSED
            );
            match error_response(error) {
                crate::daemon::protocol::DaemonResponse::Error { code, .. } => {
                    assert_eq!(code.as_deref(), Some("SPAWN_LIMIT"))
                }
                other => panic!("unexpected {other:?}"),
            }
        })
        .catch_unwind()
        .await;
        finish(&server, outcome).await;
    }

    #[tokio::test]
    async fn spawn_child_cap_refuses_a_ninth_live_child() {
        let (_root, server, cwd) = spawn_fixture().await;
        use futures_util::FutureExt as _;
        let outcome = std::panic::AssertUnwindSafe(async {
            let state = server.remote_state();
            let root = spawned_id(
                &handle(state, spawn_op(&cwd, None, Some("spawn-ws"), "c-root"))
                    .await
                    .unwrap(),
            );
            let mut children = Vec::new();
            for index in 0..ferryx_agent_control_proto::SPAWN_MAX_CHILDREN {
                let reply = handle(
                    state,
                    spawn_op(&cwd, Some(&root), None, &format!("c-{index}")),
                )
                .await
                .expect("under the cap");
                children.push(spawned_id(&reply));
            }
            let error = handle(state, spawn_op(&cwd, Some(&root), None, "c-over"))
                .await
                .expect_err("the ninth is refused");
            assert_eq!(
                control_wire_code(&error),
                ferryx_agent_control_proto::SPAWN_LIMIT_CODE
            );
            // A retry of a request that already spawned answers with its pane even at the cap.
            let retried = handle(state, spawn_op(&cwd, Some(&root), None, "c-0"))
                .await
                .expect("a retry is not a new child");
            assert_eq!(spawned_id(&retried), children[0]);
            // The same request id asking for another agent or another parent is refused.
            let mut other_agent = spawn_op(&cwd, Some(&root), None, "c-1");
            if let AgentControlOp::Spawn { agent, .. } = &mut other_agent {
                *agent = "codex".into();
            }
            let conflict = handle(state, other_agent)
                .await
                .expect_err("another agent under a used request id");
            assert_eq!(control_wire_code(&conflict), "REQUEST_CONFLICT");
            let conflict = handle(state, spawn_op(&cwd, Some(&children[0]), None, "c-1"))
                .await
                .expect_err("another parent under a used request id");
            assert_eq!(control_wire_code(&conflict), "REQUEST_CONFLICT");
            assert_eq!(
                crate::agent_control::exit_code_for("REQUEST_CONFLICT"),
                crate::agent_control::EXIT_REFUSED
            );
            // A closed child frees its slot.
            let freed = children.pop().unwrap();
            server
                .terminal_service()
                .close_session(&freed)
                .await
                .unwrap();
            handle(state, spawn_op(&cwd, Some(&root), None, "c-again"))
                .await
                .expect("a freed slot admits one more");
        })
        .catch_unwind()
        .await;
        finish(&server, outcome).await;
    }

    #[tokio::test]
    async fn spawn_on_a_draining_daemon_is_refused_as_draining_not_invalid() {
        let (_root, server, cwd) = spawn_fixture().await;
        server.handover_manager.force_draining_for_test();
        let error = handle(
            server.remote_state(),
            spawn_op(&cwd, None, Some("spawn-ws"), "draining"),
        )
        .await
        .expect_err("a draining daemon opens no pane");
        assert_eq!(control_wire_code(&error), "DAEMON_DRAINING");
        assert_ne!(error.code, ScopeErrorCode::InvalidRequest);
        assert_eq!(
            crate::agent_control::exit_code_for(control_wire_code(&error)),
            crate::agent_control::EXIT_REFUSED
        );
        match error_response(error) {
            crate::daemon::protocol::DaemonResponse::Error { code, .. } => {
                assert_eq!(code.as_deref(), Some("DAEMON_DRAINING"))
            }
            other => panic!("unexpected {other:?}"),
        }
        assert!(server
            .remote_state()
            .session_backend
            .list_sessions()
            .await
            .is_empty());
    }

    #[tokio::test]
    async fn spawn_of_an_agent_that_is_not_installed_is_refused_before_any_pane() {
        let (_root, server, cwd) = spawn_fixture().await;
        let mut op = spawn_op(&cwd, None, Some("spawn-ws"), "missing-agent");
        if let AgentControlOp::Spawn { command, args, .. } = &mut op {
            *command = Some("ferryx-no-such-agent-binary".into());
            args.clear();
        }
        let error = handle(server.remote_state(), op)
            .await
            .expect_err("a missing command is refused");
        assert_eq!(
            control_wire_code(&error),
            ferryx_agent_control_proto::AGENT_NOT_INSTALLED_CODE
        );
        assert_eq!(error.code, ScopeErrorCode::Unsupported);
        assert_eq!(
            crate::agent_control::exit_code_for(control_wire_code(&error)),
            crate::agent_control::EXIT_REFUSED
        );
        assert!(
            server
                .remote_state()
                .session_backend
                .list_sessions()
                .await
                .is_empty(),
            "no pane was created"
        );
    }

    #[test]
    fn a_launch_command_resolves_on_the_search_path_with_the_platforms_extensions() {
        let dir = tempfile::tempdir().unwrap();
        let file = if cfg!(windows) {
            "fake-agent.exe"
        } else {
            "fake-agent"
        };
        let path = dir.path().join(file);
        std::fs::write(&path, b"").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let search = vec![dir.path().to_path_buf()];
        assert!(
            launch_command_resolves("fake-agent", &search),
            "the bare name resolves"
        );
        assert!(!launch_command_resolves("other-agent", &search));
        assert!(
            launch_command_resolves(path.to_str().unwrap(), &[]),
            "an existing path resolves"
        );
        assert!(!launch_command_resolves(
            dir.path().join("gone").to_str().unwrap(),
            &search
        ));
    }

    #[tokio::test]
    async fn spawn_resolves_headless_machine_catalog_workspace_and_classifies_missing() {
        let (root_dir, server, cwd) = ferryx_foundation::blocking::run_blocking(|| {
            let root = tempfile::tempdir().unwrap();
            let project = root.path().join("headless-proj");
            std::fs::create_dir_all(&project).unwrap();
            let server = crate::daemon::server::DaemonServer::new_with_paths(
                Some(root.path().join("config")),
                Some(root.path().join("auth")),
            );
            let services = server.remote_state().machine_services.as_ref().unwrap();
            services
                .workspaces
                .register("project-headless", project.to_str().unwrap())
                .unwrap();
            let cwd = std::fs::canonicalize(&project)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            Ok((root, server, cwd))
        })
        .await
        .unwrap();
        use futures_util::FutureExt as _;
        let outcome = std::panic::AssertUnwindSafe(async {
            let state = server.remote_state();
            let missing = handle(
                state,
                spawn_op(&cwd, None, Some("project-missing"), "missing-ws"),
            )
            .await
            .expect_err("unregistered workspace must fail");
            assert_eq!(missing.code, ScopeErrorCode::NotFound);
            assert_eq!(control_wire_code(&missing), "NOT_FOUND");

            let root = spawned_id(
                &handle(
                    state,
                    spawn_op(&cwd, None, Some("project-headless"), "headless-root"),
                )
                .await
                .expect("machine-catalog workspace should spawn in headless daemon"),
            );
            let child = spawned_id(
                &handle(state, spawn_op(&cwd, Some(&root), None, "headless-child"))
                    .await
                    .expect("child spawn should inherit machine-catalog workspace"),
            );
            assert_ne!(root, child);
        })
        .catch_unwind()
        .await;
        finish(&server, outcome).await;
        drop(root_dir);
    }

    #[test]
    fn every_agent_control_http_body_enforces_one_supervisor_id_wire_rule() {
        let overlong = "a".repeat(33);
        let bad_ids = [
            serde_json::json!(null),
            serde_json::json!(123),
            serde_json::json!(true),
            serde_json::json!([]),
            serde_json::json!({}),
            serde_json::json!(""),
            serde_json::json!("Work"),
            serde_json::json!("../x"),
            serde_json::json!("1abc"),
            serde_json::json!(overlong),
        ];

        assert_eq!(
            serde_json::from_value::<FenceBody>(serde_json::json!({"account": "a", "fence": 1}))
                .unwrap()
                .supervisor_id,
            None
        );
        assert_eq!(
            serde_json::from_value::<SendBody>(serde_json::json!({"text": "hi"}))
                .unwrap()
                .supervisor_id,
            None
        );
        assert_eq!(
            serde_json::from_value::<AnswerBody>(serde_json::json!({
                "promptId": "p1",
                "screenRevision": "r1",
                "answer": { "optionIndex": 0 }
            }))
            .unwrap()
            .supervisor_id,
            None
        );
        assert_eq!(
            serde_json::from_value::<StopBody>(serde_json::json!({}))
                .unwrap()
                .supervisor_id,
            None
        );
        assert_eq!(
            serde_json::from_value::<SpawnBody>(serde_json::json!({
                "agent": "codex",
                "cwd": "/tmp",
                "requestId": "req-1"
            }))
            .unwrap()
            .supervisor_id,
            None
        );

        assert_eq!(
            serde_json::from_value::<StopBody>(serde_json::json!({"supervisorId": "work"}))
                .unwrap()
                .supervisor_id
                .as_deref(),
            Some("work")
        );

        for bad in &bad_ids {
            assert!(
                serde_json::from_value::<FenceBody>(serde_json::json!({
                    "account": "a",
                    "fence": 1,
                    "supervisorId": bad
                }))
                .is_err(),
                "FenceBody must refuse {bad}"
            );
            assert!(
                serde_json::from_value::<SendBody>(serde_json::json!({
                    "text": "hi",
                    "supervisorId": bad
                }))
                .is_err(),
                "SendBody must refuse {bad}"
            );
            assert!(
                serde_json::from_value::<AnswerBody>(serde_json::json!({
                    "promptId": "p1",
                    "screenRevision": "r1",
                    "answer": { "optionIndex": 0 },
                    "supervisorId": bad
                }))
                .is_err(),
                "AnswerBody must refuse {bad}"
            );
            assert!(
                serde_json::from_value::<StopBody>(serde_json::json!({
                    "supervisorId": bad
                }))
                .is_err(),
                "StopBody must refuse {bad}"
            );
            assert!(
                serde_json::from_value::<SpawnBody>(serde_json::json!({
                    "agent": "codex",
                    "cwd": "/tmp",
                    "requestId": "req-1",
                    "supervisorId": bad
                }))
                .is_err(),
                "SpawnBody must refuse {bad}"
            );
        }
    }

    #[tokio::test]
    async fn post_stop_with_invalid_body_stops_nothing_and_empty_body_still_works() {
        let session_id = "agent-control-stop-invalid-body";
        let (backend, state) = pane(session_id, CLAUDE_APPROVAL);
        state
            .set_agent_control(true, Vec::new())
            .expect("enable in memory");
        let pin = state
            .auth_manager
            .issue_test_grant(
                crate::remote::auth::DevicePermission::Control,
                crate::remote::auth::DeviceAccessScope::Machine,
            )
            .expect("machine control pin");
        let (token, device) = state
            .auth_manager
            .exchange_pairing_code(&pin, "hub")
            .expect("exchange");
        state.agent_control_policy.restrict_to([device.id]);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let router = crate::remote::server::create_remote_router(Arc::clone(&state));
        let server = tokio::spawn(async move { axum::serve(listener, router).await });
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("client");

        let invalid_bodies = [
            "not json".to_owned(),
            r#"{"supervisorId":null}"#.to_owned(),
            r#"{"supervisorId":123}"#.to_owned(),
            r#"{"supervisorId":true}"#.to_owned(),
            r#"{"supervisorId":[]}"#.to_owned(),
            format!(r#"{{"supervisorId":"{}"}}"#, "a".repeat(33)),
            r#"{"supervisorFence":"bad"}"#.to_owned(),
        ];

        for route in [
            format!("http://{addr}/api/v1/agent-control/sessions/{session_id}/stop"),
            format!("http://{addr}/api/v1/sessions/local:{session_id}/stop"),
        ] {
            for raw in &invalid_bodies {
                let response = client
                    .post(&route)
                    .bearer_auth(&token)
                    .header(reqwest::header::CONTENT_TYPE, "application/json")
                    .body(raw.clone())
                    .send()
                    .await
                    .expect("stop response");
                assert_eq!(response.status().as_u16(), 400, "{route} body={raw}");
                let body: serde_json::Value = response.json().await.expect("json");
                assert_eq!(
                    body["error"]["code"], "INVALID_REQUEST",
                    "{route} body={raw} -> {body}"
                );
                assert_eq!(
                    backend
                        .write_attempts
                        .load(std::sync::atomic::Ordering::SeqCst),
                    0,
                    "invalid stop body must stop nothing"
                );
            }
        }

        // Empty body still works on both routes.
        for (expected_writes, route) in [
            (
                1,
                format!("http://{addr}/api/v1/agent-control/sessions/{session_id}/stop"),
            ),
            (
                2,
                format!("http://{addr}/api/v1/sessions/local:{session_id}/stop"),
            ),
        ] {
            let response = client
                .post(&route)
                .bearer_auth(&token)
                .send()
                .await
                .expect("empty stop response");
            assert_eq!(response.status().as_u16(), 200, "{route}");
            assert_eq!(
                backend
                    .write_attempts
                    .load(std::sync::atomic::Ordering::SeqCst),
                expected_writes,
                "{route} empty body must still stop"
            );
        }

        server.abort();
    }

    #[tokio::test]
    async fn acknowledge_outcome_episode_runs_screen_mirror_ack_when_expected_episode_matches() {
        use crate::remote::backend::{OutcomeAckError, RemoteSessionBackend};

        struct MirrorBackend {
            session_id: String,
            hub: Arc<crate::terminal::TerminalOutputHub>,
            ack_calls: std::sync::atomic::AtomicUsize,
            cleared: std::sync::atomic::AtomicBool,
        }

        impl RemoteSessionBackend for MirrorBackend {
            fn list_sessions(&self) -> futures_util::future::BoxFuture<'_, Vec<String>> {
                Box::pin(async move { vec![self.session_id.clone()] })
            }
            fn describe_session<'a>(
                &'a self,
                session_id: &'a str,
            ) -> futures_util::future::BoxFuture<'a, Result<RemoteSessionDetails, String>>
            {
                Box::pin(async move {
                    Ok(RemoteSessionDetails {
                        session_id: session_id.to_string(),
                        workspace_id: None,
                        worktree_label: None,
                        worktree_path: None,
                        running: true,
                        cols: 80,
                        rows: 24,
                        hub_owned: true,
                    })
                })
            }
            fn attach_with_sequence<'a>(
                &'a self,
                _session_id: &'a str,
                _after_sequence: Option<u64>,
            ) -> futures_util::future::BoxFuture<
                'a,
                Result<crate::terminal::SessionAttachment, String>,
            > {
                Box::pin(async { Err("unused".into()) })
            }
            fn write_input<'a>(
                &'a self,
                _session_id: &'a str,
                _data: &'a [u8],
            ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
                Box::pin(async { Ok(()) })
            }
            fn resize<'a>(
                &'a self,
                _session_id: &'a str,
                _cols: u16,
                _rows: u16,
            ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
                Box::pin(async { Ok(()) })
            }
            fn signal<'a>(
                &'a self,
                _session_id: &'a str,
                _signal: crate::terminal::TerminalSignal,
            ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
                Box::pin(async { Ok(()) })
            }
            fn acknowledge_agent_outcome<'a>(
                &'a self,
                session_id: &'a str,
            ) -> futures_util::future::BoxFuture<'a, Result<(), OutcomeAckError>> {
                self.ack_calls
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let hub = Arc::clone(&self.hub);
                let session_id = session_id.to_owned();
                let cleared = match hub.acknowledge_program_outcome(&session_id) {
                    Some(None) => {
                        self.cleared
                            .store(true, std::sync::atomic::Ordering::SeqCst);
                        Ok(())
                    }
                    Some(Some(_)) => Ok(()),
                    None => Err(OutcomeAckError::NoMirror),
                };
                Box::pin(async move { cleared })
            }
        }

        let session_id = "ack-mirror-episode";
        let hub = Arc::new(crate::terminal::TerminalOutputHub::new(64 * 1024));
        hub.register_session(session_id);
        assert!(hub.enable_program_status(session_id));
        hub.publish(session_id, b"\x1b]7501;done:id=t1:app=claude\x07".to_vec());

        let backend = Arc::new(MirrorBackend {
            session_id: session_id.to_string(),
            hub: Arc::clone(&hub),
            ack_calls: std::sync::atomic::AtomicUsize::new(0),
            cleared: std::sync::atomic::AtomicBool::new(false),
        });
        let state = Arc::new(RemoteGatewayState::new_with_backend(
            Arc::clone(&backend) as Arc<dyn RemoteSessionBackend>,
            crate::worktree::registry::WorkspaceRegistry::new(),
        ));
        state.agent_events.publish(reading(
            session_id,
            AgentControlState::Working,
            AgentStateSource::Provider,
        ));
        state.agent_events.publish(reading(
            session_id,
            AgentControlState::Idle,
            AgentStateSource::Provider,
        ));
        let episode = state
            .agent_events
            .episode_id(session_id)
            .expect("completion episode");

        // Stale episode must NOT invoke ScreenMirror ack.
        acknowledge_outcome_episode(&state, session_id, Some("stale-episode"))
            .await
            .expect("stale ack succeeds cleanly");
        assert!(
            !state.agent_events.read_state(session_id),
            "stale episode keeps read state false"
        );
        assert_eq!(
            backend.ack_calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "stale expected_episode must not call ScreenMirror ack"
        );

        // Matching expected_episode MUST invoke ScreenMirror ack and clear OSC 7501 done.
        acknowledge_outcome_episode(&state, session_id, Some(&episode))
            .await
            .expect("matching episode ack");
        assert!(state.agent_events.read_state(session_id));
        assert_eq!(
            backend.ack_calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "matching expected_episode must call ScreenMirror ack"
        );
        assert!(
            backend.cleared.load(std::sync::atomic::Ordering::SeqCst),
            "ScreenMirror::acknowledge_program_status cleared done status"
        );
    }

    #[tokio::test]
    async fn observe_entry_surfaces_triage_prompt_action_and_inbox_ask_secret() {
        use crate::agent_control::events::{PromptAction, TriageChange};
        use crate::agent_control::secret_seal::RecipientKey;
        use crate::agent_control::{AskHold, AskPayload, AskSecretRequest, TriageState};
        use base64::{engine::general_purpose::STANDARD, Engine as _};
        use ferryx_hub::supervisor::panel_contract::PromptOrigin;

        let session_id = "observe-triage-inbox";
        let (_backend, state, _dir) = team_pane(session_id);

        // 1. Open a blocking secret ask so refresh_asks caches InboxSecret in open_ask_items.
        let team = team_machine(&state).await.expect("team machine");
        let key = RecipientKey::generate();
        let secret_hold = AskHold {
            blocking: true,
            replace_key: Some("gh-token".into()),
            secret_request: Some(AskSecretRequest {
                secret_name: "GITHUB_TOKEN".into(),
                ephemeral_pubkey_b64: key.public_b64(),
                machine_attach_pubkey_b64: STANDARD.encode([9u8; 32]),
            }),
        };
        let state_bg = Arc::clone(&state);
        let secret_task = tokio::spawn(async move {
            team_ask(
                &state_bg,
                AskPayload {
                    request_id: "ask-secret-obs".into(),
                    session_id: session_id.into(),
                    question: "Enter token".into(),
                    options: Vec::new(),
                    expires_at_ms: None,
                    hold: secret_hold,
                },
                secret_hold_clone_for_test(&key),
            )
            .await
        });
        fn secret_hold_clone_for_test(key: &RecipientKey) -> AskHold {
            AskHold {
                blocking: true,
                replace_key: Some("gh-token".into()),
                secret_request: Some(AskSecretRequest {
                    secret_name: "GITHUB_TOKEN".into(),
                    ephemeral_pubkey_b64: key.public_b64(),
                    machine_attach_pubkey_b64: STANDARD.encode([9u8; 32]),
                }),
            }
        }
        // Wait until open_ask_items reflects the open ask.
        for _ in 0..50 {
            if team.open_ask_items.lock().contains_key(session_id) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(team.open_ask_items.lock().contains_key(session_id));

        // 2. Seed an episode, triage mark, and PromptAction.
        state.agent_events.publish(reading(
            session_id,
            AgentControlState::Working,
            AgentStateSource::Provider,
        ));
        state.agent_events.publish(reading(
            session_id,
            AgentControlState::Idle,
            AgentStateSource::Provider,
        ));
        let episode = state.agent_events.episode_id(session_id).expect("episode");
        let triage = state
            .agent_events
            .apply_triage(
                session_id,
                &TriageChange {
                    state: TriageState::Snoozed,
                    snooze_until_ms: Some(9_999_999_999_999),
                    expected_episode: Some(episode.clone()),
                    expected_revision: None,
                },
                1_000,
            )
            .expect("apply triage");
        state.agent_events.set_prompt_action(
            session_id,
            &episode,
            PromptAction::ToolApproval {
                tool_name: "bash".into(),
                summary: "cargo test".into(),
            },
        );

        let read = handle(
            &state,
            AgentControlOp::Read {
                session_id: session_id.to_string(),
            },
        )
        .await
        .expect("read");
        let session = &read["session"];
        assert_eq!(session["snoozeUntilMs"], 9_999_999_999_999u64);
        assert_eq!(session["triageRevision"], triage.revision());
        assert_eq!(session["promptAction"]["episodeId"], episode);
        assert_eq!(session["promptAction"]["action"]["type"], "toolApproval");
        assert_eq!(session["pending"]["origin"], "inboxSecret");
        assert_eq!(session["pending"]["replaceKey"], "gh-token");
        assert_eq!(session["pending"]["blocking"], true);
        assert_eq!(session["pending"]["secretMeta"]["name"], "GITHUB_TOKEN");

        let labels = std::collections::HashMap::from([("local".to_string(), "Local".to_string())]);
        let fleet = ferryx_hub::fleet::merge_sessions(
            &labels,
            &[ferryx_hub::fleet::InventoryEntry {
                host_id: "local".into(),
                sessions: vec![session.clone()],
                error: None,
                stale: false,
            }],
            2_000,
        );
        assert_eq!(fleet.len(), 1);
        assert_eq!(fleet[0].snooze_until_ms, Some(9_999_999_999_999));
        assert_eq!(fleet[0].triage_revision, Some(triage.revision()));
        let prompt = fleet[0].pending_prompt.as_ref().expect("pending prompt");
        assert_eq!(prompt.origin, PromptOrigin::InboxSecret);
        assert_eq!(prompt.replace_key.as_deref(), Some("gh-token"));
        assert!(prompt.blocking);
        assert_eq!(
            prompt.secret_meta.as_ref().map(|m| m.name.as_str()),
            Some("GITHUB_TOKEN")
        );

        secret_task.abort();
    }

    #[tokio::test]
    async fn agent_control_acknowledge_clears_push_only_when_episode_matches() {
        let session_id = "ack-push-match";
        let (_backend, state) = pane(session_id, "$ ");
        state.agent_events.publish(reading(
            session_id,
            AgentControlState::Working,
            AgentStateSource::Provider,
        ));
        state.agent_events.publish(reading(
            session_id,
            AgentControlState::Idle,
            AgentStateSource::Provider,
        ));
        let episode = state
            .agent_events
            .episode_id(session_id)
            .expect("completion episode");

        state.decision_gate.admit(
            session_id,
            "p-held",
            false,
            false,
            std::time::Instant::now(),
        );

        // Stale episode must NOT clear the held push state.
        handle(
            &state,
            AgentControlOp::Acknowledge {
                session_id: session_id.into(),
                expected_episode: Some("stale-episode".into()),
            },
        )
        .await
        .expect("stale ack succeeds without clearing");
        assert!(!state.agent_events.read_state(session_id));

        // Matching episode marks read AND invokes state.acknowledge_push().
        handle(
            &state,
            AgentControlOp::Acknowledge {
                session_id: session_id.into(),
                expected_episode: Some(episode),
            },
        )
        .await
        .expect("matching ack succeeds");
        assert!(state.agent_events.read_state(session_id));
        assert!(
            !state.decision_gate.left_needs_you(session_id),
            "matching AgentControlOp::Acknowledge must clear held push state via acknowledge_push"
        );
    }

    #[tokio::test]
    async fn read_and_list_emit_turn_duration_ms_after_working_completion() {
        let session_id = "turn-duration-read-list";
        let (_backend, state) = pane(session_id, "$ ");

        state.agent_events.publish(reading(
            session_id,
            AgentControlState::Working,
            AgentStateSource::Provider,
        ));
        let during_work = handle(
            &state,
            AgentControlOp::Read {
                session_id: session_id.into(),
            },
        )
        .await
        .expect("read while working");
        assert!(during_work["session"].get("turnDurationMs").is_none());

        let mut done = reading(
            session_id,
            AgentControlState::Idle,
            AgentStateSource::Provider,
        );
        done.outcome = Some(crate::daemon::protocol::AgentOutcome::Done);
        state.agent_events.publish(done);

        let after_done = handle(
            &state,
            AgentControlOp::Read {
                session_id: session_id.into(),
            },
        )
        .await
        .expect("read after completion");
        assert!(
            after_done["session"]["turnDurationMs"].as_u64().is_some(),
            "Read must emit turnDurationMs after Working -> Idle(Done): {after_done}"
        );

        let listed = handle(&state, AgentControlOp::List)
            .await
            .expect("list after completion");
        let entry = listed["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["sessionId"] == session_id)
            .expect("listed session");
        assert_eq!(
            entry["turnDurationMs"],
            after_done["session"]["turnDurationMs"]
        );

        // Stale episode returns Ok(false); matching episode returns Ok(true).
        let episode = state
            .agent_events
            .episode_id(session_id)
            .expect("completion episode");
        assert!(
            !acknowledge_outcome_episode(&state, session_id, Some("stale-ep"))
                .await
                .unwrap()
        );
        assert!(
            acknowledge_outcome_episode(&state, session_id, Some(&episode))
                .await
                .unwrap()
        );
    }
}
