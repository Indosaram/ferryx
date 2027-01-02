//! The daemon side of `TurnResult`: every delivery records its request before typing, and the
//! record is settled from the pane's transcript, the agent's own turn reports, `Stop` and the
//! session's end. Matching rules live in `crate::agent_control::turn_result`.
//!
//! The store never gates a delivery: a record that cannot be written is logged and its request
//! answers `Unknown` with that reason.

use super::*;

use crate::agent_control::delivery::pane_ready;
use crate::agent_control::events::AgentReplay;
use crate::agent_control::send_queue::RECORD_UNAVAILABLE;
use crate::agent_control::turn_result::{
    exit_result, judge_turn, later_answers, locate_turn, stamp_of, typed_entry, work_entries,
    Closing, LocatedTurn, TurnAnchor, TurnEnd, TurnEvidence, TurnRecord, TurnResultStore,
    TurnStoreError, TurnVerdict, TypedTurn, WorkEntry, SLASH_COMMAND,
};
use crate::remote::reference_chat::turn_fault::{turn_end, turn_fault};
use ferryx_agent_control::delivery::{rederive_by_screen, Rederived, ScreenRead};
use ferryx_agent_control_proto::{
    CloseRequestAnswer, TurnResult, TurnResultEvent, TurnResultNotice,
    TURN_RESULT_AGENT_EXITED_CODE, TURN_RESULT_PROVIDER_ERROR_CODE,
    TURN_RESULT_QUOTA_EXCEEDED_CODE,
};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// The store file beside the team-machine store.
const TURN_RESULT_STATE_FILE: &str = "turn-results.v1.json";

/// Machine-events type of a settled turn result.
pub const TURN_RESULT_EVENT: &str = "turnResult";

/// Desktop event of a settled turn result.
pub const TURN_RESULT_DESKTOP_EVENT: &str = "turn_result";

/// The code of a queued first prompt that was never typed.
const PROMPT_NOT_DELIVERED: &str = "PROMPT_NOT_DELIVERED";

/// Why a message recorded by an earlier daemon run cannot be told apart from a later one.
const INTERRUPTED_BY_RESTART: &str = "the daemon restarted while the message was being delivered";

/// How many newest turn boundaries are read to find a message's turn.
const TRANSCRIPT_TURNS: usize = 64;

/// One daemon's turn records.
pub struct Tracker {
    store: Arc<parking_lot::Mutex<TurnResultStore>>,
    /// Requests whose record could not be written, and why.
    lost: parking_lot::Mutex<std::collections::HashMap<String, String>>,
    /// This run's sessions are restored: a pane that is not there is gone.
    restored: AtomicBool,
}

/// The submit deadline's clock, stopped while the record is written: a slow disk must not turn a
/// message into a timeout.
#[derive(Default)]
pub(super) struct SubmitClock {
    excluded_ms: AtomicU64,
}

impl SubmitClock {
    pub(super) async fn exclude<T>(&self, work: impl std::future::Future<Output = T>) -> T {
        let wall = reference_input::SystemReferenceClock;
        let began = wall.now_ms();
        let done = work.await;
        self.excluded_ms
            .fetch_add(wall.now_ms().saturating_sub(began), Ordering::SeqCst);
        done
    }
}

impl reference_input::ReferenceInputClock for SubmitClock {
    fn now_ms(&self) -> u64 {
        reference_input::SystemReferenceClock
            .now_ms()
            .saturating_sub(self.excluded_ms.load(Ordering::SeqCst))
    }

    fn sleep_ms(&self, ms: u64) -> futures_util::future::BoxFuture<'static, ()> {
        reference_input::SystemReferenceClock.sleep_ms(ms)
    }
}

type Trackers = parking_lot::Mutex<std::collections::HashMap<std::path::PathBuf, Arc<Tracker>>>;

fn trackers() -> &'static Trackers {
    static TRACKERS: std::sync::OnceLock<Trackers> = std::sync::OnceLock::new();
    TRACKERS.get_or_init(Default::default)
}

fn store_error(error: impl std::fmt::Display) -> ScopeError {
    reference_chat_scope(
        ScopeErrorCode::Unsupported,
        format!("the turn result store is unavailable: {error}"),
    )
}

impl Tracker {
    async fn with<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut TurnResultStore) -> Result<T, TurnStoreError> + Send + 'static,
    ) -> Result<T, TurnStoreError> {
        let store = Arc::clone(&self.store);
        ferryx_foundation::blocking::run_blocking(move || {
            Ok::<_, ferryx_foundation::ipc_error::IpcError>(work(&mut store.lock()))
        })
        .await
        .map_err(|error| TurnStoreError::Io(std::io::Error::other(error.to_string())))?
    }

    /// Reads wait for a write in progress, so they run off the reactor too.
    async fn read<T: Send + 'static>(
        &self,
        work: impl FnOnce(&TurnResultStore) -> T + Send + 'static,
    ) -> Result<T, TurnStoreError> {
        self.with(move |store| Ok(work(store))).await
    }

    fn lose(&self, request_id: &str, error: &TurnStoreError) {
        tracing::error!(%error, request_id, "a turn record was not written");
        self.lost
            .lock()
            .insert(request_id.to_string(), error.to_string());
    }
}

/// This daemon's tracker, opened on first use; `None` on a gateway with no machine store, which
/// owns no panes to report on.
async fn tracker(state: &Arc<RemoteGatewayState>) -> Result<Option<Arc<Tracker>>, ScopeError> {
    let Some(path) =
        team_machine_path(state).map(|path| path.with_file_name(TURN_RESULT_STATE_FILE))
    else {
        return Ok(None);
    };
    if let Some(tracker) = trackers().lock().get(&path).cloned() {
        return Ok(Some(tracker));
    }
    let open_path = path.clone();
    let store = ferryx_foundation::blocking::run_blocking(move || {
        Ok::<_, ferryx_foundation::ipc_error::IpcError>(TurnResultStore::open(open_path))
    })
    .await
    .map_err(store_error)?
    .map_err(store_error)?;
    let tracker = Arc::new(Tracker {
        store: Arc::new(parking_lot::Mutex::new(store)),
        lost: Default::default(),
        restored: AtomicBool::new(false),
    });
    let mut trackers = trackers().lock();
    Ok(Some(Arc::clone(trackers.entry(path).or_insert(tracker))))
}

/// Called once this run's sessions are restored: watches the panes and settles what an earlier
/// run left, with no client asking.
pub async fn start(state: &Arc<RemoteGatewayState>) {
    let Some(tracker) = tracker_or_log(state).await else {
        return;
    };
    if tracker.restored.swap(true, Ordering::SeqCst) {
        return;
    }
    watch(state, Arc::clone(&tracker));
    sweep(state, &tracker).await;
}

/// The tracker for a delivery path, which goes on without one.
async fn tracker_or_log(state: &Arc<RemoteGatewayState>) -> Option<Arc<Tracker>> {
    tracker(state).await.unwrap_or_else(|error| {
        tracing::error!(message = %error.message, "turn results are not recorded");
        None
    })
}

/// Publishes what settled without being told and judges everything unsettled, with no client
/// asking.
async fn sweep(state: &Arc<RemoteGatewayState>, tracker: &Tracker) {
    match tracker.read(TurnResultStore::unpublished).await {
        Ok(records) => {
            for record in records {
                publish(state, tracker, record).await;
            }
        }
        Err(error) => tracing::error!(%error, "turn records were not read"),
    }
    evaluate_all(state, tracker, None, false).await;
}

async fn evaluate_all(
    state: &Arc<RemoteGatewayState>,
    tracker: &Tracker,
    session: Option<String>,
    removed: bool,
) {
    let sweeping = session.is_none();
    let records = match tracker
        .read(move |store| store.unsettled(session.as_deref()))
        .await
    {
        Ok(records) => records,
        Err(error) => {
            tracing::error!(%error, "turn records were not read");
            return;
        }
    };
    for record in records {
        if record.typed.is_none() && !removed && !sweeping {
            continue;
        }
        if let Err(error) = evaluate(state, tracker, record, removed).await {
            tracing::error!(code = ?error.code, message = %error.message, "a turn result was not settled");
        }
    }
}

/// Settles records on the pane's turn reports, transcript changes and session removals.
fn watch(state: &Arc<RemoteGatewayState>, tracker: Arc<Tracker>) {
    use tokio::sync::broadcast::error::RecvError;
    let mut readings = state.agent_events.subscribe();
    let mut removals = state.agent_events.subscribe_removals();
    let mut history = state.agent_events.subscribe_history();
    let mut interrupts = state.agent_events.subscribe_interrupts();
    let state = Arc::downgrade(state);
    ferryx_foundation::task::spawn(async move {
        loop {
            // Biased so a turn that ended just before its pane closed is settled as ended.
            let (session, removed) = tokio::select! {
                biased;
                reading = readings.recv() => match reading {
                    Ok(reading) => (Some(reading.session_id), false),
                    Err(RecvError::Lagged(_)) => (None, false),
                    Err(RecvError::Closed) => break,
                },
                frame = history.recv() => match frame {
                    Ok(frame) => match events::reference_history_frame_session(&frame) {
                        Some(session) => (Some(session), false),
                        None => continue,
                    },
                    Err(RecvError::Lagged(_)) => (None, false),
                    Err(RecvError::Closed) => break,
                },
                removal = removals.recv() => match removal {
                    Ok((session, _)) => (Some(session), true),
                    Err(RecvError::Lagged(_)) => (None, false),
                    Err(RecvError::Closed) => break,
                },
                interrupt = interrupts.recv() => match interrupt {
                    // A person's interrupt key stops the pane's turns as a `Stop` request does.
                    Ok(session) => {
                        let Some(state) = state.upgrade() else {
                            break;
                        };
                        stopped(&state, &session).await;
                        continue;
                    }
                    Err(RecvError::Lagged(_)) => (None, false),
                    Err(RecvError::Closed) => break,
                },
            };
            let Some(state) = state.upgrade() else {
                break;
            };
            evaluate_all(&state, &tracker, session, removed).await;
        }
    });
}

async fn publish(state: &RemoteGatewayState, tracker: &Tracker, record: TurnRecord) {
    let Some(result) = &record.settled else {
        return;
    };
    let notice = TurnResultNotice {
        request_id: record.request_id.clone(),
        session_id: record.session_id.clone(),
        status: result.status().to_string(),
    };
    let payload = match serde_json::to_value(&notice) {
        Ok(payload) => payload,
        Err(error) => {
            tracing::error!(%error, "a turn result event was not encoded");
            return;
        }
    };
    if let Some(services) = &state.machine_services {
        services.workspaces.machine_events.publish(
            TURN_RESULT_EVENT,
            None,
            Some(&record.session_id),
            payload.clone(),
        );
    }
    state.emit_desktop_event(TURN_RESULT_DESKTOP_EVENT, payload);
    let request_id = record.request_id;
    if let Err(error) = tracker
        .with(move |store| store.mark_published(&request_id))
        .await
    {
        tracing::error!(%error, "a published turn result was not marked; it is published again");
    }
}

async fn settle(
    state: &RemoteGatewayState,
    tracker: &Tracker,
    request_id: String,
    result: TurnResult,
) -> Result<TurnResult, ScopeError> {
    let (id, settled) = (request_id.clone(), result.clone());
    let written = tracker
        .with(move |store| {
            let fresh = store.settle(&id, settled)?;
            let held = store.get(&id).and_then(|held| held.settled.clone());
            Ok((held, fresh))
        })
        .await;
    match written {
        // Another caller may have settled it first; its outcome stands.
        Ok((held, fresh)) => {
            if let Some(record) = fresh {
                publish(state, tracker, record).await;
            }
            Ok(held.unwrap_or(result))
        }
        Err(error) => {
            tracker.lose(&request_id, &error);
            Err(store_error(error))
        }
    }
}

async fn session_gone(state: &Arc<RemoteGatewayState>, session_id: &str) -> bool {
    matches!(
        live(state, session_id).await,
        Err(error) if matches!(error.code, ScopeErrorCode::NotFound | ScopeErrorCode::TargetExpired)
    )
}

/// The conversation the pane's agent names now, and the transcript it named. Never a guess from
/// the pane's directory.
fn current_conversation(
    state: &RemoteGatewayState,
    session_id: &str,
) -> (Option<String>, Option<String>) {
    let provider = state
        .machine_services
        .as_ref()
        .and_then(|services| services.sessions.session_provider_session(session_id));
    let id = state
        .agent_events
        .provider_session_id(session_id)
        .or_else(|| provider.as_ref().map(|provider| provider.id.clone()));
    let path = provider
        .filter(|provider| Some(&provider.id) == id.as_ref())
        .and_then(|provider| provider.transcript_path)
        .map(|path| {
            std::path::PathBuf::from(path)
                .to_string_lossy()
                .into_owned()
        });
    (id, path)
}

/// What one read of a conversation's transcript showed.
#[derive(Default)]
struct Transcript {
    page: Option<reference_types::ReferenceHistoryPage>,
    end: Option<TurnEnd>,
    fault: Option<(&'static str, String)>,
    /// The records background work shows in, for an agent whose transcript has them.
    work: Option<Vec<WorkEntry>>,
    /// Why this pane's transcript cannot be read, and whether no later read can either.
    unreadable: Option<(String, bool)>,
}

/// The page, the end record and the failure of one read, so none of them can be newer than the
/// others.
fn snapshot(
    stream: &reference_history::ReferenceHistoryStream,
    identity: &reference_history::ReferenceHistoryIdentity,
    window_start: u64,
    bytes: &[u8],
) -> Transcript {
    let page = reference_history::reference_history_page_from_window(
        stream,
        identity,
        window_start,
        bytes,
        TRANSCRIPT_TURNS,
        None,
    )
    .map_err(|error| {
        tracing::warn!(code = ?error.code, message = %error.message, "a turn's transcript was not read");
    })
    .ok()
    .filter(|page| page.availability != reference_types::ReferenceHistoryAvailability::Scrollback);
    Transcript {
        page,
        end: turn_end(stream.kind, bytes),
        fault: turn_fault(stream.kind, bytes).map(|fault| fault_wire(fault.health)),
        work: work_entries(stream.kind, bytes),
        unreadable: None,
    }
}

/// The newest bytes of a transcript on this host, from the start of a line.
fn local_window(path: &std::path::Path) -> std::io::Result<(u64, Vec<u8>)> {
    let max = reference_history::REFERENCE_HISTORY_MAX_BYTES;
    let mut bytes = reference_history::read_reference_history_tail_file(path, max)?;
    if bytes.len() < max {
        return Ok((0, bytes));
    }
    let mut start = std::fs::metadata(path)?.len().saturating_sub(max as u64);
    if start > 0 {
        let torn = bytes
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(bytes.len(), |end| end + 1);
        bytes.drain(..torn);
        start += torn as u64;
    }
    Ok((start, bytes))
}

/// The one place a busy hold is re-derived from evidence (sps-fix3-queue: a reload's raw keys,
/// a reporter that stopped publishing and an answer to a question each held the next message
/// `AGENT_BUSY` for ever, one by one). The screen (an open question, approval, trust, login or
/// update screen) and a person's unsent draft are judged by the gate as before; this only
/// replaces the reading the pane never published.
pub(crate) async fn rederive_busy(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
    registry: Option<&str>,
) -> Rederived {
    use ferryx_agent_control::AgentControlState;
    let bus = &state.agent_events;
    if !ferryx_agent_control::delivery::busy_past_bound(bus, session_id) {
        return Rederived::Held;
    }
    let Some(reading) = bus.latest(session_id) else {
        return Rederived::Held;
    };
    let mark = bus.input_awaiting(session_id);
    // A prompt the bus still holds is closed only when the screen shows none.
    let prompt = reading.prompt_id.is_some() || reading.state == AgentControlState::Blocked;
    if prompt
        && !matches!(
            typing_gate::prompt_open(state, &control_target(state, session_id), registry).await,
            reference_input::ReferencePromptProbe::Clear
        )
    {
        return Rederived::Held;
    }
    let working = !prompt && reading.state != AgentControlState::Idle;
    // The process: an agent the daemon no longer sees in the pane is judged by the gate.
    if !matches!(
        typing_gate::verdict(state, session_id, registry),
        ferryx_agent_control::delivery::PaneVerdict::Agent { .. }
    ) {
        return Rederived::Held;
    }
    let transcript = match (registry, pane_conversation(state, session_id)) {
        (Some(registry), Some(conversation)) => {
            Some(read_transcript(state, session_id, registry, &conversation, None, true).await)
        }
        _ => None,
    }
    .filter(|transcript| transcript.unreadable.is_none() && transcript.page.is_some());
    match transcript {
        Some(transcript) => {
            let spawned_ms = state
                .machine_services
                .as_ref()
                .and_then(|services| services.sessions.session_created_at_unix_ms(session_id));
            if transcript_turn_open(&transcript, spawned_ms)
                || (transcript.end.is_none() && !pre_spawn_interrupted(&transcript, spawned_ms))
            {
                return Rederived::Held;
            }
        }
        // No transcript to read: the screen decides (delivery::rederive_by_screen).
        None => match rederive_by_screen(screen_read(state, session_id, registry).await) {
            Rederived::Ready => {}
            judged => {
                if judged == Rederived::Unreadable {
                    tracing::info!(
                        session_id,
                        "a busy hold was not re-derived: neither transcript nor screen can be read"
                    );
                }
                return judged;
            }
        },
    }
    if working {
        bus.note_turn_over(&reading);
    }
    if prompt {
        bus.close_prompt(session_id);
    }
    if let Some((mark, _)) = mark {
        bus.settle_input(session_id, mark);
    }
    tracing::info!(
        session_id,
        prompt,
        working,
        "a busy hold was re-derived from the pane's evidence: ready"
    );
    Rederived::Ready
}

/// What `session_id`'s screen reads now, by the screen classifier and the prompt probe.
async fn screen_read(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
    registry: Option<&str>,
) -> ScreenRead {
    let target = control_target(state, session_id);
    let snapshot = match reference_chat_snapshot_screen(state, &target).await {
        Ok(snapshot) if snapshot.is_answerable() => snapshot,
        _ => return ScreenRead::Unknown,
    };
    let activity = crate::agent_detect::default_engine()
        .detect(
            &crate::agent_detect::ScreenInput {
                rows: snapshot.text.lines().map(str::to_string).collect(),
                title: snapshot.title.clone(),
            },
            None,
        )
        .map(|found| found.state);
    match activity {
        Some(crate::agent_detect::AgentActivity::Idle) => {}
        Some(crate::agent_detect::AgentActivity::Blocked) => return ScreenRead::Prompt,
        Some(crate::agent_detect::AgentActivity::Working) => return ScreenRead::Busy,
        None => return ScreenRead::Unknown,
    }
    match typing_gate::prompt_open(state, &target, registry).await {
        reference_input::ReferencePromptProbe::Clear => ScreenRead::Idle,
        reference_input::ReferencePromptProbe::Blocked(_) => ScreenRead::Prompt,
        _ => ScreenRead::Unknown,
    }
}

/// The conversation the pane's agent writes: the bus's, else the daemon's record of it (a reload
/// of the agent's extension may leave the bus without one).
fn pane_conversation(state: &RemoteGatewayState, session_id: &str) -> Option<String> {
    state
        .agent_events
        .provider_session_id(session_id)
        .or_else(|| {
            state
                .machine_services
                .as_ref()
                .and_then(|services| services.sessions.session_provider_session(session_id))
                .map(|session| session.id)
        })
}

/// Whether the pane's agent transcript shows a turn open: its newest work record is not a final
/// text, its newest turn was not interrupted, and its newest typed message was not left behind by
/// an earlier process before this freshly spawned pane existed. An unreadable transcript, or one
/// without such records, says nothing (`false`).
pub(crate) async fn turn_open(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
    registry: Option<&str>,
) -> bool {
    let (Some(registry), Some(conversation)) = (registry, pane_conversation(state, session_id))
    else {
        return false;
    };
    let transcript = read_transcript(state, session_id, registry, &conversation, None, true).await;
    let spawned_ms = state
        .machine_services
        .as_ref()
        .and_then(|services| services.sessions.session_created_at_unix_ms(session_id));
    transcript_turn_open(&transcript, spawned_ms)
}

/// True when `transcript` has an open work record whose newest typed message predates this
/// freshly spawned pane (`spawned_ms`): a resumed pane after a crash or SIGKILL starts idle at
/// the prompt (`Interrupted · type to continue`) and will never close that dead predecessor's
/// entry on its own. Adopted panes carry `spawned_ms = None` (or a time older than the open turn)
/// and stay guarded.
fn pre_spawn_interrupted(transcript: &Transcript, spawned_ms: Option<u64>) -> bool {
    let Some(spawned_ms) = spawned_ms else {
        return false;
    };
    let last_typed_ms = transcript
        .work
        .as_deref()
        .into_iter()
        .flatten()
        .rev()
        .find_map(|entry| match entry {
            WorkEntry::Typed { started_at, .. } => stamp_of(started_at.as_deref()),
            _ => None,
        });
    last_typed_ms.is_some_and(|typed_ms| typed_ms < spawned_ms)
}

/// Pure check behind [`turn_open`]: whether `transcript` shows a live open turn for a pane
/// spawned at `spawned_ms` (`None` when adopted or unknown). A newest record that is a failure
/// ended its turn: the agent writes again only when it tries again.
fn transcript_turn_open(transcript: &Transcript, spawned_ms: Option<u64>) -> bool {
    if transcript.unreadable.is_some()
        || transcript.end == Some(TurnEnd::Interrupted)
        || transcript.fault.is_some()
        || work_settled(transcript.work.as_deref())
    {
        return false;
    }
    !pre_spawn_interrupted(transcript, spawned_ms)
}

/// Whether the newest record is a final text with nothing typed after it: the turn is over (work
/// it left in the background may go on; such an agent takes input). Agents whose transcript shows
/// no such records pass on their turn's end record alone.
fn work_settled(work: Option<&[WorkEntry]>) -> bool {
    work.is_none_or(|work| matches!(work.last(), Some(WorkEntry::Text { .. }) | None))
}

async fn read_transcript(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
    agent: &str,
    conversation_id: &str,
    path: Option<&str>,
    live: bool,
) -> Transcript {
    let mut identity = reference_history::ReferenceHistoryIdentity::new(
        control_target(state, session_id),
        agent.to_string(),
    )
    .with_agent_session_id(conversation_id.to_string());
    if let Some(path) = path {
        identity = identity.with_provider_transcript_path(path);
    }
    if reference_chat_session_is_remote(state, session_id).await {
        return match reference_chat_remote_history_bytes(state, &identity).await {
            Ok((stream, window_start, bytes)) => {
                snapshot_off_reactor(stream, identity, window_start, bytes).await
            }
            Err(reason) => {
                use reference_history::RemoteSshHistoryReadMode as Mode;
                let mode = reference_history::remote_ssh_history_read_mode(identity.native_kind());
                let never = matches!(mode, Mode::Unavailable | Mode::RequiresDaemonForwarding);
                Transcript {
                    unreadable: Some((format!("SSH pane: {reason}"), never)),
                    ..Transcript::default()
                }
            }
        };
    }
    let Some(stream) = local_history_stream(state, session_id, &identity, None).await else {
        return Transcript::default();
    };
    if live {
        // Watched before the read, so a write that lands after it raises a change.
        reference_chat_note_history_watch(state, &identity.target, &stream).await;
    }
    let Some(path) = stream.file_path().map(std::path::Path::to_path_buf) else {
        return Transcript::default();
    };
    let window = ferryx_foundation::blocking::run_blocking(move || {
        local_window(&path)
            .map_err(|error| ferryx_foundation::ipc_error::IpcError::internal(error.to_string()))
    })
    .await;
    match window {
        Ok((window_start, bytes)) => {
            snapshot_off_reactor(stream, identity, window_start, bytes).await
        }
        Err(error) => {
            tracing::warn!(%error, "an agent transcript was not read");
            Transcript::default()
        }
    }
}

async fn snapshot_off_reactor(
    stream: reference_history::ReferenceHistoryStream,
    identity: reference_history::ReferenceHistoryIdentity,
    window_start: u64,
    bytes: Vec<u8>,
) -> Transcript {
    ferryx_foundation::blocking::run_blocking(move || {
        Ok::<_, ferryx_foundation::ipc_error::IpcError>(snapshot(
            &stream,
            &identity,
            window_start,
            &bytes,
        ))
    })
    .await
    .unwrap_or_else(|error| {
        tracing::warn!(%error, "an agent transcript was not parsed");
        Transcript::default()
    })
}

/// The current result of `record`, settling and publishing it when it can no longer change.
async fn evaluate(
    state: &Arc<RemoteGatewayState>,
    tracker: &Tracker,
    record: TurnRecord,
    removed: bool,
) -> Result<TurnResult, ScopeError> {
    if let Some(result) = record.settled {
        return Ok(result);
    }
    let instance = state.agent_events.instance().to_string();
    let restarted = || TurnResult::Unknown {
        reason: Some(INTERRUPTED_BY_RESTART.to_string()),
    };
    // A spawn's prompt is recorded before its pane has an id.
    if record.session_id.is_empty() {
        return if record.recorded_by == instance {
            Ok(TurnResult::Running)
        } else {
            settle(state, tracker, record.request_id, restarted()).await
        };
    }
    // Before its sessions are restored this run cannot tell a gone pane from one not back yet.
    let gone = removed
        || ((tracker.restored.load(Ordering::SeqCst) || record.recorded_by == instance)
            && (state.agent_released(&record.session_id) == Some(true)
                || session_gone(state, &record.session_id).await));
    let Some(mut typed) = record.typed.clone() else {
        return queued(state, tracker, record, gone).await;
    };
    if !typed.confirmed {
        return if typed.instance == instance {
            Ok(TurnResult::Running)
        } else {
            settle(state, tracker, record.request_id, restarted()).await
        };
    }
    let cursor = if typed.instance == instance {
        typed.cursor
    } else {
        0
    };
    let readings = match state.agent_events.replay(cursor) {
        AgentReplay::Events { events, .. } => events,
        AgentReplay::Gap { snapshot, .. } => snapshot,
    };
    let edges_changed = typed.note_readings(&record.session_id, &instance, &readings);

    let (current, path) = current_conversation(state, &record.session_id);
    let path = typed.transcript_path.clone().or(path);
    let transcript = match typed.conversation_id.as_deref().or(current.as_deref()) {
        Some(conversation) => {
            read_transcript(
                state,
                &record.session_id,
                &record.agent,
                conversation,
                path.as_deref(),
                !gone,
            )
            .await
        }
        None => Transcript::default(),
    };
    let page = transcript
        .page
        .as_ref()
        .map(|page| (page.turns.as_slice(), page.has_more));
    // The first sight of the message's own turn binds it to that conversation.
    let binds = typed.conversation_id.is_none()
        && page.is_some_and(|(turns, has_more)| {
            matches!(
                locate_turn(&typed.anchor, &record.text, turns, has_more),
                LocatedTurn::Open { .. } | LocatedTurn::Answer { .. }
            )
        });
    if binds {
        typed.conversation_id = current.clone();
        typed.transcript_path = path;
    }
    if edges_changed || binds {
        let seen = typed.clone();
        let id = record.request_id.clone();
        if let Err(error) = tracker
            .with(move |store| {
                store.amend(&id, |held| {
                    held.started |= seen.started;
                    held.ended |= seen.ended;
                    held.conversation_id = held.conversation_id.take().or(seen.conversation_id);
                    held.transcript_path = held.transcript_path.take().or(seen.transcript_path);
                })
            })
            .await
        {
            tracing::error!(%error, "a turn's progress was not written");
        }
    }
    if let Some((reason, never)) = transcript.unreadable {
        let result = TurnResult::Unknown {
            reason: Some(reason),
        };
        return if gone || (never && typed.ended && !typed.busy) {
            settle(state, tracker, record.request_id, result).await
        } else {
            Ok(result)
        };
    }
    let latest = state.agent_events.latest(&record.session_id);
    // The transcript shows this message's turn over (its final answer, or the interrupt) while
    // the agent still reports working: only work it left in the background goes on (maho keeps
    // reporting working while a background shell or monitor runs). The turn settles now, and the
    // pane takes the next message ([`AgentEventBus::note_turn_over`]).
    let located =
        page.map(|(turns, has_more)| locate_turn(&typed.anchor, &record.text, turns, has_more));
    let over = match transcript.end {
        Some(TurnEnd::Completed) => matches!(located, Some(LocatedTurn::Answer { .. })),
        Some(TurnEnd::Interrupted) => {
            matches!(
                located,
                Some(LocatedTurn::Open { .. } | LocatedTurn::Answer { .. })
            )
        }
        _ => false,
    };
    if let Some(reading) = latest.as_ref().filter(|_| over && !gone) {
        state.agent_events.note_turn_over(reading);
    }
    let working = !gone
        && latest.as_ref().is_some_and(|reading| {
            matches!(
                reading.state,
                AgentControlState::Working | AgentControlState::Blocked
            ) && !state.agent_events.turn_over_covers(reading)
        });
    let evidence = TurnEvidence {
        page,
        conversation_id: current.as_deref(),
        end: transcript.end,
        fault: transcript
            .fault
            .as_ref()
            .map(|(code, message)| (*code, message.as_str())),
        // Codex has no failure hook: its failure record is what ends the turn.
        fault_is_final: !working || record.agent == "codex",
        working,
        slash_command: is_claude_slash_command(&record.agent, &record.text),
        agent_gone: gone,
        work: transcript.work.as_deref(),
        now_ms: u64::try_from(state.agent_events.lease_deadline(0)).unwrap_or_default(),
    };
    if typed_but_never_taken(state, &record, &typed, located.as_ref(), working, gone) {
        let result = TurnResult::Failed {
            code: TYPED_NOT_TAKEN.to_string(),
            message: TYPED_NOT_TAKEN_MESSAGE.to_string(),
        };
        return settle(state, tracker, record.request_id, result).await;
    }
    match judge_turn(&record.text, &typed, &evidence) {
        TurnVerdict::Settle(mut result) => {
            // Across a daemon restart, the predecessor's PTY died with the daemon rather than
            // exiting on its own: unless the transcript already proved completion/stop/fault, the
            // typed turn's side effects are uncertain (`INTERRUPTED_BY_RESTART`), not `AGENT_EXITED`.
            if typed.instance != instance
                && gone
                && matches!(&result, TurnResult::Failed { code, .. } if code == TURN_RESULT_AGENT_EXITED_CODE)
            {
                result = restarted();
            }
            if matches!(
                located,
                Some(LocatedTurn::Open { .. } | LocatedTurn::Answer { .. })
            ) && !matches!(result, TurnResult::Running)
                && (evidence.end.is_some() || matches!(result, TurnResult::Finished { .. }))
            {
                state
                    .agent_events
                    .note_input_answered(&record.session_id, &record.request_id);
            }
            settle(state, tracker, record.request_id, result).await
        }
        TurnVerdict::Pending(result) => Ok(result),
    }
}

/// A message whose bytes went out while nothing ran, into an agent that has been ready for
/// input for [`TYPED_NOT_TAKEN_BOUND`] since, with no turn of it in the transcript: the agent
/// never took it (sps-fix3-queue, nirvana-build: the row stayed `typed` and every later message
/// waited behind it). It is not typed again, so it can never run twice: the sender is told.
fn typed_but_never_taken(
    state: &Arc<RemoteGatewayState>,
    record: &TurnRecord,
    typed: &TypedTurn,
    located: Option<&LocatedTurn>,
    working: bool,
    gone: bool,
) -> bool {
    if gone || working || typed.busy || typed.started || !typed.confirmed {
        return false;
    }
    if located != Some(&LocatedTurn::NotWritten) {
        return false;
    }
    let Some(reading) = state.agent_events.latest(&record.session_id) else {
        return false;
    };
    if !ferryx_agent_control::delivery::reads_idle(&state.agent_events, &reading) {
        return false;
    }
    let bound = i64::try_from(TYPED_NOT_TAKEN_BOUND.as_millis()).unwrap_or(i64::MAX);
    let typed_at = i64::try_from(record.created_at_ms).unwrap_or(i64::MAX);
    let ready_since = reading.state_since_ms.unwrap_or(typed_at).max(typed_at);
    state
        .agent_events
        .lease_deadline(0)
        .saturating_sub(ready_since)
        >= bound
}

/// How long an agent may stay ready for input after a message was typed into it, with no turn
/// of that message in its transcript, before the message counts as never taken.
pub(crate) const TYPED_NOT_TAKEN_BOUND: std::time::Duration = std::time::Duration::from_secs(90);
pub(crate) const TYPED_NOT_TAKEN: &str = "TYPED_NOT_TAKEN";
const TYPED_NOT_TAKEN_MESSAGE: &str =
    "the message was typed into the pane, but the agent never started a turn for it; it did not run, so send it again";

/// `/name args`, which Claude runs itself; a path such as `/tmp/x` is an ordinary message.
fn is_claude_slash_command(agent: &str, text: &str) -> bool {
    use reference_types::ReferenceNativeHistoryKind as Kind;
    let Some(rest) = text.trim_start().strip_prefix('/') else {
        return false;
    };
    let name = rest.split_whitespace().next().unwrap_or_default();
    Kind::from_registry_id(agent) == Kind::Claude
        && !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-:".contains(c))
}

/// A record whose message is not typed yet: its send-queue row, or the run that holds it.
async fn queued(
    state: &Arc<RemoteGatewayState>,
    tracker: &Tracker,
    record: TurnRecord,
    gone: bool,
) -> Result<TurnResult, ScopeError> {
    use crate::agent_control::send_queue::SendStatus;
    let team = team_machine(state).await?;
    let queue = team.worker.store().clone();
    let request_id = record.request_id.clone();
    let row = team_blocking(move || queue.get(&request_id).map_err(queue_scope_error)).await?;
    let same_run = record.recorded_by == state.agent_events.instance();
    let result = match row.map(|row| row.status) {
        Some(SendStatus::Failed { code, message }) => TurnResult::Failed { code, message },
        Some(SendStatus::Cancelled) => TurnResult::Stopped,
        Some(SendStatus::Sent { .. }) => {
            // The typing step writes its record before the first byte and the row turns Sent
            // only after the last, so a record read before the row may predate its typing. Read
            // it again: a typed record is the typed path's to settle.
            let id = record.request_id.clone();
            let typed = tracker
                .read(move |store| store.get(&id).is_some_and(|held| held.typed.is_some()))
                .await
                .map_err(|error| {
                    reference_chat_scope(ScopeErrorCode::OperationOutcomeUnknown, error.to_string())
                })?;
            if typed {
                return Ok(TurnResult::Running);
            }
            // Sent with no record of the typing at all: the turn cannot be told apart.
            TurnResult::unknown()
        }
        Some(SendStatus::Unknown { .. }) => TurnResult::unknown(),
        _ if gone => exit_result(false, false),
        Some(SendStatus::Queued { .. } | SendStatus::Dispatching { .. }) => {
            return Ok(TurnResult::Running)
        }
        None if same_run => return Ok(TurnResult::Running),
        None => TurnResult::Unknown {
            reason: Some(INTERRUPTED_BY_RESTART.to_string()),
        },
    };
    settle(state, tracker, record.request_id, result).await
}

fn fault_wire(
    health: ferryx_hub_proto::supervisor::panel_contract::HealthKind,
) -> (&'static str, String) {
    use ferryx_hub_proto::supervisor::panel_contract::HealthKind;
    match health {
        HealthKind::Quota { .. } => (
            TURN_RESULT_QUOTA_EXCEEDED_CODE,
            "the provider's usage or rate limit was reached".to_string(),
        ),
        HealthKind::Failed { reason } => (TURN_RESULT_PROVIDER_ERROR_CODE, reason),
        HealthKind::UpstreamError { status } => (
            TURN_RESULT_PROVIDER_ERROR_CODE,
            match status {
                Some(status) => format!("the provider answered with status {status}"),
                None => "the provider could not be reached".to_string(),
            },
        ),
        other => (TURN_RESULT_PROVIDER_ERROR_CODE, format!("{other:?}")),
    }
}

/// The `CloseRequest` operation. Every answer but a written close or a held result is unknown.
pub(super) async fn close_request(
    state: &Arc<RemoteGatewayState>,
    request_id: String,
    age_ms: u64,
) -> Result<serde_json::Value, ScopeError> {
    if request_id.trim().is_empty() {
        return Err(reference_chat_scope(
            ScopeErrorCode::InvalidRequest,
            "requestId must not be empty",
        ));
    }
    let tracker = match tracker(state).await {
        Ok(Some(tracker)) => tracker,
        Ok(None) => {
            return Err(reference_chat_scope(
                ScopeErrorCode::Unsupported,
                "this daemon keeps no turn results",
            ))
        }
        Err(error) => return Err(error),
    };
    let lost = {
        let lost = tracker.lost.lock();
        lost.contains_key(&request_id) || lost.contains_key(&spawn_prompt_id(&request_id))
    };
    let now_ms = reference_input::SystemReferenceClock.now_ms();
    let id = request_id.clone();
    let closing = if lost {
        Closing::Unknown
    } else {
        tracker
            .with(move |store| store.close(&id, age_ms, now_ms))
            .await
            .map_err(store_error)?
    };
    let mut session_id = None;
    let answer = match closing {
        Closing::Closed => CloseRequestAnswer {
            closed: true,
            result: None,
        },
        Closing::Held(record) => {
            session_id = Some(record.session_id.clone());
            CloseRequestAnswer {
                closed: false,
                result: Some(evaluate(state, &tracker, *record, false).await?),
            }
        }
        Closing::Unknown => CloseRequestAnswer {
            closed: false,
            result: None,
        },
    };
    let mut reply = serde_json::to_value(answer).map_err(store_error)?;
    // Names the pane, so a remote reader is checked against it like a turn result's.
    if let Some(session_id) = session_id {
        reply["sessionId"] = serde_json::Value::String(session_id);
    }
    Ok(reply)
}

/// The `TurnResult` operation. A spawn's first prompt also answers to the spawn's request id.
pub(super) async fn query(
    state: &Arc<RemoteGatewayState>,
    request_id: String,
) -> Result<serde_json::Value, ScopeError> {
    if request_id.trim().is_empty() {
        return Err(reference_chat_scope(
            ScopeErrorCode::InvalidRequest,
            "requestId must not be empty",
        ));
    }
    let tracker = match tracker(state).await {
        Ok(Some(tracker)) => tracker,
        Ok(None) => {
            return Err(reference_chat_scope(
                ScopeErrorCode::Unsupported,
                "this daemon keeps no turn results",
            ))
        }
        Err(error) => {
            return serde_json::to_value(TurnResultEvent {
                request_id,
                session_id: None,
                result: TurnResult::Unknown {
                    reason: Some(error.message),
                },
            })
            .map_err(store_error)
        }
    };
    let prompt_id = spawn_prompt_id(&request_id);
    let lost = {
        let lost = tracker.lost.lock();
        lost.get(&request_id)
            .or_else(|| lost.get(&prompt_id))
            .cloned()
    };
    let id = request_id.clone();
    let record = tracker
        .read(move |store| store.get(&id).or_else(|| store.get(&prompt_id)).cloned())
        .await
        .map_err(store_error)?;
    let session_id = record.as_ref().map(|record| record.session_id.clone());
    let result = match (lost, record.clone()) {
        (Some(reason), _) => TurnResult::Unknown {
            reason: Some(reason),
        },
        (None, Some(record)) => evaluate(state, &tracker, record, false).await?,
        (None, None) => TurnResult::unknown(),
    };
    let later = match &record {
        Some(record) if !matches!(result, TurnResult::Running) => {
            later_in_conversation(state, &tracker, record).await
        }
        _ => Vec::new(),
    };
    let mut answer = serde_json::to_value(TurnResultEvent {
        request_id,
        session_id,
        result,
    })
    .map_err(store_error)?;
    if !later.is_empty() {
        answer["laterAnswers"] = serde_json::Value::Array(later);
    }
    Ok(answer)
}

/// The later answers ([`later_answers`]) of the conversation the settled message `record` went
/// to: what the agent said in turns it started itself, which no message's result carries. Each
/// is keyed by its conversation and transcript stamp, so whoever delivers it can do so once.
/// `outside` is true only when this daemon saw no input reach the pane between the record before
/// the text and the text: a turn someone typed into the pane himself, or one this run cannot
/// account for, is never posted beyond the owner's own app. Empty for an agent whose transcript
/// records no background notices.
async fn later_in_conversation(
    state: &Arc<RemoteGatewayState>,
    tracker: &Tracker,
    record: &TurnRecord,
) -> Vec<serde_json::Value> {
    let Some(typed) = record.typed.as_ref() else {
        return Vec::new();
    };
    let Some(conversation) = typed.conversation_id.clone() else {
        return Vec::new();
    };
    let transcript = read_transcript(
        state,
        &record.session_id,
        &record.agent,
        &conversation,
        typed.transcript_path.as_deref(),
        false,
    )
    .await;
    let (Some(work), Some(page)) = (transcript.work.as_deref(), transcript.page.as_ref()) else {
        return Vec::new();
    };
    let held = {
        let conversation = conversation.clone();
        match tracker
            .read(move |store| store.settled_in(&conversation))
            .await
        {
            Ok(held) => held,
            Err(error) => {
                tracing::error!(%error, "turn records were not read for later answers");
                return Vec::new();
            }
        }
    };
    let located: Vec<(usize, &TurnRecord)> = held
        .iter()
        .filter_map(|held| {
            let anchor = &held.typed.as_ref()?.anchor;
            let at_ms = match locate_turn(anchor, &held.text, &page.turns, page.has_more) {
                LocatedTurn::Open { at_ms } | LocatedTurn::Answer { at_ms, .. } => at_ms,
                LocatedTurn::NotWritten | LocatedTurn::Uncertain => return None,
            };
            Some((typed_entry(work, at_ms)?, held))
        })
        .collect();
    later_answers(work, &located)
        .into_iter()
        .map(|later| {
            let outside = later.after_ms.is_some_and(|after| {
                state.agent_events.input_between(
                    &record.session_id,
                    i64::try_from(after).unwrap_or(i64::MAX),
                    i64::try_from(later.at_ms).unwrap_or(i64::MAX),
                ) == Some(false)
            });
            serde_json::json!({
                "answerId": format!("{conversation}:{}", later.at_ms),
                "text": later.text,
                "atMs": later.at_ms,
                "requestId": later.request_id,
                "outside": outside,
            })
        })
        .collect()
}

pub(super) fn spawn_prompt_id(spawn_request_id: &str) -> String {
    format!("{spawn_request_id}:prompt")
}

/// A record just written, and what it replaced, to undo a message that was not typed.
pub(super) struct Recorded {
    tracker: Arc<Tracker>,
    request_id: String,
    previous: Option<TurnRecord>,
}

impl Recorded {
    /// Names the pane of a record written before its pane existed.
    pub(super) async fn attach(&self, session_id: &str) {
        let (id, session_id) = (self.request_id.clone(), session_id.to_string());
        if let Err(error) = self
            .tracker
            .with(move |store| store.attach(&id, &session_id))
            .await
        {
            self.tracker.lose(&self.request_id, &error);
        }
    }

    pub(super) async fn undo(self) {
        let Self {
            tracker,
            request_id,
            previous,
        } = self;
        let id = request_id.clone();
        if let Err(error) = tracker
            .with(move |store| store.restore(&id, previous))
            .await
        {
            tracker.lose(&request_id, &error);
        }
    }

    /// The bytes went out, or may have: the record now stands for a typed message.
    pub(super) async fn confirm(self, state: &Arc<RemoteGatewayState>) {
        let id = self.request_id.clone();
        if let Err(error) = self
            .tracker
            .with(move |store| store.amend(&id, |typed| typed.confirmed = true))
            .await
        {
            self.tracker.lose(&self.request_id, &error);
            return;
        }
        let state = Arc::clone(state);
        // The turn may already be over, with nothing left to announce it.
        ferryx_foundation::task::spawn(async move {
            let id = self.request_id.clone();
            match self
                .tracker
                .read(move |store| store.get(&id).cloned())
                .await
            {
                Ok(Some(record)) => {
                    if let Err(error) = evaluate(&state, &self.tracker, record, false).await {
                        tracing::error!(message = %error.message, "a turn result was not settled");
                    }
                }
                Ok(None) => {}
                Err(error) => tracing::error!(%error, "turn records were not read"),
            }
        });
    }
}

/// Writes `record`. A record that cannot be written is remembered as lost and the delivery goes
/// on; only a request id that names another message refuses it.
async fn insert(
    tracker: Arc<Tracker>,
    record: TurnRecord,
    needs_record: bool,
) -> Result<Option<Recorded>, ScopeError> {
    let request_id = record.request_id.clone();
    match tracker.with(move |store| store.record(record)).await {
        Ok(previous) => {
            tracker.lost.lock().remove(&request_id);
            Ok(Some(Recorded {
                tracker,
                request_id,
                previous,
            }))
        }
        Err(error @ TurnStoreError::RequestConflict) => Err(reference_chat_scope(
            ScopeErrorCode::RequestConflict,
            error.to_string(),
        )),
        Err(error @ TurnStoreError::Closed) => Err(reference_chat_scope(
            ScopeErrorCode::InvalidRequest,
            error.to_string(),
        )),
        // A delivery with a receipt is asked about later: unrecorded, it could be closed as
        // never received after it was typed.
        Err(error) if needs_record => Err(unrecordable(&error.to_string())),
        Err(error) => {
            tracker.lose(&request_id, &error);
            Ok(None)
        }
    }
}

/// The refusal of a delivery whose record cannot be written.
fn unrecordable(why: &str) -> ScopeError {
    let mut error = reference_chat_scope(
        ScopeErrorCode::ControlConflict,
        format!("nothing was typed: its record could not be written: {why}"),
    );
    error.details = serde_json::json!({ "refusalCode": RECORD_UNAVAILABLE });
    error
}

fn new_record(
    state: &RemoteGatewayState,
    request_id: &str,
    session_id: &str,
    text: &str,
) -> TurnRecord {
    TurnRecord {
        request_id: request_id.to_string(),
        session_id: session_id.to_string(),
        agent: String::new(),
        text: text.to_string(),
        recorded_by: state.agent_events.instance().to_string(),
        typed: None,
        settled: None,
        alias: None,
        published: false,
        created_at_ms: reference_input::SystemReferenceClock.now_ms(),
    }
}

/// The pane and text a request id was recorded for, if a record of it is kept: one request id
/// is one message, even after its queue row is gone.
pub(crate) async fn recorded_message(
    state: &Arc<RemoteGatewayState>,
    request_id: &str,
) -> Result<Option<(String, String)>, ScopeError> {
    let Some(tracker) = tracker_or_log(state).await else {
        return Ok(None);
    };
    let id = request_id.to_string();
    tracker
        .read(move |store| {
            store
                .get(&id)
                .map(|record| (record.session_id.clone(), record.text.clone()))
        })
        .await
        .map_err(store_error)
}

/// Records a message that will be typed later (a queued send, a spawn's first prompt, inbox
/// mail). `alias` is another request id that asks for this message.
pub(super) async fn record_queued(
    state: &Arc<RemoteGatewayState>,
    request_id: &str,
    session_id: &str,
    text: &str,
    alias: Option<&str>,
) -> Result<Option<Recorded>, ScopeError> {
    let Some(tracker) = tracker_or_log(state).await else {
        return Ok(None);
    };
    let mut record = new_record(state, request_id, session_id, text);
    record.alias = alias.map(str::to_string);
    insert(tracker, record, false).await
}

/// How long the transcript may take to read before a message is typed. A read that takes longer
/// leaves the message unanchored (its result is unknown), never late.
const ANCHOR_READ_BUDGET: std::time::Duration = std::time::Duration::from_millis(1_500);

/// Where the conversation stands before a message is typed into it. A pane that names no
/// conversation yet has none: its first message is the first one typed. A transcript that
/// cannot be read in time anchors nothing.
async fn read_anchor(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
    agent: Option<&str>,
    conversation: Option<&str>,
    path: Option<&str>,
) -> TurnAnchor {
    let Some(conversation) = conversation else {
        return TurnAnchor::Empty;
    };
    let Some(agent) = agent.filter(|agent| !agent.is_empty()) else {
        return TurnAnchor::Unread;
    };
    let read = read_transcript(state, session_id, agent, conversation, path, false);
    match tokio::time::timeout(ANCHOR_READ_BUDGET, read).await {
        Ok(Transcript {
            page: Some(page),
            unreadable: None,
            ..
        }) => TurnAnchor::of(&page.turns, page.has_more),
        Ok(_) => TurnAnchor::Unread,
        Err(_) => {
            tracing::warn!(
                session_id,
                "the transcript was not read in time; the turn is unanchored"
            );
            TurnAnchor::Unread
        }
    }
}

/// Records, under the pane's input step and before the first byte, what the pane held and where
/// its conversation stood (read within [`ANCHOR_READ_BUDGET`]).
pub(super) async fn record_typing(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
    agent: Option<&str>,
    request_id: &str,
    text: &str,
    needs_record: bool,
) -> Result<Option<Recorded>, ScopeError> {
    let tracker = match tracker(state).await {
        Ok(Some(tracker)) => tracker,
        // A daemon that keeps no records answers no `CloseRequest` with "never received".
        Ok(None) => return Ok(None),
        // Typed without a record it could later be closed as never received.
        Err(error) if needs_record => return Err(unrecordable(&error.message)),
        Err(error) => {
            tracing::error!(message = %error.message, "turn results are not recorded");
            return Ok(None);
        }
    };
    let bus = &state.agent_events;
    let cursor = bus.head();
    let (session, id, run) = (
        session_id.to_string(),
        request_id.to_string(),
        bus.instance().to_string(),
    );
    let unfinished = tracker
        .read(move |store| {
            store.unsettled(Some(&session)).iter().any(|other| {
                other.request_id != id
                    && other
                        .typed
                        .as_ref()
                        .is_some_and(|typed| typed.instance == run && !typed.ended)
            })
        })
        .await
        .unwrap_or(true);
    let busy = !pane_ready(bus, session_id)
        && (unfinished
            || matches!(
                bus.state_of(session_id),
                Some(AgentControlState::Working | AgentControlState::Blocked)
            ));
    let (conversation_id, transcript_path) = current_conversation(state, session_id);
    let anchor = read_anchor(
        state,
        session_id,
        agent,
        conversation_id.as_deref(),
        transcript_path.as_deref(),
    )
    .await;
    let mut record = new_record(state, request_id, session_id, text);
    record.agent = agent.unwrap_or_default().to_string();
    record.typed = Some(TypedTurn {
        instance: bus.instance().to_string(),
        cursor,
        anchor,
        confirmed: false,
        busy,
        conversation_id,
        transcript_path,
        started: false,
        ended: false,
        stopped: false,
    });
    insert(tracker, record, needs_record).await
}

/// `Stop` reached the pane: its typed, unsettled messages end as stopped once the pane stops
/// working. The keys are out, but an agent may go on (a command it moved to the background keeps
/// it working), so a turn is not called over while its pane still works; the next message is
/// typed only once it is. The keys are already out, so a store failure is only logged.
pub(super) async fn stopped(state: &Arc<RemoteGatewayState>, session_id: &str) {
    let Some(tracker) = tracker_or_log(state).await else {
        return;
    };
    let session = session_id.to_string();
    let records = match tracker
        .read(move |store| store.unsettled(Some(&session)))
        .await
    {
        Ok(records) => records,
        Err(error) => {
            tracing::error!(%error, "stopped turns were not read");
            return;
        }
    };
    for record in records {
        // A queued message is not stopped; a turn that already ended keeps its own outcome.
        let outcome = match record
            .typed
            .as_ref()
            .map(|typed| typed.ended && !typed.busy)
        {
            Some(true) => evaluate(state, &tracker, record, false).await,
            Some(false) => {
                let id = record.request_id.clone();
                let marked = tracker
                    .with(move |store| store.amend(&id, |held| held.stopped = true))
                    .await;
                match marked {
                    Ok(()) => {
                        let mut record = record;
                        if let Some(typed) = record.typed.as_mut() {
                            typed.stopped = true;
                        }
                        evaluate(state, &tracker, record, false).await
                    }
                    Err(error) => {
                        tracing::error!(%error, "a stop was not recorded; the turn is stopped now");
                        settle(state, &tracker, record.request_id, TurnResult::Stopped).await
                    }
                }
            }
            None => continue,
        };
        if let Err(error) = outcome {
            tracing::error!(message = %error.message, "a stopped turn was not settled");
        }
    }
}

/// A queued message that will never be typed.
pub(super) async fn not_delivered(
    state: &Arc<RemoteGatewayState>,
    request_id: &str,
    code: Option<&str>,
    message: &str,
) {
    let Some(tracker) = tracker_or_log(state).await else {
        return;
    };
    let id = request_id.to_string();
    let untyped = tracker
        .read(move |store| store.get(&id).is_some_and(|record| record.typed.is_none()))
        .await;
    match untyped {
        Ok(true) => {
            let result = TurnResult::Failed {
                code: code.unwrap_or(PROMPT_NOT_DELIVERED).to_string(),
                message: message.to_string(),
            };
            if let Err(error) = settle(state, &tracker, request_id.to_string(), result).await {
                tracing::error!(message = %error.message, "an undelivered message was not recorded");
            }
        }
        Ok(false) => {}
        Err(error) => tracing::error!(%error, "turn records were not read"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::{SessionAttachment, TerminalOutputHub};
    use ferryx_terminal_runtime::remote_backend::{RemoteSessionBackend, RemoteSessionDetails};
    use futures_util::future::BoxFuture;
    use serde_json::{json, Value};
    use std::io::Write as _;
    use std::path::{Path, PathBuf};

    const PANE: &str = "sess-turns";
    const CONVERSATION: &str = "7d0e3b52-9c2f-4f7a-9b4e-1c2d3e4f5a6b";
    const LATER: &str = "2099-01-01T00:00:00.000Z";
    const IDLE_CLAUDE: &str =
        include_str!("../../../ferryx-agent-detect/src/fixtures/screens/claude/idle.screen");

    /// A claude pane whose agent writes `reply` to its transcript when a message is submitted.
    struct StandIn {
        hub: TerminalOutputHub,
        transcript: PathBuf,
        reply: parking_lot::Mutex<Vec<Value>>,
    }

    impl StandIn {
        fn new(transcript: PathBuf, reply: Vec<Value>) -> Self {
            let hub = TerminalOutputHub::default();
            hub.register_session(PANE);
            hub.record_initial_size(PANE, 130, 60);
            hub.publish(
                PANE,
                IDLE_CLAUDE.trim_end().replace('\n', "\r\n").into_bytes(),
            )
            .expect("screen");
            Self {
                hub,
                transcript,
                reply: parking_lot::Mutex::new(reply),
            }
        }
    }

    impl RemoteSessionBackend for StandIn {
        fn list_sessions(&self) -> BoxFuture<'_, Vec<String>> {
            Box::pin(async { vec![PANE.to_string()] })
        }
        fn describe_session<'a>(
            &'a self,
            session_id: &'a str,
        ) -> BoxFuture<'a, Result<RemoteSessionDetails, String>> {
            Box::pin(async move {
                if session_id != PANE {
                    return Err("unknown session".to_string());
                }
                Ok(RemoteSessionDetails {
                    session_id: PANE.to_string(),
                    workspace_id: None,
                    worktree_label: None,
                    worktree_path: None,
                    running: true,
                    cols: 130,
                    rows: 60,
                    hub_owned: false,
                })
            })
        }
        fn attach_with_sequence<'a>(
            &'a self,
            session_id: &'a str,
            after_sequence: Option<u64>,
        ) -> BoxFuture<'a, Result<SessionAttachment, String>> {
            Box::pin(async move {
                self.hub
                    .subscribe_with_sequence(session_id, after_sequence)
                    .ok_or_else(|| "unknown session".to_string())
            })
        }
        fn write_input<'a>(
            &'a self,
            _session_id: &'a str,
            data: &'a [u8],
        ) -> BoxFuture<'a, Result<(), String>> {
            if data.contains(&b'\r') {
                append(&self.transcript, &std::mem::take(&mut *self.reply.lock()));
            }
            Box::pin(async { Ok(()) })
        }
        fn resize<'a>(
            &'a self,
            _session_id: &'a str,
            _cols: u16,
            _rows: u16,
        ) -> BoxFuture<'a, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
        fn signal<'a>(
            &'a self,
            _session_id: &'a str,
            _signal: TerminalSignal,
        ) -> BoxFuture<'a, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
    }

    fn append(path: &Path, rows: &[Value]) {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .expect("transcript");
        for row in rows {
            writeln!(file, "{row}").expect("row");
        }
    }

    fn user(text: &str) -> Value {
        json!({"type": "user", "uuid": "u1", "timestamp": LATER, "sessionId": CONVERSATION,
            "message": {"role": "user", "content": text}})
    }

    fn answer(text: &str) -> Value {
        json!({"type": "assistant", "uuid": "a1", "timestamp": LATER, "sessionId": CONVERSATION,
            "message": {"role": "assistant", "stop_reason": "end_turn",
                "content": [{"type": "text", "text": text}]}})
    }

    /// The pane's agent has started and reports itself idle, as a hooked agent does once it is
    /// up. This gateway cannot see the pane's process (no machine services), so only a reading
    /// decides; a screen-only idle reading of such a pane counts only once the screen has been
    /// quiet for `UNVERIFIED_BOOT_QUIET`, which a fake that sends at once never waits for.
    fn reports_idle(state: &RemoteGatewayState) {
        reports(state, AgentControlState::Idle);
    }

    fn reports(state: &RemoteGatewayState, reading: AgentControlState) {
        state
            .agent_events
            .publish(crate::agent_control::events::ObservationDraft {
                session_id: PANE.to_string(),
                state: reading,
                state_source: AgentStateSource::Provider,
                tier: AgentTier::Native,
                prompt_id: None,
                kind: None,
                screen_revision: None,
                workspace_id: None,
                outcome: None,
                interrupted: false,
                lease_expires_at_ms: None,
            });
    }

    struct Host {
        dir: tempfile::TempDir,
        state: Arc<RemoteGatewayState>,
    }

    impl Host {
        fn transcript(dir: &Path) -> PathBuf {
            let project = dir.join("home/.claude/projects/-w");
            std::fs::create_dir_all(&project).expect("project");
            project.join(format!("{CONVERSATION}.jsonl"))
        }

        fn new(reply: Vec<Value>) -> Self {
            Self::in_dir(tempfile::tempdir().expect("temp dir"), reply)
        }

        fn in_dir(dir: tempfile::TempDir, reply: Vec<Value>) -> Self {
            let transcript = Self::transcript(dir.path());
            append(&transcript, &[]);
            let mut state = RemoteGatewayState::new(
                Arc::new(crate::terminal::TerminalService::default()),
                crate::worktree::WorkspaceRegistry::new(),
            );
            state.session_backend = Arc::new(StandIn::new(transcript, reply));
            *state.agent_history_home.write() = Some(dir.path().join("home"));
            let state = Arc::new(state);
            use_team_machine_store_for_test(&state, dir.path().join(TEAM_MACHINE_STATE_FILE));
            state
                .agent_events
                .set_provider_session_id(PANE, Some(CONVERSATION));
            reports_idle(&state);
            Self { dir, state }
        }

        async fn run(&self, op: AgentControlOp) -> Value {
            dispatch(&self.state, op, "owner", None)
                .await
                .expect("dispatch")
        }

        async fn send(&self, request_id: &str) {
            self.run(AgentControlOp::Send {
                session_id: PANE.to_string(),
                text: "go".to_string(),
                request_id: Some(request_id.to_string()),
                expected_conversation_id: None,
                receipt: false,
            })
            .await;
        }

        async fn result(&self, request_id: &str) -> Value {
            self.run(AgentControlOp::TurnResult {
                request_id: request_id.to_string(),
            })
            .await["result"]
                .clone()
        }
    }

    async fn notice(events: &mut tokio::sync::broadcast::Receiver<String>) -> Value {
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            loop {
                let frame: Value =
                    serde_json::from_str(&events.recv().await.expect("event")).expect("json");
                if frame["event"] == TURN_RESULT_DESKTOP_EVENT {
                    return frame["payload"].clone();
                }
            }
        })
        .await
        .expect("a settled result is published")
    }

    /// sps-fix3-queue (nirvana-build): a message typed into a ready agent that never took it
    /// left its row `typed` for ever and every later message waited behind it. It now fails with
    /// a reason once the agent stayed ready for the bound, and is never typed again.
    #[tokio::test]
    async fn a_typed_message_the_agent_never_took_fails_after_the_bound() {
        let dir = tempfile::tempdir().expect("temp dir");
        let transcript = Host::transcript(dir.path());
        append(&transcript, &[]);
        let clock = Arc::new(std::sync::atomic::AtomicI64::new(
            i64::try_from(reference_input::SystemReferenceClock.now_ms()).expect("now"),
        ));
        let reader = Arc::clone(&clock);
        let mut state = RemoteGatewayState::new(
            Arc::new(crate::terminal::TerminalService::default()),
            crate::worktree::WorkspaceRegistry::new(),
        );
        state.agent_events = Arc::new(crate::agent_control::events::AgentEventBus::with_clock(
            256,
            Box::new(move || reader.load(std::sync::atomic::Ordering::SeqCst)),
        ));
        state.session_backend = Arc::new(StandIn::new(transcript, Vec::new()));
        *state.agent_history_home.write() = Some(dir.path().join("home"));
        let state = Arc::new(state);
        use_team_machine_store_for_test(&state, dir.path().join(TEAM_MACHINE_STATE_FILE));
        state
            .agent_events
            .set_provider_session_id(PANE, Some(CONVERSATION));
        reports_idle(&state);
        let host = Host { dir, state };
        host.send("r-lost").await;

        assert_eq!(host.result("r-lost").await["status"], "running");
        let bound = i64::try_from(TYPED_NOT_TAKEN_BOUND.as_millis()).expect("bound");
        clock.fetch_add(bound + 1_000, std::sync::atomic::Ordering::SeqCst);
        let result = host.result("r-lost").await;
        assert_eq!(result["status"], "failed", "{result}");
        assert_eq!(result["code"], TYPED_NOT_TAKEN);
    }

    #[tokio::test]
    async fn a_sent_message_finishes_and_the_event_carries_no_text() {
        let host = Host::new(vec![user("go"), answer("secret reply")]);
        let mut events = host.state.event_tx.subscribe();
        host.send("r-finished").await;

        let result = host.result("r-finished").await;

        assert_eq!(result["status"], "finished");
        assert_eq!(result["text"], "secret reply");
        assert_eq!(
            notice(&mut events).await,
            json!({"requestId": "r-finished", "sessionId": PANE, "status": "finished"})
        );
    }

    #[tokio::test]
    async fn a_provider_error_fails_the_message() {
        let error = json!({"type": "assistant", "uuid": "a1", "timestamp": LATER,
            "isApiErrorMessage": true, "error": "rate_limit", "apiErrorStatus": 429,
            "message": {"role": "assistant",
                "content": [{"type": "text", "text": "limit reached"}]}});
        let host = Host::new(vec![user("go"), error]);
        host.send("r-failed").await;

        let result = host.result("r-failed").await;

        assert_eq!(result["status"], "failed");
        assert_eq!(result["code"], TURN_RESULT_QUOTA_EXCEEDED_CODE);
    }

    #[tokio::test]
    async fn a_person_s_interrupt_key_stops_the_message_and_other_keys_do_not() {
        let host = Host::new(vec![user("go")]);
        start(&host.state).await;
        let mut events = host.state.event_tx.subscribe();
        host.send("r-interrupted").await;
        // An arrow key starts with the Escape byte and interrupts nothing.
        super::super::note_raw_write(&host.state.agent_events, PANE, b"\x1b[A");
        super::super::note_raw_write(&host.state.agent_events, PANE, b"\x03");

        assert_eq!(
            notice(&mut events).await,
            json!({"requestId": "r-interrupted", "sessionId": PANE, "status": "stopped"})
        );
        assert_eq!(host.result("r-interrupted").await["status"], "stopped");
    }

    #[tokio::test]
    async fn stop_stops_the_message_and_a_foreign_turn_is_unknown() {
        let host = Host::new(vec![user("go")]);
        host.send("r-stopped").await;
        host.run(AgentControlOp::Stop {
            session_id: PANE.to_string(),
            request_id: Some("stop-1".to_string()),
        })
        .await;
        assert_eq!(host.result("r-stopped").await["status"], "stopped");

        let host = Host::new(vec![user("something else"), answer("not yours")]);
        host.send("r-unknown").await;
        let result = host.result("r-unknown").await;
        assert_eq!(result["status"], "unknown");
        assert!(result.get("text").is_none());
    }

    /// The live defect: Stop's keys went out, but the agent worked on (its `sleep` ran on in the
    /// background) and the daemon called the turn stopped at once, so the next message waited
    /// unseen behind it. A stopped turn now stays running while the pane works, and ends stopped
    /// (not with the late answer) once the pane stops.
    #[tokio::test]
    async fn a_stopped_turn_whose_agent_works_on_ends_only_when_its_pane_stops() {
        let host = Host::new(vec![user("go")]);
        host.send("r-works-on").await;
        reports(&host.state, AgentControlState::Working);
        host.run(AgentControlOp::Stop {
            session_id: PANE.to_string(),
            request_id: Some("stop-works-on".to_string()),
        })
        .await;
        assert_eq!(host.result("r-works-on").await["status"], "running");

        append(&Host::transcript(host.dir.path()), &[answer("NEVER")]);
        reports_idle(&host.state);
        let result = host.result("r-works-on").await;
        assert_eq!(result["status"], "stopped", "{result}");
        assert!(result.get("text").is_none());
    }

    #[tokio::test]
    async fn an_unwritable_store_does_not_block_the_send() {
        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::create_dir(dir.path().join(format!("{TURN_RESULT_STATE_FILE}.tmp")))
            .expect("blocker");
        let host = Host::in_dir(dir, vec![user("go"), answer("done")]);

        host.send("r-lost").await;

        let result = host.result("r-lost").await;
        assert_eq!(result["status"], "unknown");
        assert!(result["reason"].is_string());
    }

    async fn deliver(host: &Host, request_id: &str) -> Result<Value, ScopeError> {
        let op = AgentControlOp::Deliver {
            session_id: PANE.to_string(),
            text: "go".to_string(),
            request_id: request_id.to_string(),
            observe_ms: 1,
            expected_conversation_id: None,
        };
        dispatch(&host.state, op, "owner", None).await
    }

    /// Unrecorded, it could later be closed as never received after it was typed.
    #[tokio::test]
    async fn a_delivery_that_cannot_be_recorded_types_nothing() {
        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::create_dir(dir.path().join(format!("{TURN_RESULT_STATE_FILE}.tmp")))
            .expect("blocker");
        let host = Host::in_dir(dir, vec![user("go")]);

        let refused = deliver(&host, "r-unwritable").await.expect_err("refused");

        assert!(refused.message.contains("nothing was typed"), "{refused:?}");
        let transcript = std::fs::read_to_string(Host::transcript(host.dir.path())).expect("read");
        assert!(transcript.is_empty(), "{transcript}");
    }

    async fn send_with_receipt(host: &Host, request_id: &str) -> Result<Value, ScopeError> {
        let op = AgentControlOp::Send {
            session_id: PANE.to_string(),
            text: "go".to_string(),
            request_id: Some(request_id.to_string()),
            expected_conversation_id: None,
            receipt: true,
        };
        dispatch(&host.state, op, "owner", None).await
    }

    /// A hub's correction is typed into a busy pane and asked about like any other send.
    #[tokio::test]
    async fn a_send_with_a_receipt_that_cannot_be_recorded_types_nothing() {
        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::create_dir(dir.path().join(format!("{TURN_RESULT_STATE_FILE}.tmp")))
            .expect("blocker");
        let host = Host::in_dir(dir, vec![user("go")]);

        let refused = send_with_receipt(&host, "r-steer")
            .await
            .expect_err("refused");

        assert_eq!(refused.details["refusalCode"], "RECORD_UNAVAILABLE");
        let transcript = std::fs::read_to_string(Host::transcript(host.dir.path())).expect("read");
        assert!(transcript.is_empty(), "{transcript}");
    }

    /// A later open of the intact file would answer that the message was never received.
    #[tokio::test]
    async fn a_send_with_a_receipt_is_refused_while_the_store_cannot_be_opened() {
        let host = Host::new(vec![user("go")]);
        let dir = host.dir.path();
        // A file where the directory was: the store can be neither read nor moved aside,
        // whoever runs the test.
        let moved = dir.with_extension("moved");
        std::fs::rename(dir, &moved).expect("move");
        std::fs::write(dir, "").expect("blocker");

        let refused = send_with_receipt(&host, "r-unopened").await;

        std::fs::remove_file(dir).expect("unblock");
        std::fs::rename(&moved, dir).expect("restore");
        let refused = refused.expect_err("refused");
        assert_eq!(refused.details["refusalCode"], "RECORD_UNAVAILABLE");
        let transcript = std::fs::read_to_string(Host::transcript(dir)).expect("read");
        assert!(transcript.is_empty(), "{transcript}");
    }

    /// A hub's steer goes through the send queue, which types it without waiting for idle.
    #[tokio::test]
    async fn a_scheduled_send_with_a_receipt_that_cannot_be_recorded_types_nothing() {
        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::create_dir(dir.path().join(format!("{TURN_RESULT_STATE_FILE}.tmp")))
            .expect("blocker");
        let host = Host::in_dir(dir, vec![user("go")]);

        let sent = host
            .run(AgentControlOp::ScheduledSend(
                ferryx_agent_control_proto::ScheduledSendPayload {
                    request_id: "r-steer".to_string(),
                    session_id: PANE.to_string(),
                    text: "go".to_string(),
                    mode: ferryx_agent_control_proto::SendMode::Now,
                    expected_conversation_id: None,
                    receipt: true,
                },
            ))
            .await;

        assert_eq!(sent["delivery"]["state"], "failed", "{sent}");
        assert_eq!(sent["delivery"]["code"], "RECORD_UNAVAILABLE", "{sent}");
        let transcript = std::fs::read_to_string(Host::transcript(host.dir.path())).expect("read");
        assert!(transcript.is_empty(), "{transcript}");
    }

    #[tokio::test]
    async fn a_delivery_after_its_id_was_closed_types_nothing() {
        let host = Host::new(vec![user("go")]);
        // A new store knows nothing before it was opened; open it a minute and a margin back.
        std::fs::write(
            host.dir.path().join(TURN_RESULT_STATE_FILE),
            r#"{"records":[],"dropped_at_ms":0}"#,
        )
        .expect("store");

        let closed = host
            .run(AgentControlOp::CloseRequest {
                request_id: "r-closed".to_string(),
                age_ms: 1_000,
            })
            .await;
        let refused = deliver(&host, "r-closed").await.expect_err("refused");

        assert_eq!(closed, json!({"closed": true}));
        assert!(refused.message.contains("closed"), "{refused:?}");
        let transcript = std::fs::read_to_string(Host::transcript(host.dir.path())).expect("read");
        assert!(transcript.is_empty(), "{transcript}");
    }

    #[tokio::test]
    async fn a_scheduled_send_is_recorded_before_it_is_typed() {
        let host = Host::new(Vec::new());
        host.run(AgentControlOp::ScheduledSend(
            ferryx_agent_control_proto::ScheduledSendPayload {
                request_id: "r-later".to_string(),
                session_id: PANE.to_string(),
                text: "go".to_string(),
                mode: ferryx_agent_control_proto::SendMode::AfterTurn,
                expected_conversation_id: None,
                receipt: false,
            },
        ))
        .await;

        let tracker = tracker(&host.state)
            .await
            .expect("tracker")
            .expect("this gateway keeps records");
        let held = tracker
            .read(|store| store.get("r-later").map(|record| record.text.clone()))
            .await
            .expect("read");
        assert_eq!(held.as_deref(), Some("go"));
    }

    #[tokio::test]
    async fn a_restart_sweep_judges_a_gone_pane_from_its_transcript() {
        let dir = tempfile::tempdir().expect("temp dir");
        append(&Host::transcript(dir.path()), &[user("go"), answer("done")]);
        let mut store =
            TurnResultStore::open(dir.path().join(TURN_RESULT_STATE_FILE)).expect("store");
        for (id, confirmed) in [("typed", true), ("prepared", false)] {
            store
                .record(TurnRecord {
                    request_id: id.to_string(),
                    session_id: "closed-pane".to_string(),
                    agent: "claude".to_string(),
                    text: "go".to_string(),
                    recorded_by: "old-run".to_string(),
                    typed: Some(TypedTurn {
                        instance: "old-run".to_string(),
                        cursor: 0,
                        anchor: TurnAnchor::Empty,
                        confirmed,
                        busy: false,
                        conversation_id: Some(CONVERSATION.to_string()),
                        transcript_path: None,
                        started: false,
                        ended: false,
                        stopped: false,
                    }),
                    settled: None,
                    alias: None,
                    published: false,
                    created_at_ms: 1,
                })
                .expect("record");
        }
        drop(store);
        let host = Host::in_dir(dir, Vec::new());
        let mut events = host.state.event_tx.subscribe();

        // Opening on demand, as an early client would, judges nothing.
        tracker(&host.state).await.expect("tracker");
        assert!(events.try_recv().is_err());

        start(&host.state).await;

        let mut statuses = std::collections::BTreeMap::new();
        for _ in 0..2 {
            let event = notice(&mut events).await;
            statuses.insert(event["requestId"].to_string(), event["status"].to_string());
        }
        assert_eq!(statuses["\"typed\""], "\"finished\"");
        assert_eq!(statuses["\"prepared\""], "\"unknown\"");
    }

    #[tokio::test]
    async fn a_delivery_is_recorded_and_finishes() {
        let host = Host::new(vec![user("go"), answer("delivered")]);
        reports_idle(&host.state);

        host.run(AgentControlOp::Deliver {
            session_id: PANE.to_string(),
            text: "go".to_string(),
            request_id: "r-deliver".to_string(),
            observe_ms: 1,
            expected_conversation_id: None,
        })
        .await;

        assert_eq!(host.result("r-deliver").await["text"], "delivered");
    }

    #[tokio::test]
    async fn a_message_that_was_not_typed_leaves_no_record() {
        let host = Host::new(vec![user("go")]);
        let store = host.dir.path().join(TURN_RESULT_STATE_FILE);
        // Refuses the first byte: the last authorization comes after the record was written.
        let authorize: AsyncAuthorizer = Arc::new(move || -> Result<(), ScopeError> {
            if std::fs::read_to_string(&store).is_ok_and(|held| held.contains("r-undone")) {
                return Err(reference_chat_scope(
                    ScopeErrorCode::Unauthorized,
                    "revoked",
                ));
            }
            Ok(())
        });

        let sent = dispatch(
            &host.state,
            AgentControlOp::Send {
                session_id: PANE.to_string(),
                text: "go".to_string(),
                request_id: Some("r-undone".to_string()),
                expected_conversation_id: None,
                receipt: false,
            },
            "owner",
            Some(authorize),
        )
        .await;

        assert!(sent.is_err());
        let held = std::fs::read_to_string(host.dir.path().join(TURN_RESULT_STATE_FILE))
            .expect("the record was written first");
        assert!(!held.contains("r-undone"));
    }

    #[tokio::test]
    async fn end_and_answer_come_from_one_read() {
        let host = Host::new(Vec::new());
        let identity = reference_history::ReferenceHistoryIdentity::new(
            control_target(&host.state, PANE),
            "claude".to_string(),
        )
        .with_agent_session_id(CONVERSATION.to_string());
        let stream = reference_history::remote_reference_history_stream(&identity, "/t.jsonl");
        let rows = |values: &[Value]| {
            values
                .iter()
                .map(|value| format!("{value}\n"))
                .collect::<String>()
                .into_bytes()
        };
        let mut interim = answer("let me look");
        interim["message"]["stop_reason"] = json!("tool_use");
        let before = [user("earlier"), answer("done"), user("go"), interim];

        // Written mid-turn: the previous turn's completion is not this message's.
        let seen = snapshot(&stream, &identity, 0, &rows(&before));
        assert_eq!(seen.end, Some(TurnEnd::Open));

        let after = [&before[..], &[answer("the answer")]].concat();
        let seen = snapshot(&stream, &identity, 0, &rows(&after));
        assert_eq!(seen.end, Some(TurnEnd::Completed));
    }

    #[tokio::test]
    async fn a_claude_slash_command_is_unknown_with_a_reason() {
        let host = Host::new(Vec::new());
        host.run(AgentControlOp::Send {
            session_id: PANE.to_string(),
            text: "/compact".to_string(),
            request_id: Some("r-slash".to_string()),
            expected_conversation_id: None,
            receipt: false,
        })
        .await;

        let result = host.result("r-slash").await;

        assert_eq!(result["status"], "unknown");
        assert_eq!(result["reason"], SLASH_COMMAND);
        assert!(!is_claude_slash_command("claude", "/tmp/x is full"));
    }

    #[tokio::test]
    async fn the_route_refuses_a_caller_without_a_paired_device() {
        let host = Host::new(Vec::new());

        let response = http_turn_result(
            State(Arc::clone(&host.state)),
            HeaderMap::new(),
            Ok(Query(TurnResultQuery {
                request_id: "r".to_string(),
            })),
        )
        .await;

        assert!(response.status().is_client_error());
        drop(host.dir);
    }
}

#[cfg(test)]
mod rederive_tests {
    use super::*;

    fn text(text: &str) -> WorkEntry {
        WorkEntry::Text {
            text: text.into(),
            at: None,
        }
    }

    /// sps-fix3-queue, nirvana g1-r: after a reload typed by hand the transcript's newest record is
    /// the last answer, so no turn runs; a message typed after it, or a turn still writing, holds.
    #[test]
    fn a_turn_is_over_only_when_its_final_text_is_the_newest_record() {
        let typed = WorkEntry::Typed {
            started_at: None,
            text: "next".into(),
        };
        let started = WorkEntry::Started {
            tasks: vec!["bash_1".into()],
        };
        assert!(
            work_settled(None),
            "an agent without such records goes by its end record"
        );
        assert!(work_settled(Some(&[typed.clone(), text("G1E")])));
        assert!(
            work_settled(Some(&[
                typed.clone(),
                started.clone(),
                text("in the background")
            ])),
            "background work goes on after the turn: the agent takes input"
        );
        assert!(!work_settled(Some(&[text("G1E"), typed.clone()])));
        assert!(!work_settled(Some(&[typed, started])));
    }

    /// A provider error as the newest record leaves no final text; the next message waited behind it
    /// for ever. What the agent writes when it tries again holds as before.
    #[test]
    fn a_turn_whose_newest_record_is_a_failure_does_not_hold_the_pane() {
        let read = |rows: &[serde_json::Value]| {
            let bytes = rows
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n")
                .into_bytes();
            let kind = crate::remote::reference_chat::ReferenceNativeHistoryKind::Omo;
            Transcript {
                end: turn_end(kind, &bytes),
                fault: turn_fault(kind, &bytes).map(|fault| fault_wire(fault.health)),
                work: work_entries(kind, &bytes),
                ..Transcript::default()
            }
        };
        let row = |message: serde_json::Value| serde_json::json!({"type": "message", "timestamp": "2027-01-02T06:51:19.000Z", "message": message});
        let asked =
            row(serde_json::json!({"role": "user", "content": [{"type": "text", "text": "go"}]}));
        let failed = row(
            serde_json::json!({"role": "assistant", "stopReason": "error", "content": [],
            "errorMessage": "Provider stream start timed out after 30000ms"}),
        );
        let again =
            row(serde_json::json!({"role": "assistant", "stopReason": "toolUse", "content": []}));
        assert!(transcript_turn_open(&read(&[asked.clone()]), None));
        assert!(!transcript_turn_open(
            &read(&[asked.clone(), failed.clone()]),
            None
        ));
        assert!(transcript_turn_open(&read(&[asked, failed, again]), None));
    }

    #[test]
    fn interrupted_or_pre_spawn_transcript_turns_do_not_block_a_resumed_pane() {
        let open_typed = WorkEntry::Typed {
            started_at: Some("2026-12-30T04:13:46.730Z".into()),
            text: "is4-daemon".into(),
        };
        let open_ms = stamp_of(Some("2026-12-30T04:13:46.730Z")).unwrap();
        let transcript = Transcript {
            work: Some(vec![open_typed.clone()]),
            ..Transcript::default()
        };
        // Adopted pane (no spawn time) or same-generation pane spawned before the open turn stays guarded.
        assert!(transcript_turn_open(&transcript, None));
        assert!(transcript_turn_open(&transcript, Some(open_ms - 1_000)));
        // Freshly resumed pane spawned after the dead predecessor's open turn is not blocked.
        assert!(!transcript_turn_open(&transcript, Some(open_ms + 1_852)));
        // An explicitly interrupted turn is never treated as still open.
        let interrupted = Transcript {
            end: Some(TurnEnd::Interrupted),
            work: Some(vec![open_typed]),
            ..Transcript::default()
        };
        assert!(!transcript_turn_open(&interrupted, None));
    }
}
