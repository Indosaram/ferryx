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

#[path = "agent_control_turns.rs"]
pub mod turns;

#[path = "typing_gate.rs"]
pub mod typing_gate;

/// Record that a person typed into `session_id` through the daemon input path.
pub fn note_human_keystrokes(session_id: &str) {
    let clock = reference_input::SystemReferenceClock;
    let now = clock.now_ms();
    reference_chat_runtime()
        .input
        .note_raw_input(session_id, now);
    crate::supervisor_bridge::supervisor_gateway_bridge().note_lane_keystrokes(session_id, now);
}

/// [`note_human_keystrokes`] with the bytes the person typed, so the pane's draft tracker sees
/// them: a held draft holds supervisor and queued input until Enter or a clear.
#[cfg_attr(not(test), allow(dead_code))]
pub fn note_human_keystrokes_bytes(session_id: &str, bytes: &[u8]) {
    let input = &reference_chat_runtime().input;
    // The Escape key by itself arrives as one write of the lone byte (an escape sequence comes
    // whole in its write). Fed as stream bytes it left the tracker waiting for the rest of a
    // sequence, read as an unknown draft that held every queued message after the owner
    // pressed Escape in the pane (sps-iv4: HUMAN_DRAFT_UNKNOWN for minutes).
    if bytes == [0x1b] {
        input.observe_human_key_frame(session_id, bytes);
    } else {
        input.observe_human_input(session_id, bytes);
    }
    note_human_keystrokes(session_id);
}

/// Raw keys or a paste chunk are about to reach `session_id` outside the per-pane input queue
/// (a terminal keystroke, a paste, a mirrored or phone terminal). Every raw write path calls
/// this right before its bytes go out, so no supervisor delivery attributes the turn they
/// start to itself, however long ago other panes were typed into. Keys that interrupt the agent
/// (Ctrl-C anywhere, or Escape pressed alone) stop the messages typed into the pane, as a
/// `Stop` request would; a paste passes no keys.
pub fn note_raw_write(bus: &events::AgentEventBus, session_id: &str, keys: impl AsRef<[u8]>) {
    bus.note_input(session_id, None);
    if interrupts_agent(keys.as_ref()) {
        bus.note_interrupt(session_id);
    }
}

/// Whether `keys` interrupt a working agent: Ctrl-C, or the Escape key by itself (an escape
/// sequence such as an arrow key starts with the same byte and interrupts nothing).
fn interrupts_agent(keys: &[u8]) -> bool {
    keys.contains(&0x03) || keys == [0x1b]
}

/// Mark `session_id`'s current attention episode read in this daemon's read store and publish
/// the flip. SSH panes are observed by this daemon's own `agent_events` bus, so acknowledging
/// them here keeps `read` in sync. Paired panes also retain a safe local watermark when their
/// owner cannot accept episode-bound acknowledgments.
pub fn acknowledge_read(state: &RemoteGatewayState, session_id: &str) -> bool {
    acknowledge_read_episode(state, session_id, None)
}

pub fn acknowledge_read_episode(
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
pub fn canonical_ack_session_ref(state: &RemoteGatewayState, session_id: &str) -> String {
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
pub async fn acknowledge_outcome_episode(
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
pub const REMOTE_WORKING_STALE_MS: i64 = 30 * 60 * 1000;

pub fn is_stale_remote_working(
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

pub fn refuse_if_human_typing_at(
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

pub type AsyncAuthorizer = Arc<dyn reference_input::ReferenceAuthorizer>;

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

pub fn control_target(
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

/// Whether the agent of `session_id` is in its pane now, as an entry reports it (`agentPresent`):
/// its process is listed there, or the `screen` text is that agent's. The title does not count, as
/// it outlives the program that set it. `None` without the machine's daemon.
pub(crate) fn agent_present(
    state: &RemoteGatewayState,
    session_id: &str,
    screen: impl FnOnce() -> Option<String>,
) -> Option<bool> {
    if state.agent_released(session_id)? {
        return Some(false);
    }
    if state.agent_listed(session_id) {
        return Some(true);
    }
    let reported = provider_report(state, session_id).and_then(|report| report.agent);
    let shown = screen().and_then(|text| {
        let input = crate::agent_detect::ScreenInput {
            rows: text.lines().map(str::to_string).collect(),
            title: String::new(),
        };
        crate::agent_detect::default_engine().detect(&input, None)
    });
    Some(shown.is_some_and(|found| {
        let shown = found.manifest_id.as_str();
        crate::agent_detect::resolve_agent_identity(reported.as_deref(), Some(shown))
            .is_some_and(|agent| ferryx_terminal::foreground::same_agent_family(&agent, shown))
    }))
}

/// Extracts structured refusal details (excluding the internal `"code"` discriminator) for
/// forwarding on daemon/HTTP error responses.
fn extra_error_details(details: &serde_json::Value) -> serde_json::Map<String, serde_json::Value> {
    let mut map = serde_json::Map::new();
    if let Some(obj) = details.as_object() {
        for (k, v) in obj {
            if k != "code" {
                map.insert(k.clone(), v.clone());
            }
        }
    }
    map
}

/// The wire error a refusal travels as on the daemon socket.
pub fn error_response(error: ScopeError) -> crate::daemon::protocol::DaemonResponse {
    let code = control_wire_code(&error).to_string();
    let extra = extra_error_details(&error.details);
    let details = (!extra.is_empty()).then_some(serde_json::Value::Object(extra));
    crate::daemon::protocol::DaemonResponse::Error {
        message: error.message,
        code: Some(code),
        details,
    }
}

/// The wire code a refusal travels as: its scope code, or the agent-control code a refusal
/// names in its details (`SPAWN_LIMIT`).
pub fn control_wire_code(error: &ScopeError) -> &'static str {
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
        ferryx_agent_control_proto::LAUNCH_PROFILE_REMOTE_REFUSED_CODE,
        crate::terminal::launch_startup::AGENT_LAUNCH_UNSUPPORTED,
        crate::terminal::launch_startup::LAUNCH_PROFILE_EXPIRED,
        crate::terminal::launch_startup::LAUNCH_PROFILE_HUB_ONLY,
        ferryx_agent_control_proto::AGENT_NOT_INSTALLED_CODE,
        ferryx_agent_control_proto::CONVERSATION_MISMATCH_CODE,
        ferryx_agent_control_proto::CONVERSATION_IDENTITY_UNKNOWN_CODE,
        ferryx_agent_control_proto::CAPABILITY_UNSUPPORTED_CODE,
        "DAEMON_DRAINING",
        "DAEMON_RETIRING",
        "HANDOVER_BUSY",
        "SPAWN_FAILED",
        "MACHINE_SERVICE_UNAVAILABLE",
        // A refused role pane: the hub decides by these whether to resume later.
        ferryx_foundation::role_pane_codes::ROLE_PANE_STANDBY,
        ferryx_foundation::role_pane_codes::ROLE_PANE_SURVIVOR,
        ferryx_foundation::role_pane_codes::ROLE_PANE_CLAIMED,
        ferryx_foundation::role_pane_codes::ROLE_PANE_HUB_ONLY,
        ferryx_foundation::role_pane_codes::ROLE_PANE_BACKOFF,
        ferryx_foundation::role_pane_codes::ROLE_PANE_UNKNOWN_EXIT,
        ferryx_terminal::pty::VAULT_OFF_UNMARKABLE,
    ]
    .into_iter()
    .find(|known| *known == code)
}

/// Enforces an optional `expected_conversation_id` precondition against the session's active
/// `provider_session_id` (bus first, falling back to `machine_services.sessions`).
/// Returns `Ok(())` when `expected` is `None` or matches; fails closed with structured
/// `CONVERSATION_MISMATCH` (`{ expected, actual }`), `CONVERSATION_IDENTITY_UNKNOWN`, or
/// `INVALID_REQUEST` otherwise, before any bytes are typed.
pub fn enforce_conversation_guard(
    state: &RemoteGatewayState,
    session_id: &str,
    expected: Option<&str>,
) -> Result<(), ScopeError> {
    let Some(expected) = expected else {
        return Ok(());
    };
    let fallback = state
        .machine_services
        .as_ref()
        .and_then(|services| services.sessions.session_provider_session(session_id))
        .map(|s| s.id);
    state
        .agent_events
        .check_expected_conversation_id(session_id, expected, fallback.as_deref())
        .map_err(|err| {
            let scope_code = match err {
                events::ConversationGuardError::Invalid(_) => ScopeErrorCode::InvalidRequest,
                events::ConversationGuardError::IdentityUnknown { .. }
                | events::ConversationGuardError::Mismatch { .. } => {
                    ScopeErrorCode::ControlConflict
                }
            };
            let mut scope = reference_chat_scope(scope_code, err.message());
            let mut details = serde_json::Map::new();
            details.insert("code".into(), serde_json::json!(err.code()));
            if let Some(obj) = err.details_json().as_object() {
                for (k, v) in obj {
                    details.insert(k.clone(), v.clone());
                }
            }
            scope.details = serde_json::Value::Object(details);
            scope
        })
}

/// Wraps an optional async authorizer so the conversation-identity precondition is re-checked
/// under the per-pane input queue lock right before the first byte is written (TOCTOU guard).
fn with_conversation_guard_authorize(
    state: &Arc<RemoteGatewayState>,
    session_id: String,
    expected: Option<String>,
    inner: Option<AsyncAuthorizer>,
) -> Option<AsyncAuthorizer> {
    // Without a conversation to guard, the caller's own authorizer still runs before every byte.
    let Some(expected) = expected else {
        return inner;
    };
    let state = Arc::clone(state);
    Some(Arc::new(reference_input::AsyncReferenceAuthorizer(
        move || {
            let state = Arc::clone(&state);
            let session_id = session_id.clone();
            let expected = expected.clone();
            let inner = inner.clone();
            async move {
                if let Some(inner) = inner {
                    inner.authorize().await?;
                }
                enforce_conversation_guard(&state, &session_id, Some(&expected))
            }
        },
    )))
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
pub struct Observed {
    pub entry: serde_json::Value,
    pub screen: Option<reference_types::ReferenceScreenSnapshot>,
    /// Beside the entry because a read records it in the journal; `entry["pending"]` only borrows.
    pub pending: Option<reference_types::ReferencePrompt>,
}

/// One session's status without its last assistant line. Every mutation path (send, answer,
/// prompt reads) uses this: it never opens the history store.
pub async fn observe(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
) -> Result<Observed, ScopeError> {
    observe_entry(state, session_id, false).await
}

/// One session's status with `lastAssistantLine`, for the List and Read ops only.
pub async fn observe_with_line(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
) -> Result<Observed, ScopeError> {
    observe_entry(state, session_id, true).await
}

const SCREEN_DETECTION_CACHE_MAX_ENTRIES: usize = 512;

/// Memoize `DetectionEngine::detect` by `(screen_revision, title)` since `screen_revision`
/// is a deterministic content hash of `snapshot.text` (`v1-<16-hex>`). Empty revisions bypass
/// the cache so synthetic/unhashed screens are never falsely aliased.
fn detect_screen_cached(
    revision: &str,
    title: &str,
    text: &str,
) -> Option<crate::agent_detect::Detection> {
    if revision.is_empty() {
        let input = crate::agent_detect::ScreenInput {
            rows: text.lines().map(str::to_string).collect(),
            title: title.to_string(),
        };
        return crate::agent_detect::default_engine().detect(&input, None);
    }
    static CACHE: std::sync::OnceLock<
        parking_lot::Mutex<
            std::collections::HashMap<(String, String), Option<crate::agent_detect::Detection>>,
        >,
    > = std::sync::OnceLock::new();
    let cache = CACHE
        .get_or_init(|| parking_lot::Mutex::new(std::collections::HashMap::with_capacity(128)));
    let key = (revision.to_string(), title.to_string());
    if let Some(hit) = cache.lock().get(&key) {
        return hit.clone();
    }
    let input = crate::agent_detect::ScreenInput {
        rows: text.lines().map(str::to_string).collect(),
        title: title.to_string(),
    };
    let detected = crate::agent_detect::default_engine().detect(&input, None);
    let mut guard = cache.lock();
    if guard.len() >= SCREEN_DETECTION_CACHE_MAX_ENTRIES && !guard.contains_key(&key) {
        guard.clear();
    }
    guard.insert(key, detected.clone());
    detected
}

async fn observe_entry(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
    with_last_line: bool,
) -> Result<Observed, ScopeError> {
    observe_entry_inner(state, session_id, with_last_line, None, None).await
}

async fn observe_entry_inner(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
    with_last_line: bool,
    prefetched_details: Option<Result<crate::remote::backend::RemoteSessionDetails, String>>,
    prescanned_siblings: Option<&[reference_history::ReferenceHistorySibling]>,
) -> Result<Observed, ScopeError> {
    // One state reading of a session at a time: a stalled older read must not take a newer stamp.
    let observing = state
        .agent_events
        .observation_lock(session_id)
        .lock_owned()
        .await;
    let details = match prefetched_details {
        Some(result) => result,
        None => state.session_backend.describe_session(session_id).await,
    }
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
        detect_screen_cached(&snapshot.revision, &snapshot.title, &snapshot.text)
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
            let session = if crate::remote::reference_chat::prompt_omo::omo_reads_forms(agent)
                && crate::remote::reference_chat::prompt_omo::omo_form_on_screen(&snapshot.text)
            {
                let identity = reference_chat_identity(state, &target, Some(agent)).await;
                reference_chat_prompt_session_for_screen(state, &identity, agent, &snapshot.text)
                    .await
            } else {
                ReferenceChatPromptSession {
                    jsonl: None,
                    agent_status: reference_chat_agent_status(state, session_id),
                    permissions: state.agent_events.permissions(session_id),
                }
            };
            let detected =
                reference_prompts::reference_open_prompt(agent, &snapshot.text, &session.borrow())
                    .map(reference_prompts::ReferenceOpenPrompt::into_prompt);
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
    let released = state.agent_released(session_id);
    let present = agent_present(state, session_id, || {
        screen.as_ref().map(|snapshot| snapshot.text.clone())
    });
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
    let mut conversation_id = None;
    if let Some(agent) = agent.as_ref().filter(|_| with_last_line) {
        let ticket = state.agent_events.begin_line_read();
        let identity = reference_chat_identity(state, &target, Some(agent)).await;
        let stream = local_history_stream(state, session_id, &identity, prescanned_siblings).await;
        let line = match &stream {
            Some(stream) => last_assistant_line(stream, &identity).await,
            None => None,
        };
        state
            .agent_events
            .finish_line_read(session_id, ticket, line);
        // Only a settled turn can have failed; a working one may still be retrying by itself.
        // Codex writes the failure in the record that ends the turn, and has no failure hook, so
        // its transcript is read whatever state its hooks last reported. The failure of an agent
        // that left the pane is over: nothing typed there reaches it.
        let settled = status.state == AgentControlState::Idle || agent == "codex";
        if settled && released != Some(true) {
            if let Some(stream) = stream {
                turn_fault = read_turn_fault(stream).await;
            }
        }
        conversation_id = identity.agent_session_id;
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
    if let Some(released) = released {
        entry["agentReleased"] = serde_json::json!(released);
    }
    if let Some(present) = present {
        entry["agentPresent"] = serde_json::json!(present);
    }
    if let Some(conversation_id) = conversation_id {
        entry["conversationId"] = serde_json::json!(conversation_id);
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
pub fn session_reason(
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
pub struct WorktreeBranchCache {
    entries: std::sync::Mutex<Option<BranchEntries>>,
}

impl WorktreeBranchCache {
    pub const fn new() -> Self {
        Self {
            entries: std::sync::Mutex::new(None),
        }
    }

    /// The cached branch of `path`, or `resolve(path)` run through `run_blocking` when the
    /// entry is missing or older than the TTL. A failed resolution is cached as `None` too.
    pub async fn branch(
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
pub fn worktree_branch(path: &std::path::Path) -> Option<String> {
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
pub fn last_screen_line(text: &str) -> Option<String> {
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
pub fn stop_cause(state: AgentControlState, failed: bool, completed: bool) -> Option<&'static str> {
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
pub enum InboxDemand {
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
pub fn attention_axes(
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

pub fn observed_at_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}

/// The longest `lastAssistantLine` a list or read entry carries.
pub const LAST_ASSISTANT_LINE_MAX_CHARS: usize = 200;

/// How many newest turn boundaries are read to find the last assistant message.
const LAST_ASSISTANT_LINE_TURNS: usize = 4;

/// The session's own transcript on this machine. `None` when the store is unavailable, remote or
/// not written yet; a missing transcript never fails a list or read.
async fn local_history_stream(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
    identity: &reference_history::ReferenceHistoryIdentity,
    prescanned_siblings: Option<&[reference_history::ReferenceHistorySibling]>,
) -> Option<reference_history::ReferenceHistoryStream> {
    if reference_chat_session_is_remote(state, session_id).await {
        return None;
    }
    let home = reference_chat_history_home(state)?;
    let siblings = match prescanned_siblings {
        Some(all) => all
            .iter()
            .filter(|sibling| sibling.session_id != session_id)
            .cloned()
            .collect(),
        None => reference_chat_siblings(state, session_id).await,
    };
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
pub async fn last_assistant_line(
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
    ferryx_foundation::blocking::run_blocking(move || {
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
pub fn last_assistant_line_of(turns: &[reference_types::ReferenceTurn]) -> Option<String> {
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

pub async fn live(state: &Arc<RemoteGatewayState>, session_id: &str) -> Result<(), ScopeError> {
    reference_chat_ensure_live(state, session_id).await
}

/// Whether a session nothing runs at the moment is, or may still be, brought back by the daemon.
async fn may_return(state: &RemoteGatewayState, session_id: &str) -> bool {
    use crate::daemon::protocol::PaneContinuityState;
    use crate::remote::machine_protocol::SessionDetail;
    let Some(services) = state.machine_services.as_ref() else {
        return false;
    };
    let epoch = Epoch(
        state
            .daemon_epoch
            .load(std::sync::atomic::Ordering::Acquire),
    );
    match services
        .sessions
        .machine_detail_routed(session_id, epoch)
        .await
    {
        Ok(SessionDetail::Running { session }) => session
            .continuity
            .is_some_and(|continuity| continuity.state == PaneContinuityState::Restoring),
        Ok(_) => false,
        Err(code) => code == "MACHINE_SERVICE_UNAVAILABLE",
    }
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
pub async fn handle(
    state: &Arc<RemoteGatewayState>,
    op: AgentControlOp,
) -> Result<serde_json::Value, ScopeError> {
    handle_as(state, op, "owner", None).await
}

/// The daemon-socket reply of a refused supervisor fence. Nothing ran.
pub fn fence_response(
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
pub async fn handle_fenced(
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
pub async fn handle_as(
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
    let owner_answer = crate::supervisor_bridge::supervisor_gateway_bridge().owner_answer_of(&op);
    let result = Box::pin(dispatch(state, op.clone(), actor, authorize)).await;
    if result.is_ok() && op.mutates() {
        crate::supervisor_bridge::supervisor_gateway_bridge().mark_committed();
    }
    if result.is_ok() && op.is_input_mutation() {
        crate::supervisor_bridge::supervisor_gateway_bridge().note_agent_control_input(&op);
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
pub fn is_recovery_card_answer(op: &AgentControlOp) -> bool {
    matches!(op, AgentControlOp::Answer { prompt_id, .. }
        if prompt_id.starts_with(ferryx_hub_proto::supervisor::recovery::CARD_PREFIX))
}

/// An owner's tap on a recovery card, answered by the recovery scheduler instead of the pane.
/// `None` for every other op (including answers to real pane prompts).
pub async fn recovery_card_answer(
    op: &AgentControlOp,
) -> Option<Result<serde_json::Value, ScopeError>> {
    let AgentControlOp::Answer {
        prompt_id, answer, ..
    } = op
    else {
        return None;
    };
    let result = crate::supervisor_bridge::supervisor_gateway_bridge()
        .answer_recovery_card(prompt_id, answer.option_index)
        .await?;
    if result.is_ok() {
        crate::supervisor_bridge::supervisor_gateway_bridge().mark_committed();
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
pub const SUPERVISOR_CHANGED_EVENT: &str = "supervisor_changed";

/// Machine-events type a paired phone refetches the supervisor snapshot on.
pub const SUPERVISOR_CHANGED_MACHINE_EVENT: &str = "supervisorChanged";

/// Tell every Supervisor view to refetch: the desktop and mirror through their desktop event,
/// machine-scope sockets through their own event domain. `payload` names what changed
/// (`{sessionId}` or `{laneKey}`).
pub fn publish_supervisor_changed(state: &RemoteGatewayState, payload: serde_json::Value) {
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

pub async fn dispatch(
    state: &Arc<RemoteGatewayState>,
    op: AgentControlOp,
    actor: &str,
    authorize: Option<AsyncAuthorizer>,
) -> Result<serde_json::Value, ScopeError> {
    // Only this computer's owner and hub set a launch profile; every other actor is a device or
    // a paired caller.
    if actor != "owner"
        && matches!(
            &op,
            AgentControlOp::Spawn {
                profile: Some(_),
                ..
            }
        )
    {
        return Err(refused_launch_profile());
    }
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

pub async fn list_sessions(state: &Arc<RemoteGatewayState>) -> serde_json::Value {
    // Describe every session once up front so `local_history_stream` reuses a shared O(N) sibling
    // snapshot instead of re-listing and re-describing all N-1 siblings per session (O(N^2)).
    let all_ids = state.session_backend.list_sessions().await;
    let described: Vec<(
        String,
        Result<crate::remote::backend::RemoteSessionDetails, String>,
    )> = stream::iter(all_ids)
        .map(|id| async move {
            let details = state.session_backend.describe_session(&id).await;
            (id, details)
        })
        .buffered(LIST_CONCURRENCY)
        .collect()
        .await;
    let all_siblings = Arc::new(
        described
            .iter()
            .map(|(id, details)| reference_history::ReferenceHistorySibling {
                session_id: id.clone(),
                cwd: details
                    .as_ref()
                    .ok()
                    .and_then(|d| d.worktree_path.as_ref())
                    .map(|path| path.to_string_lossy().into_owned()),
            })
            .collect::<Vec<_>>(),
    );
    // Paired-host proxy sessions (`daemon-session:*`) mirror panes owned by another
    // machine that already reports them in the fleet under its own host id; listing
    // proxies here would surface every paired pane twice in the panel and Inbox.
    let local_sessions: Vec<_> = described
        .into_iter()
        .filter(|(id, _)| !crate::terminal::paired_runtime::Runtime::owns(id))
        .collect();
    let entries: Vec<serde_json::Value> = stream::iter(local_sessions)
        .map(|(id, details)| {
            let siblings = Arc::clone(&all_siblings);
            async move {
                match observe_entry_inner(state, &id, true, Some(details), Some(&siblings)).await {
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
            }
        })
        .buffered(LIST_CONCURRENCY)
        .collect()
        .await;
    serde_json::json!({ "sessions": entries })
}

pub async fn dispatch_with_runtime(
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
            expected_conversation_id,
            receipt,
        } => {
            enforce_conversation_guard(state, &session_id, expected_conversation_id.as_deref())?;
            let authorize = with_conversation_guard_authorize(
                state,
                session_id.clone(),
                expected_conversation_id,
                authorize,
            );
            send_text_async(
                state,
                session_id,
                text,
                request_id,
                authorize,
                (
                    crate::agent_control::delivery::TypingMode::Explicit,
                    receipt,
                ),
            )
            .await
        }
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
            expected_conversation_id,
        } => {
            if request_id.trim().is_empty() {
                return Err(reference_chat_scope(
                    ScopeErrorCode::InvalidRequest,
                    "a delivery needs its request id",
                ));
            }
            enforce_conversation_guard(state, &session_id, expected_conversation_id.as_deref())?;
            let authorize = with_conversation_guard_authorize(
                state,
                session_id.clone(),
                expected_conversation_id,
                authorize,
            );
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
        AgentControlOp::WaitMulti {
            session_ids,
            mode,
            until,
            timeout_ms,
        } => {
            if session_ids.is_empty()
                || session_ids
                    .iter()
                    .any(|sid| !ferryx_daemon_client::agent_transcript::is_valid_session_id(sid))
            {
                return Err(reference_chat_scope(
                    ScopeErrorCode::InvalidRequest,
                    "sessionIds must be a non-empty list of valid session ids",
                ));
            }
            if !events::until_is_known(&until) {
                return Err(reference_chat_scope(
                    ScopeErrorCode::InvalidRequest,
                    "until must be working, blocked, idle, prompt or any",
                ));
            }
            let timeout_ms = policy::clamp_wait_timeout(timeout_ms)?;
            let outcome = events::wait_multi(
                &state.agent_events,
                &session_ids,
                mode,
                &until,
                std::time::Duration::from_millis(timeout_ms),
            )
            .await;
            serde_json::to_value(&outcome).map_err(|err| {
                reference_chat_scope(ScopeErrorCode::InvalidRequest, err.to_string())
            })
        }
        AgentControlOp::TurnResult { request_id } => turns::query(state, request_id).await,
        AgentControlOp::CloseRequest { request_id, age_ms } => {
            turns::close_request(state, request_id, age_ms).await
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
            profile,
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
                    profile,
                    request_id,
                },
                authorize,
            )
            .await
        }
        AgentControlOp::Ask(mut payload) => {
            let hold = std::mem::take(&mut payload.hold);
            team_ask_authorized(state, payload, hold, authorize).await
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
    let agent = provider_report(state, &session_id).and_then(|report| report.agent);
    let presses = stop_presses(agent.as_deref());
    let mut reply = serde_json::Value::Null;
    for press in 0..presses {
        if press > 0 {
            tokio::time::sleep(STOP_PRESS_GAP).await;
        }
        // Each press is its own Stop record, so a retried request does not press twice more.
        let press_id = if press == 0 {
            request_id.clone()
        } else {
            format!("{request_id}:press-{}", press + 1)
        };
        let stop = reference_input::ReferenceStopRequest {
            target: &target,
            request_id: &press_id,
            payload: &payload,
            authorize: authorize.as_ref(),
            alive: &alive,
        };
        let writer = reference_input::ReferenceSessionWriter::new(
            state.session_backend.as_ref(),
            &state.agent_events,
            &press_id,
        );
        let pressed = outcome_result(reference_chat_runtime().input.stop(&stop, &writer).await)?;
        if press == 0 {
            reply = pressed;
        }
    }
    turns::stopped(state, &session_id).await;
    Ok(reply)
}

/// The pause between two presses of the interrupt key.
const STOP_PRESS_GAP: std::time::Duration = std::time::Duration::from_millis(500);

/// How many times the interrupt key is pressed to end `agent`'s turn. Measured on omarchy
/// (2026-12-29, mhc 2026.12.25): maho's first Escape only pauses its display ("Paused"), a further
/// one aborts the turn ("assistant: (aborted)"). Every other agent ends its turn on one press.
fn stop_presses(agent: Option<&str>) -> usize {
    match agent {
        Some(agent) if ferryx_terminal::foreground::same_agent_family(agent, "maho") => 2,
        _ => 1,
    }
}

fn refused_launch_profile() -> ScopeError {
    coded(
        ScopeErrorCode::Unsupported,
        ferryx_agent_control_proto::LAUNCH_PROFILE_REMOTE_REFUSED_CODE,
        "a launch profile is not accepted from a remote device or paired caller".to_string(),
    )
}

/// Desktop event a spawned agent pane is announced with; the desktop adopts the live session
/// as a split beside its parent's pane (or as a tab when it has no parent here).
pub const AGENT_SPAWNED_EVENT: &str = "agent_spawned";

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
    profile: Option<ferryx_agent_control_proto::LaunchProfile>,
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
        profile,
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
        profile: profile
            .as_ref()
            .map(ferryx_agent_control_proto::LaunchProfile::redacted),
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
    // Recorded before the pane exists. A store that cannot be written does not refuse the spawn:
    // the prompt's result is then Unknown. Only the same id with another brief refuses it.
    let prompt_request_id = turns::spawn_prompt_id(&request_id);
    let prompt_record = match &prompt {
        Some(prompt) => turns::record_queued(state, &prompt_request_id, "", prompt, None).await?,
        None => None,
    };
    let spawned = sessions
        .spawn_agent_pane(crate::daemon::session_service::AgentPaneRequest {
            client_request_id: &request_id,
            agent: spec.id,
            workspace_id: &workspace_id,
            worktree,
            cwd: cwd.clone(),
            command,
            args,
            profile,
            lineage: lineage.clone(),
            name: name.clone().filter(|_| lineage.is_none()),
        })
        .await;
    let session_id = match spawned {
        Ok(session_id) => session_id,
        Err(failure) => {
            if let Some(record) = prompt_record {
                record.undo().await;
            }
            return Err(coded(failure.code, failure.wire, failure.message));
        }
    };
    if let Some(record) = prompt_record {
        record.attach(&session_id).await;
    }
    drop(admission);
    // The desktop adopts a spawned pane as a tab; the supervisor's work (a pane its hub launched
    // and the panes those start) is in no person's layout, so it is not announced.
    if sessions.shown_to_people(&session_id) {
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
    }
    if let Some(prompt) = prompt {
        let state = Arc::clone(state);
        let session_id = session_id.clone();
        ferryx_foundation::task::spawn(async move {
            deliver_spawn_prompt(&state, &session_id, prompt, prompt_request_id, authorize).await;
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
pub fn launch_command_resolves(command: &str, search_paths: &[std::path::PathBuf]) -> bool {
    let command = command.trim();
    if command.contains('/') || command.contains('\\') {
        return std::path::Path::new(command).is_file();
    }
    ferryx_scope::agent_discovery::resolve_binary(command, search_paths).is_some()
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
    // Its agent has to be up and idle: a quiet screen before the agent started is not idle.
    if let Err(refusal) = typing_gate::wait_admissible(
        state,
        session_id,
        None,
        crate::agent_control::delivery::TypingMode::WhenIdle,
        SPAWN_PROMPT_IDLE_WAIT,
    )
    .await
    {
        tracing::warn!(
            session_id,
            code = refusal.code(),
            "a spawned pane never became ready; its prompt was not delivered"
        );
        fail_prompt(state, &request_id, Some(refusal.code()), &refusal.message()).await;
        return;
    }
    // Straight to the delivery, not through `handle_as`: that path dispatches spawns, and a
    // spawn whose task re-enters it would make this future's type recursive.
    let op = AgentControlOp::Deliver {
        session_id: session_id.to_string(),
        text: prompt.clone(),
        request_id: request_id.clone(),
        observe_ms: 0,
        expected_conversation_id: None,
    };
    let deadline = ferryx_agent_control_proto::delivery::observe_deadline(0);
    let result = match authorize {
        Some(authorize) => {
            DELIVER_ASYNC_AUTHORIZE
                .scope(
                    authorize,
                    crate::agent_control::delivery::deliver(
                        state,
                        session_id,
                        prompt,
                        request_id.clone(),
                        deadline,
                        None,
                    ),
                )
                .await
        }
        None => {
            crate::agent_control::delivery::deliver(
                state,
                session_id,
                prompt,
                request_id.clone(),
                deadline,
                None,
            )
            .await
        }
    };
    let outcome = match &result {
        Ok(_) => "OK".to_string(),
        Err(error) => control_wire_code(error).to_string(),
    };
    record_audit(state, AuditRecord::for_op("owner", &op, outcome));
    match result {
        Ok(crate::agent_control::delivery::DeliveryReport::NotReady { code, .. }) => {
            fail_prompt(state, &request_id, Some(&code), "the pane was not ready").await;
        }
        Ok(_) => {}
        Err(error) => {
            tracing::warn!(session_id, code = ?error.code, "a spawned pane's prompt was not delivered");
            fail_prompt(
                state,
                &request_id,
                Some(control_wire_code(&error)),
                &error.message,
            )
            .await;
        }
    }
}

async fn fail_prompt(
    state: &Arc<RemoteGatewayState>,
    request_id: &str,
    code: Option<&str>,
    message: &str,
) {
    turns::not_delivered(state, request_id, code, message).await;
}

/// The companion store file beside the machine journal (`remote::companion_state`).
pub const TEAM_MACHINE_STATE_FILE: &str = "team-machine-state.v1.json";

/// One daemon's team-machine state: the companion store, the inbox over it and the send-queue
/// worker. Opened on first use and kept for the daemon's lifetime.
pub struct TeamMachine {
    pub companion: Arc<crate::remote::companion_state::CompanionStateStore>,
    pub inbox: crate::agent_control::inbox::InboxStore,
    pub worker: Arc<crate::agent_control::send_queue::SendQueueWorker>,
    /// Per session, what its open inbox asks demand. Refreshed after every inbox change, so a
    /// list or a read never touches the disk for it.
    pub open_asks: parking_lot::Mutex<std::collections::HashMap<String, InboxDemand>>,
    /// Per session, the highest-priority open [`InboxItem`] for surfacing `InboxAsk` /
    /// `InboxSecret` onto `observe_entry` / `FleetSession` without touching disk on reads.
    pub open_ask_items: parking_lot::Mutex<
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

#[cfg(any(test, feature = "test-support"))]
type TestTeamPaths =
    parking_lot::Mutex<Vec<(std::sync::Weak<events::AgentEventBus>, std::path::PathBuf)>>;

#[cfg(any(test, feature = "test-support"))]
fn test_team_paths() -> &'static TestTeamPaths {
    static PATHS: std::sync::OnceLock<TestTeamPaths> = std::sync::OnceLock::new();
    PATHS.get_or_init(Default::default)
}

/// Gives a test gateway (which has no machine services) a companion store at `path`.
#[cfg(any(test, feature = "test-support"))]
pub fn use_team_machine_store_for_test(state: &RemoteGatewayState, path: std::path::PathBuf) {
    test_team_paths()
        .lock()
        .push((Arc::downgrade(&state.agent_events), path));
}

/// Where this daemon's companion store lives: beside the machine journal.
fn team_machine_path(state: &RemoteGatewayState) -> Option<std::path::PathBuf> {
    #[cfg(any(test, feature = "test-support"))]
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
pub async fn team_machine(state: &Arc<RemoteGatewayState>) -> Result<Arc<TeamMachine>, ScopeError> {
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
        // A closed pane reaches the worker through the bus; one whose child ends by itself only
        // through the terminal service.
        let mut exits = state.terminal_service.subscribe_exits();
        let worker = Arc::downgrade(&team.worker);
        ferryx_foundation::task::spawn(async move {
            loop {
                let exit = exits.recv().await;
                let Some(worker) = worker.upgrade() else {
                    return;
                };
                match exit {
                    Ok(session_id) => worker.session_exited(&session_id),
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        worker.poke_pending()
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                }
            }
        });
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
pub struct DaemonSendDispatcher {
    pub state: std::sync::Weak<RemoteGatewayState>,
}

impl crate::agent_control::send_queue::SendDispatcher for DaemonSendDispatcher {
    fn turn_open(&self, session_id: String) -> futures_util::future::BoxFuture<'static, bool> {
        let state = self.state.upgrade();
        Box::pin(async move {
            let Some(state) = state else {
                return false;
            };
            let registry = state
                .machine_services
                .as_ref()
                .and_then(|services| services.sessions.session_agent_type(&session_id));
            turns::turn_open(&state, &session_id, registry.as_deref()).await
        })
    }

    fn rederive_busy(
        &self,
        session_id: String,
    ) -> futures_util::future::BoxFuture<'static, ferryx_agent_control::delivery::Rederived> {
        let state = self.state.upgrade();
        Box::pin(async move {
            let Some(state) = state else {
                return ferryx_agent_control::delivery::Rederived::Held;
            };
            let registry = state
                .machine_services
                .as_ref()
                .and_then(|services| services.sessions.session_agent_type(&session_id));
            turns::rederive_busy(&state, &session_id, registry.as_deref()).await
        })
    }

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
            // Inbox mail is asked for by the request id of the answer it carries.
            if let crate::agent_control::send_queue::SendKind::InboxMail { mail_key, .. } =
                &row.kind
            {
                if let Err(error) = turns::record_queued(
                    &state,
                    &row.request_id,
                    &row.session_id,
                    &row.text,
                    Some(mail_key),
                )
                .await
                {
                    tracing::error!(message = %error.message, "inbox mail was not recorded");
                }
            }
            let result = match enforce_conversation_guard(
                &state,
                &row.session_id,
                row.expected_conversation_id.as_deref(),
            ) {
                // "Send now" may type while the agent works, as sending from the composer does;
                // the typing gate still refuses a shell, a booting or stopped agent and a prompt.
                Ok(()) if row.immediate => send_text_async(
                    &state,
                    row.session_id.clone(),
                    row.text.clone(),
                    Some(row.request_id.clone()),
                    wrap_sync_authorize(authorize),
                    (
                        crate::agent_control::delivery::TypingMode::Explicit,
                        row.receipt,
                    ),
                )
                .await
                .map(|_| {
                    crate::agent_control::delivery::DeliveryReport::Accepted {
                        request_id: row.request_id.clone(),
                        session_id: row.session_id.clone(),
                        code: "SENT_NOW".into(),
                    }
                }),
                Ok(()) => {
                    crate::agent_control::delivery::deliver(
                        &state,
                        &row.session_id,
                        row.text.clone(),
                        row.request_id.clone(),
                        deadline,
                        authorize,
                    )
                    .await
                }
                Err(error) => Err(error),
            };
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
                        expected_conversation_id: row.expected_conversation_id.clone(),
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

    fn occupant(
        &self,
        session_id: &str,
        named_registry: Option<&str>,
    ) -> crate::agent_control::delivery::PaneOccupant {
        match self.state.upgrade() {
            Some(state) => typing_gate::occupant(&state, session_id, named_registry),
            None => crate::agent_control::delivery::PaneOccupant::Unverified,
        }
    }

    fn alive(&self, session_id: String) -> futures_util::future::BoxFuture<'static, bool> {
        let state = self.state.upgrade();
        Box::pin(async move {
            // A gateway shutting down says nothing about the pane; its rows wait.
            let Some(state) = state else {
                return true;
            };
            let gone = matches!(
                live(&state, &session_id).await,
                Err(error) if matches!(error.code, ScopeErrorCode::NotFound | ScopeErrorCode::TargetExpired)
            );
            !gone || may_return(&state, &session_id).await
        })
    }

    fn mutation_failed(&self, event: crate::remote::machine_protocol::MutationFailedEvent) {
        if let Some(state) = self.state.upgrade() {
            publish_mutation_failed(&state, &event);
            ferryx_foundation::task::spawn(async move {
                fail_prompt(&state, &event.request_id, Some(&event.code), &event.message).await;
            });
        }
    }

    fn provider_session_id(&self, session_id: &str) -> Option<String> {
        let state = self.state.upgrade()?;
        state
            .machine_services
            .as_ref()
            .and_then(|services| services.sessions.session_provider_session(session_id))
            .map(|s| s.id)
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
    let expected = row.expected_conversation_id.clone();
    let chat = row.chat;
    let device_check: Option<Arc<dyn Fn() -> Result<(), ScopeError> + Send + Sync>> =
        row.submitted_by_device_id.clone().map(|device_id| {
            let auth = Arc::clone(&state.auth_manager);
            let switch = Arc::clone(&state.agent_control_policy);
            let op =
                AgentControlOp::ScheduledSend(ferryx_agent_control_proto::ScheduledSendPayload {
                    request_id: row.request_id.clone(),
                    session_id: row.session_id.clone(),
                    text: row.text.clone(),
                    mode: row.mode,
                    expected_conversation_id: row.expected_conversation_id.clone(),
                    receipt: row.receipt,
                });
            Arc::new(move || {
                let device = auth.live_device(&device_id).ok_or_else(|| {
                    reference_chat_scope(
                        ScopeErrorCode::Unauthorized,
                        "the device that queued this send is no longer paired; nothing was typed",
                    )
                })?;
                if chat {
                    return if device.permission == DevicePermission::Control {
                        Ok(())
                    } else {
                        Err(reference_chat_scope(
                            ScopeErrorCode::Forbidden,
                            "a view-only device cannot type into a pane",
                        ))
                    };
                }
                let allowed = if device.account_machine_id.is_some() {
                    !switch.excludes(&device.id)
                } else {
                    switch.permits(&device.id)
                };
                policy::authorize_agent_control_op(&device, &op, allowed)
            }) as Arc<dyn Fn() -> Result<(), ScopeError> + Send + Sync>
        });
    match (device_check, expected) {
        (None, None) => None,
        (Some(check), None) => Some(check),
        (device_check, Some(expected)) => {
            let state = Arc::clone(state);
            let session_id = row.session_id.clone();
            Some(Arc::new(move || {
                if let Some(check) = &device_check {
                    check()?;
                }
                enforce_conversation_guard(&state, &session_id, Some(&expected))
            }))
        }
    }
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

pub fn inbox_scope_error(error: crate::agent_control::inbox::InboxError) -> ScopeError {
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

pub async fn team_blocking<T: Send + 'static>(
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
pub async fn team_ask(
    state: &Arc<RemoteGatewayState>,
    payload: ferryx_agent_control_proto::AskPayload,
    hold: ferryx_agent_control_proto::AskHold,
) -> Result<serde_json::Value, ScopeError> {
    team_ask_authorized(state, payload, hold, None).await
}

/// [`team_ask`] with an optional caller authorizer. When `payload.deliver_to_session` is `true`,
/// the same pane-write policy checks and `expected_conversation_id` precondition as `Deliver` are
/// enforced both before opening the ask and again before delivering the human's answer into the
/// target session.
pub async fn team_ask_authorized(
    state: &Arc<RemoteGatewayState>,
    payload: ferryx_agent_control_proto::AskPayload,
    hold: ferryx_agent_control_proto::AskHold,
    authorize: Option<AsyncAuthorizer>,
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
    if payload.deliver_to_session && hold.secret_request.is_some() {
        return Err(reference_chat_scope(
            ScopeErrorCode::InvalidRequest,
            "a secret request cannot be delivered to a session",
        ));
    }
    if payload.deliver_to_session {
        if let Some(auth) = &authorize {
            auth.authorize().await?;
        }
    }
    if payload.expected_conversation_id.is_some() {
        enforce_conversation_guard(
            state,
            &payload.session_id,
            payload.expected_conversation_id.as_deref(),
        )?;
    }
    live(state, &payload.session_id).await?;
    let team = team_machine(state).await?;
    let inbox = team.inbox.clone();
    let session_id = payload.session_id.clone();
    let deliver_to_session = payload.deliver_to_session;
    let expected_conversation_id = payload.expected_conversation_id.clone();
    let ask_request_id = payload.request_id.clone();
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
        if deliver_to_session {
            enforce_conversation_guard(state, &session_id, expected_conversation_id.as_deref())?;
            let deliver_authorize = with_conversation_guard_authorize(
                state,
                session_id.clone(),
                expected_conversation_id,
                authorize,
            );
            let deadline = ferryx_agent_control_proto::delivery::observe_deadline(0);
            let deliver_req_id = format!("{ask_request_id}:deliver");
            let report = match deliver_authorize {
                Some(auth) => {
                    DELIVER_ASYNC_AUTHORIZE
                        .scope(
                            auth,
                            crate::agent_control::delivery::deliver(
                                state,
                                &session_id,
                                answer,
                                deliver_req_id,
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
                        answer,
                        deliver_req_id,
                        deadline,
                        None,
                    )
                    .await?
                }
            };
            settled["delivered"] = serde_json::json!(true);
            settled["delivery"] = serde_json::to_value(&report).map_err(team_store_error)?;
        }
    }
    Ok(serde_json::json!({ "inbox": settled }))
}

/// Whether this daemon's own inbox holds the ask `ask_id`. Only a definite "no such ask" is
/// `false`: a store that cannot be opened or read answers `true`, so the answer runs here and
/// reports that failure instead of leaving the machine.
pub async fn inbox_holds_ask(state: &Arc<RemoteGatewayState>, ask_id: &str) -> bool {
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
#[cfg(any(test, feature = "test-support"))]
pub async fn open_ask_for_test(state: &Arc<RemoteGatewayState>, session_id: &str) -> String {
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
pub async fn record_inbox_answer(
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
    enforce_conversation_guard(
        state,
        &payload.session_id,
        payload.expected_conversation_id.as_deref(),
    )?;
    live(state, &payload.session_id).await?;
    let team = team_machine(state).await?;
    let session_id = payload.session_id.clone();
    // Recorded before the row exists, since the queue may type it at once.
    let request_id = payload.request_id.clone();
    let text = payload.text.clone();
    let record = turns::record_queued(state, &request_id, &session_id, &payload.text, None).await?;
    let row = match team.worker.submit(payload, submitted_by).await {
        Ok(row) => row,
        Err(error) => {
            // A submit can fail after its row was written; that row still types.
            let queue = team.worker.store().clone();
            let queued =
                team_blocking(move || queue.get(&request_id).map_err(queue_scope_error)).await;
            // One request id is one message (the turn store and the queue both refuse the same id
            // with other text), so the row under this id, if any, is this message: then it still
            // types and its record stays. No row means nothing was queued: the record goes back.
            let ours = |row: &crate::agent_control::send_queue::QueuedSend| {
                row.session_id == session_id && row.text == text
            };
            if queued.is_ok_and(|row| !row.as_ref().is_some_and(ours)) {
                if let Some(record) = record {
                    record.undo().await;
                }
            }
            return Err(queue_scope_error(error));
        }
    };
    publish_supervisor_changed(state, serde_json::json!({ "sessionId": session_id }));
    Ok(serde_json::json!({ "requestId": row.request_id, "delivery": row.status.canonical() }))
}

/// Resolves a send held with an unknown outcome. Types nothing, and leaves the pane's input box
/// to the draft tracker (a real draft is never cleared); sends held behind it are drained.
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
    team.worker.poke(&payload.session_id);
    Ok(serde_json::json!({
        "cleared": true,
        "delivery": resolved.map(|row| row.status.canonical()),
    }))
}

/// Type `text` into `session_id` as one submit: the `Send` operation, and the typing step of a
/// delivery. Its writer marks the pane's input ledger at each write, under the target's step.
///
/// Under the step, right before the first byte, the typing gate judges the pane for `mode`
/// ([`typing_gate::admit`]): nothing is typed into a shell, a booting, stopped or exited agent,
/// an open prompt, or - for [`TypingMode::WhenIdle`] - a pane that is not idle. A refusal types
/// nothing and carries its `refusalCode`.
pub async fn send_text(
    state: &Arc<RemoteGatewayState>,
    session_id: String,
    text: String,
    request_id: Option<String>,
    authorize: Option<Arc<dyn Fn() -> Result<(), ScopeError> + Send + Sync>>,
    mode: crate::agent_control::delivery::TypingMode,
) -> Result<serde_json::Value, ScopeError> {
    let authorize = match wrap_sync_authorize(authorize) {
        Some(authorize) => Some(authorize),
        None => DELIVER_ASYNC_AUTHORIZE.try_with(Arc::clone).ok(),
    };
    // An idle-gated delivery is one whose sender may ask what became of it.
    let receipt = mode == crate::agent_control::delivery::TypingMode::WhenIdle;
    send_text_async(
        state,
        session_id,
        text,
        request_id,
        authorize,
        (mode, receipt),
    )
    .await
}

/// [`send_text`] for a daemon's own notice: typed into an idle pane, and nobody asks whether it
/// arrived, so a record that cannot be written does not hold it back.
pub async fn send_notice(
    state: &Arc<RemoteGatewayState>,
    session_id: String,
    text: String,
    request_id: String,
) -> Result<serde_json::Value, ScopeError> {
    let mode = crate::agent_control::delivery::TypingMode::WhenIdle;
    let authorize = DELIVER_ASYNC_AUTHORIZE.try_with(Arc::clone).ok();
    send_text_async(
        state,
        session_id,
        text,
        Some(request_id),
        authorize,
        (mode, false),
    )
    .await
}

async fn send_text_async(
    state: &Arc<RemoteGatewayState>,
    session_id: String,
    text: String,
    request_id: Option<String>,
    authorize: Option<AsyncAuthorizer>,
    (mode, receipt): (crate::agent_control::delivery::TypingMode, bool),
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
        let clock = turns::SubmitClock::default();
        let submit = reference_input::ReferenceSubmitRequest {
            target: &target,
            request_id: &request_id,
            payload: &payload,
            bracketed_paste: &move || hub.is_bracketed_paste_enabled(&paste_session),
            pasted_images: &[],
            blocked_prompt: None,
            arrived_at_ms: clock.now_ms(),
            last_typed_at_ms: None,
            authorize: authorize.as_ref(),
        };
        let recorded = parking_lot::Mutex::new(None);
        let recording = std::sync::atomic::AtomicBool::new(false);
        let record_failure = parking_lot::Mutex::new(None);
        let probe = || async {
            let seen =
                typing_gate::admit(&state, &target, &session_id, agent.as_deref(), mode).await;
            if !matches!(seen, reference_input::ReferencePromptProbe::Clear) {
                return seen;
            }
            if !recording.swap(true, std::sync::atomic::Ordering::SeqCst) {
                let write = turns::record_typing(
                    &state,
                    &session_id,
                    agent.as_deref(),
                    &request_id,
                    &payload.text,
                    receipt,
                );
                match clock.exclude(write).await {
                    Ok(record) => *recorded.lock() = record,
                    Err(error) => {
                        let message = error.message.clone();
                        *record_failure.lock() = Some(error);
                        return reference_input::ReferencePromptProbe::Blocked(message);
                    }
                }
            }
            // The record was written across an await: judge the pane once more.
            typing_gate::recheck(&state, &session_id, agent.as_deref(), mode)
        };
        let writer = reference_input::ReferenceSessionWriter::new(
            state.session_backend.as_ref(),
            &state.agent_events,
            &request_id,
        );
        let outcome = reference_chat_runtime()
            .input
            .submit_with_probe(&submit, probe, &writer, &clock)
            .await;
        if let Some(error) = record_failure.into_inner() {
            return Err(error);
        }
        if let Some(record) = recorded.into_inner() {
            if matches!(
                outcome,
                reference_input::ReferenceInputOutcome::NotTyped { .. }
            ) {
                record.undo().await;
            } else {
                record.confirm(&state).await;
            }
        }
        outcome_result(outcome)
    });
    transaction.await.unwrap_or_else(|error| {
        Err(reference_chat_scope(
            ScopeErrorCode::OperationOutcomeUnknown,
            format!("the input transaction did not finish; its outcome is unknown: {error}"),
        ))
    })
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

/// The desktop's view of one detected card. A multi-select card has none: that view's answer
/// names one option, so its Inbox leaves the card to the chat and the pane.
pub fn prompt_view(
    prompt: &reference_types::ReferencePrompt,
    screen_revision: String,
) -> Option<crate::daemon::protocol::AgentPromptView> {
    (!prompt.multi_select).then(|| card_view(prompt, screen_revision))
}

/// What a card says, of any kind: what its durable record keeps. The "type your own answer" row
/// is not an option: it is answered with free text.
fn card_view(
    prompt: &reference_types::ReferencePrompt,
    screen_revision: String,
) -> crate::daemon::protocol::AgentPromptView {
    use crate::daemon::protocol::{AgentPromptView, AgentPromptViewKind, AgentPromptViewOption};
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
    AgentPromptView {
        prompt_id: prompt.id.clone(),
        screen_revision,
        question,
        options,
        kind,
        needs_confirmation,
        // Only the terminal can answer it: said here so it never reads as "no prompt".
        answer_status: (prompt.answer_status.as_deref()
            == Some(reference_prompts::REFERENCE_PROMPT_TERMINAL_ONLY))
        .then(|| reference_prompts::REFERENCE_PROMPT_TERMINAL_ONLY.to_string()),
    }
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
pub fn pending_input_of(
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

pub fn pending_now_secs() -> u64 {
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
pub async fn on_pending_journal<T, F>(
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
pub async fn record_reference_card(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
    screen_revision: &str,
    prompt: Option<&reference_types::ReferencePrompt>,
) {
    let found = prompt.map(|prompt| {
        pending_input_of(session_id, &card_view(prompt, screen_revision.to_string()))
    });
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
        .map(|prompt| card_view(prompt, snapshot.revision.clone()))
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
    let detected = reference_prompts::reference_open_prompt(agent, &screen.text, &session.borrow())
        .map(reference_prompts::ReferenceOpenPrompt::into_prompt);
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
        .map(|prompt| card_view(prompt, snapshot.revision.clone()))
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
        let prompt_session = if crate::remote::reference_chat::prompt_omo::omo_reads_forms(&agent) {
            let identity = reference_chat_identity(&state_owned, &target, Some(&agent)).await;
            reference_chat_prompt_session(&state_owned, &identity).await
        } else {
            ReferenceChatPromptSession {
                jsonl: None,
                agent_status: reference_chat_agent_status(
                    &state_owned,
                    &target.target.backend_session_id,
                ),
                permissions: state_owned
                    .agent_events
                    .permissions(&target.target.backend_session_id),
            }
        };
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
        )
        .answering();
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
pub async fn prompt_get(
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
        let prompt =
            reference_prompts::reference_open_prompt(&agent, &snapshot.text, &session.borrow())
                .map(reference_prompts::ReferenceOpenPrompt::into_prompt);
        let prompt = reference_prompts::reference_prompt_occurrence_after_restart(
            state,
            session_id,
            prompt,
            &snapshot.revision,
        )
        .await?;
        if let Some(prompt) = prompt.as_ref().filter(|prompt| prompt.multi_select) {
            // On the pane and answerable from the chat, but not through this view.
            record_reference_card(state, session_id, &snapshot.revision, Some(prompt)).await;
            return Ok(None);
        }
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
pub async fn prompt_answer(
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

pub async fn prompt_resolve_ambiguous(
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
pub async fn answer_reference_card(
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
pub async fn prompt_answer_under(
    state: &Arc<RemoteGatewayState>,
    session_id: String,
    prompt_id: String,
    screen_revision: String,
    answer: crate::daemon::protocol::AgentPromptAnswerInput,
    registry_id: Option<String>,
    claimed_request_id: Option<String>,
) -> Result<crate::scoped_contracts::DeliveryReceipt, ScopeError> {
    let owner_answer = crate::supervisor_bridge::supervisor_gateway_bridge()
        .owner_prompt_answer_of(&session_id, &prompt_id, answer.key.as_deref());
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
pub fn stamp_remote_receipt_host(value: &mut serde_json::Value, host_id: &str) {
    if let Some(host) = value.pointer_mut("/receipt/target/hostId") {
        *host = serde_json::Value::String(host_id.to_string());
    }
}

pub fn forward_code(code: &str) -> String {
    match code {
        "PAIRED_HOST_CAPABILITY_UNAVAILABLE" => "UNSUPPORTED".into(),
        "SESSION_NOT_FOUND" | "SESSION_EXPIRED" => "NOT_FOUND".into(),
        other => other.to_string(),
    }
}

/// Forward one operation to a paired host. Executes once. An ambiguous transport error is
/// `OPERATION_OUTCOME_UNKNOWN` and is not issued again, even when the caller omitted a request id.
pub async fn forward_daemon(
    state: &Arc<RemoteGatewayState>,
    hosts: &crate::paired_host::service::PairedHostService,
    host_id: String,
    op: AgentControlOp,
    fence: Option<ferryx_agent_control_proto::fence::SupervisorFence>,
) -> crate::daemon::protocol::DaemonResponse {
    if matches!(
        &op,
        AgentControlOp::Spawn {
            profile: Some(_),
            ..
        }
    ) {
        record_audit(
            state,
            AuditRecord::for_op(
                "owner",
                &op,
                ferryx_agent_control_proto::LAUNCH_PROFILE_REMOTE_REFUSED_CODE,
            ),
        );
        return error_response(refused_launch_profile());
    }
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
    let host = match ferryx_paired_host_runtime::host_ref::resolve_host(&known, host_id) {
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
                    crate::supervisor_bridge::supervisor_gateway_bridge().mark_committed();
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
                extra_error_details(&error.details),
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
pub struct FenceBody {
    pub account: String,
    pub fence: u64,
    /// The bot whose lease raised the fence; absent = `default` (an older holder).
    #[serde(
        default,
        deserialize_with = "ferryx_agent_control_proto::fence::deserialize_optional_supervisor_id"
    )]
    pub supervisor_id: Option<String>,
}

/// `POST /api/v1/supervisor/fence`: a new lease holder raises this machine's fence for its
/// account before its first dispatch, so the previous holder's lower fence is refused here
/// from now on. A lower fence than the stored one is refused `STALE_SUPERVISOR_FENCE`.
pub async fn http_supervisor_fence(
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
pub fn http_device(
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

pub async fn http_device_async(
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

/// [`http_device_async`] for a read of one pane's content (its state, its turn's reply). A device
/// that may not use agent control is told no such pane exists, as every other read of a pane it
/// may not see tells it ([`http_sees`]): the answer must not reveal which panes exist.
async fn http_pane_reader(
    state: &RemoteGatewayState,
    headers: &HeaderMap,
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
    if device.access_scope != crate::remote::auth::DeviceAccessScope::Machine {
        return Err(reference_chat_refusal(
            &crate::remote::server::reference_chat_unknown_session(),
        ));
    }
    authorize_http_device(state, device, false).map_err(|error| reference_chat_refusal(&error))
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
pub fn http_machine_peer(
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

pub async fn http_machine_peer_async(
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
pub fn machine_peer_permitted(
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
pub fn unvouched_grant_refusal(message: &str) -> Response {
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
pub struct EventsQuery {
    #[serde(default)]
    after: u64,
    #[serde(default)]
    instance: Option<String>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct WaitQuery {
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
pub struct SendBody {
    pub text: String,
    #[serde(default)]
    pub request_id: Option<String>,
    /// Present on a delivery: send, then wait up to this long for this request's turn start.
    #[serde(default)]
    pub observe_ms: Option<u64>,
    #[serde(default)]
    pub expected_conversation_id: Option<String>,
    /// A supervisor's lease fence and its account; absent on a person's send.
    #[serde(default)]
    pub supervisor_fence: Option<u64>,
    #[serde(default)]
    pub supervisor_account: Option<String>,
    /// The bot whose lease issued the fence; absent = `default`.
    #[serde(
        default,
        deserialize_with = "ferryx_agent_control_proto::fence::deserialize_optional_supervisor_id"
    )]
    pub supervisor_id: Option<String>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AnswerBody {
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
    pub supervisor_id: Option<String>,
}

#[derive(serde::Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct StopBody {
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
    pub supervisor_id: Option<String>,
}

fn query_error(rejection: QueryRejection) -> Response {
    reference_chat_error(
        ScopeErrorCode::InvalidRequest,
        format!("the query is not readable: {rejection}"),
    )
}

pub async fn http_sessions(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = http_device_async(&state, &headers, false).await {
        return response;
    }
    control_finish(handle(&state, AgentControlOp::List).await)
}

pub async fn http_session(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    AxumPath(session_id): AxumPath<String>,
) -> Response {
    let device = match http_pane_reader(&state, &headers).await {
        Ok(device) => device,
        Err(response) => return response,
    };
    if let Err(response) = http_sees(&state, &device, [session_id.as_str()]).await {
        return response;
    }
    control_finish(handle(&state, AgentControlOp::Read { session_id }).await)
}

/// The `/api/v1/sessions` visibility rule for one read: a Mirror device never reads a
/// machine-only pane, and is told no such session exists, as the chat routes tell it.
async fn http_sees(
    state: &RemoteGatewayState,
    device: &DeviceInfo,
    session_ids: impl IntoIterator<Item = &str>,
) -> Result<(), Response> {
    for session_id in session_ids {
        crate::remote::server::reference_chat_ensure_visible(state, device, session_id)
            .await
            .map_err(|error| reference_chat_refusal(&error))?;
    }
    Ok(())
}

pub async fn http_events(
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
pub struct CloseRequestBody {
    request_id: String,
    age_ms: u64,
}

pub async fn http_close_request(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    // Closing refuses a later send, so it takes what sending takes.
    let device = match http_device_async(&state, &headers, true).await {
        Ok(device) => device,
        Err(response) => return response,
    };
    let Ok(body) = serde_json::from_slice::<CloseRequestBody>(&body) else {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "the close body is not readable",
        );
    };
    // A recorded message names its pane: a device that may not see it learns and closes nothing.
    for id in [
        body.request_id.clone(),
        format!("{}:prompt", body.request_id),
    ] {
        match turns::recorded_message(&state, &id).await {
            Ok(Some((session_id, _))) if !session_id.is_empty() => {
                if let Err(response) = http_sees(&state, &device, [session_id.as_str()]).await {
                    return response;
                }
            }
            Ok(_) => {}
            Err(error) => return reference_chat_refusal(&error),
        }
    }
    let result = handle(
        &state,
        AgentControlOp::CloseRequest {
            request_id: body.request_id,
            age_ms: body.age_ms,
        },
    )
    .await;
    control_finish(result)
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnResultQuery {
    pub request_id: String,
}

pub async fn http_turn_result(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    query: Result<Query<TurnResultQuery>, QueryRejection>,
) -> Response {
    let device = match http_pane_reader(&state, &headers).await {
        Ok(device) => device,
        Err(response) => return response,
    };
    let query = match query {
        Ok(Query(query)) => query,
        Err(rejection) => return query_error(rejection),
    };
    let result = handle(
        &state,
        AgentControlOp::TurnResult {
            request_id: query.request_id,
        },
    )
    .await;
    // A reply holds what the pane's agent wrote: only a device that may read the pane gets it.
    if let Ok(value) = &result {
        if let Some(session_id) = value.get("sessionId").and_then(serde_json::Value::as_str) {
            if let Err(response) = http_sees(&state, &device, [session_id]).await {
                return response;
            }
        }
    }
    control_finish(result)
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AckRequestBody {
    #[serde(default)]
    pub expected_episode: Option<String>,
}

pub async fn http_ack(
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

pub async fn http_wait(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    AxumPath(session_id): AxumPath<String>,
    query: Result<Query<WaitQuery>, QueryRejection>,
) -> Response {
    let device = match http_device_async(&state, &headers, false).await {
        Ok(device) => device,
        Err(response) => return response,
    };
    if let Err(response) = http_sees(&state, &device, [session_id.as_str()]).await {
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

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WaitMultiBody {
    session_ids: Vec<String>,
    mode: crate::agent_control::WaitMode,
    until: String,
    timeout_ms: u64,
}

pub async fn http_wait_multi(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: Result<Json<WaitMultiBody>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let device = match http_device_async(&state, &headers, false).await {
        Ok(device) => device,
        Err(response) => return response,
    };
    let Json(body) = match body {
        Ok(body) => body,
        Err(_) => {
            return reference_chat_error(
                ScopeErrorCode::InvalidRequest,
                "the wait-multi body is not readable",
            )
        }
    };
    if let Err(response) =
        http_sees(&state, &device, body.session_ids.iter().map(String::as_str)).await
    {
        return response;
    }
    control_finish(
        handle(
            &state,
            AgentControlOp::WaitMulti {
                session_ids: body.session_ids,
                mode: body.mode,
                until: body.until,
                timeout_ms: body.timeout_ms,
            },
        )
        .await,
    )
}

pub async fn http_send(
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
            expected_conversation_id: body.expected_conversation_id,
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
            expected_conversation_id: body.expected_conversation_id,
            receipt: false,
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
pub async fn http_team(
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
pub struct SpawnBody {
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
    /// Read only to refuse it by name: a remote caller cannot set one.
    #[serde(default)]
    profile: Option<ferryx_agent_control_proto::LaunchProfile>,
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
    pub supervisor_id: Option<String>,
}

/// `POST /api/v1/agent-control/spawn`: open an agent pane on this machine, optionally as the
/// child of one of its panes.
pub async fn http_spawn(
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
            profile: body.profile,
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

pub async fn http_answer(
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

pub async fn http_stop(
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
pub async fn forward_as(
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
    let owner_answer = crate::supervisor_bridge::supervisor_gateway_bridge()
        .forwarded_owner_answer_of(&host_id, &op);
    forward_with(state, host_id, op, actor, authorize, fence, owner_answer).await
}

/// The forward itself, with the owner answer to record already claimed (so it can be tested
/// against an autonomy service of its own instead of the process-wide one). The answer is
/// recorded only when the paired host accepted the op.
pub async fn forward_with(
    state: &Arc<RemoteGatewayState>,
    host_id: String,
    op: AgentControlOp,
    actor: &str,
    authorize: AsyncAuthorizer,
    fence: Option<ferryx_agent_control_proto::fence::SupervisorFence>,
    owner_answer: Option<crate::supervisor_bridge::PendingOwnerAnswerHandle>,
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
pub fn forward_scope_code(code: &str) -> ScopeErrorCode {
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
pub fn agent_target(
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
pub async fn http_session_ref_stop(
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

/// `POST /api/v1/supervisor/decisions/{sessionRef}/answer` body: the owner's tap on one option,
/// or the owner's own reply. `screenRevision` is the stale guard; the screen is re-read before
/// any key is typed.
#[derive(serde::Deserialize)]
#[serde(try_from = "DecisionAnswerWire")]
pub struct DecisionAnswerBody {
    pub prompt_id: String,
    pub screen_revision: String,
    /// Exactly one of the option the owner tapped and the text the owner wrote.
    pub option_index: Option<u32>,
    pub custom_text: Option<String>,
    pub request_id: Option<String>,
    pub supervisor_id: Option<String>,
}

/// Advertised by a gateway whose decision route takes `customText`; a phone offers a reply field
/// on a decision card only for an owner that advertises it.
pub const SUPERVISOR_DECISION_REPLY_CAPABILITY: &str = "supervisorDecisionReplyV1";

/// `DecisionAnswerBody` as it arrives. `customText` is newer: an older phone sends only
/// `optionIndex`, which reads as before.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct DecisionAnswerWire {
    prompt_id: String,
    screen_revision: String,
    #[serde(default)]
    option_index: Option<u32>,
    #[serde(default)]
    custom_text: Option<String>,
    #[serde(default)]
    request_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "ferryx_agent_control_proto::fence::deserialize_present_supervisor_id"
    )]
    supervisor_id: Option<String>,
}

impl TryFrom<DecisionAnswerWire> for DecisionAnswerBody {
    type Error = &'static str;

    fn try_from(wire: DecisionAnswerWire) -> Result<Self, Self::Error> {
        let custom_text = wire.custom_text.filter(|text| !text.trim().is_empty());
        if wire.option_index.is_some() == custom_text.is_some() {
            return Err(
                "a decision answer is exactly one of optionIndex and a non-empty customText",
            );
        }
        Ok(Self {
            prompt_id: wire.prompt_id,
            screen_revision: wire.screen_revision,
            option_index: wire.option_index,
            custom_text,
            request_id: wire.request_id,
            supervisor_id: wire.supervisor_id,
        })
    }
}

/// The agent-control answer an owner's decision becomes: exactly one option or the owner's own
/// text, through the same fenced answer path (stale-screen guard, no gate) a tap takes.
pub fn decision_answer_op(session_id: String, body: DecisionAnswerBody) -> AgentControlOp {
    AgentControlOp::Answer {
        session_id,
        prompt_id: body.prompt_id,
        screen_revision: body.screen_revision,
        answer: reference_types::ReferencePromptAnswer {
            option_index: body.option_index,
            custom_text: body.custom_text,
            ..Default::default()
        },
        request_id: body.request_id,
    }
}

pub async fn http_decision_answer(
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
                "the body must be {promptId, screenRevision} with optionIndex or customText",
            )
        }
    };
    let card = body
        .prompt_id
        .starts_with(ferryx_hub_proto::supervisor::recovery::CARD_PREFIX);
    if let Err(response) = crate::supervisor_bridge::supervisor_gateway_bridge()
        .check_hosted_bot_http(
            &state,
            query.get("supervisorId").cloned(),
            body.supervisor_id.clone(),
            card,
            crate::supervisor_bridge::AbsentBotMode::Hosted,
        )
        .await
    {
        return response;
    }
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
mod stop_press_tests {
    use super::stop_presses;

    #[test]
    fn maho_gets_a_second_escape_and_other_agents_one() {
        assert_eq!(stop_presses(Some("maho")), 2);
        assert_eq!(stop_presses(Some("omo")), 2);
        assert_eq!(stop_presses(Some("claude")), 1);
        assert_eq!(stop_presses(None), 1);
    }
}

#[cfg(test)]
mod conversation_guard_tests {
    use super::*;
    use ferryx_agent_control_proto::{
        CONVERSATION_IDENTITY_UNKNOWN_CODE, CONVERSATION_MISMATCH_CODE,
    };

    #[tokio::test]
    async fn conversation_guard_service_enforces_match_unknown_and_rotation_with_zero_bytes() {
        let state = Arc::new(RemoteGatewayState::new(
            Arc::new(crate::terminal::TerminalService::default()),
            crate::worktree::WorkspaceRegistry::new(),
        ));
        let session_id = "sess-guard-1";

        // 1. Unknown active conversation -> CONVERSATION_IDENTITY_UNKNOWN, 0 bytes typed.
        let err = enforce_conversation_guard(&state, session_id, Some("conv-A")).unwrap_err();
        assert_eq!(control_wire_code(&err), CONVERSATION_IDENTITY_UNKNOWN_CODE);
        assert_eq!(err.details["expected"], "conv-A");
        assert!(err.details["actual"].is_null());

        let wire = error_response(err);
        match wire {
            crate::daemon::protocol::DaemonResponse::Error {
                code,
                details: Some(details),
                ..
            } => {
                assert_eq!(code.as_deref(), Some(CONVERSATION_IDENTITY_UNKNOWN_CODE));
                assert_eq!(details["expected"], "conv-A");
                assert!(details["actual"].is_null());
            }
            other => panic!("unexpected daemon response: {other:?}"),
        }

        // 2. Omitting expected_conversation_id succeeds even when unknown (backward compatibility).
        assert!(enforce_conversation_guard(&state, session_id, None).is_ok());

        // 3. Matching conversation passes.
        state
            .agent_events
            .set_provider_session_id(session_id, Some("conv-A"));
        assert!(enforce_conversation_guard(&state, session_id, Some("conv-A")).is_ok());

        // 4. Rotation conv-A -> conv-B refuses Send/Deliver/ScheduledSend with CONVERSATION_MISMATCH.
        state
            .agent_events
            .set_provider_session_id(session_id, Some("conv-B"));

        for op in [
            AgentControlOp::Send {
                session_id: session_id.into(),
                text: "must-not-be-typed".into(),
                request_id: Some("req-send-1".into()),
                expected_conversation_id: Some("conv-A".into()),
                receipt: false,
            },
            AgentControlOp::Deliver {
                session_id: session_id.into(),
                text: "must-not-be-typed".into(),
                request_id: "req-deliver-1".into(),
                observe_ms: 0,
                expected_conversation_id: Some("conv-A".into()),
            },
            AgentControlOp::ScheduledSend(ferryx_agent_control_proto::ScheduledSendPayload {
                request_id: "req-sched-1".into(),
                session_id: session_id.into(),
                text: "must-not-be-typed".into(),
                mode: ferryx_agent_control_proto::SendMode::AfterTurn,
                expected_conversation_id: Some("conv-A".into()),
                receipt: false,
            }),
        ] {
            let err = dispatch(&state, op, "owner", None).await.unwrap_err();
            let resp = error_response(err);
            match resp {
                crate::daemon::protocol::DaemonResponse::Error {
                    code,
                    details: Some(details),
                    ..
                } => {
                    assert_eq!(code.as_deref(), Some(CONVERSATION_MISMATCH_CODE));
                    assert_eq!(details["expected"], "conv-A");
                    assert_eq!(details["actual"], "conv-B");
                }
                other => panic!("expected CONVERSATION_MISMATCH error, got {other:?}"),
            }
        }
    }
}

#[cfg(test)]
mod observe_and_detection_cache_tests {
    use super::*;
    use crate::remote::backend::{RemoteSessionBackend, RemoteSessionDetails};
    use crate::terminal::{SessionAttachment, TerminalOutputHub, TerminalSignal};
    use futures_util::future::BoxFuture;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingScreenBackend {
        sessions: Vec<String>,
        hub: Arc<TerminalOutputHub>,
        list_calls: AtomicUsize,
        describe_calls: AtomicUsize,
    }

    impl CountingScreenBackend {
        fn new(sessions: Vec<(String, String)>) -> Arc<Self> {
            let hub = Arc::new(TerminalOutputHub::default());
            let mut ids = Vec::with_capacity(sessions.len());
            for (id, screen) in sessions {
                hub.register_session(&id);
                hub.record_initial_size(&id, 120, 40);
                hub.publish(&id, screen.into_bytes());
                ids.push(id);
            }
            Arc::new(Self {
                sessions: ids,
                hub,
                list_calls: AtomicUsize::new(0),
                describe_calls: AtomicUsize::new(0),
            })
        }
    }

    impl RemoteSessionBackend for CountingScreenBackend {
        fn grid_hub(&self, _session_id: &str) -> Option<Arc<TerminalOutputHub>> {
            Some(Arc::clone(&self.hub))
        }

        fn list_sessions(&self) -> BoxFuture<'_, Vec<String>> {
            self.list_calls.fetch_add(1, Ordering::SeqCst);
            let sessions = self.sessions.clone();
            Box::pin(async move { sessions })
        }

        fn describe_session<'a>(
            &'a self,
            session_id: &'a str,
        ) -> BoxFuture<'a, Result<RemoteSessionDetails, String>> {
            self.describe_calls.fetch_add(1, Ordering::SeqCst);
            let exists = self.sessions.iter().any(|id| id == session_id);
            let id = session_id.to_string();
            Box::pin(async move {
                if !exists {
                    return Err("unknown session".into());
                }
                Ok(RemoteSessionDetails {
                    session_id: id,
                    workspace_id: None,
                    worktree_label: None,
                    worktree_path: None,
                    running: true,
                    cols: 120,
                    rows: 40,
                    hub_owned: true,
                })
            })
        }

        fn attach_with_sequence<'a>(
            &'a self,
            _session_id: &'a str,
            _after_sequence: Option<u64>,
        ) -> BoxFuture<'a, Result<SessionAttachment, String>> {
            Box::pin(async { Err("attach unsupported".into()) })
        }

        fn write_input<'a>(
            &'a self,
            _id: &'a str,
            _data: &'a [u8],
        ) -> BoxFuture<'a, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }

        fn resize<'a>(
            &'a self,
            _id: &'a str,
            _c: u16,
            _r: u16,
        ) -> BoxFuture<'a, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }

        fn signal<'a>(
            &'a self,
            _id: &'a str,
            _s: TerminalSignal,
        ) -> BoxFuture<'a, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
    }

    #[test]
    fn detect_screen_cached_matches_engine_and_invalidates_on_revision_or_title_change() {
        let working_text = "normal line\n";
        let working_title = "⠋ Claude Code";
        let idle_title = "Claude Code";
        let direct_working = crate::agent_detect::default_engine().detect(
            &crate::agent_detect::ScreenInput {
                rows: working_text.lines().map(str::to_string).collect(),
                title: working_title.to_string(),
            },
            None,
        );
        let direct_idle = crate::agent_detect::default_engine().detect(
            &crate::agent_detect::ScreenInput {
                rows: working_text.lines().map(str::to_string).collect(),
                title: idle_title.to_string(),
            },
            None,
        );
        assert_ne!(direct_working, direct_idle);

        // Cache miss then cache hit for (rev-1, working_title).
        assert_eq!(
            detect_screen_cached("v1-test-rev-0001", working_title, working_text),
            direct_working
        );
        assert_eq!(
            detect_screen_cached("v1-test-rev-0001", working_title, working_text),
            direct_working
        );

        // Title change with same revision invalidates cache.
        assert_eq!(
            detect_screen_cached("v1-test-rev-0001", idle_title, working_text),
            direct_idle
        );

        // Revision change with same title computes fresh detection.
        let other_text = "plain shell prompt $\n";
        let direct_other = crate::agent_detect::default_engine().detect(
            &crate::agent_detect::ScreenInput {
                rows: other_text.lines().map(str::to_string).collect(),
                title: String::new(),
            },
            None,
        );
        assert_eq!(
            detect_screen_cached("v1-test-rev-0002", "", other_text),
            direct_other
        );

        // Empty revision bypasses cache completely.
        assert_eq!(
            detect_screen_cached("", working_title, working_text),
            direct_working
        );
        assert_eq!(
            detect_screen_cached("", idle_title, working_text),
            direct_idle
        );
    }

    #[tokio::test]
    async fn observe_entry_and_list_sessions_skip_siblings_on_normal_screens_and_read_on_omo_form()
    {
        // 10 normal Claude Code panes (agent recognized by title, no OmO form on screen).
        let sessions: Vec<(String, String)> = (0..10)
            .map(|i| {
                (
                    format!("sess-normal-{i}"),
                    format!("\x1b]2;⠋ Claude Code\x07Normal terminal output for pane {i}\r\n"),
                )
            })
            .collect();
        let backend = CountingScreenBackend::new(sessions);
        let state = Arc::new(RemoteGatewayState::new_with_backend(
            Arc::clone(&backend) as Arc<dyn RemoteSessionBackend>,
            crate::worktree::WorkspaceRegistry::new(),
        ));
        let normal_home = tempfile::tempdir().unwrap();
        *state.agent_history_home.write() = Some(normal_home.path().to_path_buf());

        let listed = list_sessions(&state).await;
        assert_eq!(listed["sessions"].as_array().unwrap().len(), 10);
        // Only the single outer `list_sessions` call should happen — ZERO calls from
        // `reference_chat_siblings`!
        assert_eq!(
            backend.list_calls.load(Ordering::SeqCst),
            1,
            "normal non-form screens must never invoke reference_chat_siblings"
        );
        // Strictly O(N): 1 describe in `list_sessions` pre-scan (reused by `observe_entry`),
        // 1 in `ReferenceScreenCache::read_passive`, and 1 in `reference_chat_identity` for
        // `with_last_line` — ZERO O(N^2) sibling describes (would be 130+ without pre-scan).
        assert_eq!(
            backend.describe_calls.load(Ordering::SeqCst),
            30,
            "normal non-form screens must stay O(N) with 3 describe_session calls per pane"
        );

        // Now verify an OmO screen carrying an actual OmO form marker DOES take the OmO
        // prompt-session path (calling `reference_chat_siblings` -> `list_sessions`).
        let omo_form_screen = [
            "   Ask user · 30m",
            "     Step 1 ✓  → Mode    Submit",
            "   Pick a mode?",
            "  → 1. Fast",
            "  2. Safe",
            "  Type your own answer...",
            "  Submit (1/2 answered) — Enter advances",
            "  ↑↓ move  1-9 select  space select  enter next  tab next question  c comment  esc cancel",
            " ────────────────",
            " ~/dev/ferryx (main)",
            " omo 5.1.19 ·  · 12.3k tokens",
        ]
        .join("\r\n");
        let omo_backend =
            CountingScreenBackend::new(vec![("sess-omo-form".to_string(), omo_form_screen)]);
        let omo_state = Arc::new(RemoteGatewayState::new_with_backend(
            Arc::clone(&omo_backend) as Arc<dyn RemoteSessionBackend>,
            crate::worktree::WorkspaceRegistry::new(),
        ));
        let empty_home = tempfile::tempdir().unwrap();
        *omo_state.agent_history_home.write() = Some(empty_home.path().to_path_buf());
        let observed = observe(&omo_state, "sess-omo-form").await.unwrap();
        assert_eq!(
            omo_backend.list_calls.load(Ordering::SeqCst),
            1,
            "genuine OmO form screen must still resolve prompt session via reference_chat_siblings"
        );
        assert!(
            observed.pending.is_some(),
            "genuine OmO form screen must still detect the pending OmO prompt"
        );
    }

    #[tokio::test]
    #[ignore = "10WH benchmark"]
    async fn bench_10wh_list_sessions_50_panes() {
        let sessions: Vec<(String, String)> = (0..50)
            .map(|i| {
                let mut screen = String::from("\x1b]2;Claude Code\x07");
                for row in 0..40 {
                    screen.push_str(&format!(
                        "pane {i:02} row {row:02}: normal agent output without form markers\r\n"
                    ));
                }
                (format!("bench-pane-{i:02}"), screen)
            })
            .collect();
        let backend = CountingScreenBackend::new(sessions);
        let state = Arc::new(RemoteGatewayState::new_with_backend(
            Arc::clone(&backend) as Arc<dyn RemoteSessionBackend>,
            crate::worktree::WorkspaceRegistry::new(),
        ));

        // Warm one sweep, then time 10 full 50-pane sweeps.
        let _ = list_sessions(&state).await;
        backend.list_calls.store(0, Ordering::SeqCst);
        backend.describe_calls.store(0, Ordering::SeqCst);

        let start = std::time::Instant::now();
        for _ in 0..10 {
            let listed = list_sessions(&state).await;
            assert_eq!(listed["sessions"].as_array().unwrap().len(), 50);
        }
        let elapsed = start.elapsed();
        eprintln!(
            "10WH_BENCH list_sessions_50_panes_x10 elapsed_ms={:.3} per_sweep_ms={:.3} list_calls={} describe_calls={}",
            elapsed.as_secs_f64() * 1000.0,
            elapsed.as_secs_f64() * 100.0,
            backend.list_calls.load(Ordering::SeqCst),
            backend.describe_calls.load(Ordering::SeqCst),
        );
    }
}
