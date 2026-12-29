//! Per-session agent observer.
//!
//! One task per live PTY wakes on output-hub output (debounced) and on agent-state
//! self-reports. It reads the visible screen from the session's daemon screen mirror
//! (`TerminalOutputHub::visible_screen_text`), which already tracks the pane's size, runs the
//! existing screen detectors outside the mirror's lock, and publishes a slim reading when the
//! reading changes. Output bytes are only a wake signal; the observer parses nothing itself.
//! Idle for a screen-only agent is a quiet-time timer, not a poll.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use parking_lot::Mutex;
use regex::Regex;
use tokio::sync::{broadcast, watch};

use crate::agent_control::events::{classify_screen, AgentEventBus, AgentObservation};
use crate::agent_control::{AgentControlState, AgentStateSource, ProviderReport};
use crate::daemon::agent_state::{AgentState, AgentStateHub};
use crate::terminal::screen_mirror::VisibleScreen;
use crate::terminal::TerminalService;

pub use ferryx_agent_control::observer_timing::{
    ObserverTiming, SESSION_HEARTBEAT_MS, SESSION_STALE_MS,
};

struct Slot {
    generation: u64,
    stop: watch::Sender<bool>,
}

type Slots = Arc<Mutex<HashMap<String, Slot>>>;

/// When one session's agent last reported its own state, and its terminal last printed anything
/// (epoch ms).
#[derive(Default)]
struct PaneTimes {
    reported_at: Option<i64>,
    output_at: Arc<AtomicI64>,
    /// When the newest turn the agent reported here began, and when it settled.
    turn: Option<(i64, Option<i64>)>,
}

/// The [`PaneTimes`] of each observed session. Kept apart from the bus, whose sequence also moves
/// for lease renewals and read marks and whose screen revision waits for output to pause.
struct ReportTimes {
    /// Where the readings go, and the clock the times are read from.
    bus: Arc<AgentEventBus>,
    panes: Mutex<HashMap<String, PaneTimes>>,
}

impl ReportTimes {
    fn now(&self) -> i64 {
        self.bus.lease_deadline(0)
    }

    /// The session's output time, for its observer to move. When it printed last before it was
    /// observed is not known, so it starts at now.
    fn output_clock(&self, session_id: &str) -> Arc<AtomicI64> {
        let mut panes = self.panes.lock();
        let pane = panes.entry(session_id.to_string()).or_default();
        pane.output_at.store(self.now(), Ordering::Relaxed);
        Arc::clone(&pane.output_at)
    }

    /// Keeps the time of an agent's own report. A process release or a manual reset ends the
    /// agent the times belonged to.
    fn note(&self, state: &AgentState) {
        use ferryx_core::protocol_kernels::AgentStateWord;
        let mut panes = self.panes.lock();
        if state.origin.is_provider_report() {
            let now = self.now();
            let pane = panes.entry(state.session_id.clone()).or_default();
            pane.reported_at = Some(now);
            match (AgentStateWord::parse(&state.state), pane.turn) {
                (Some(AgentStateWord::Idle), Some((began, None))) => {
                    pane.turn = Some((began, Some(now)));
                }
                (None | Some(AgentStateWord::Idle), _) | (_, Some((_, None))) => {}
                (Some(_), _) => pane.turn = Some((now, None)),
            }
        } else if state.origin.interrupts_turn() {
            if let Some(pane) = panes.get_mut(&state.session_id) {
                pane.reported_at = None;
                pane.turn = None;
            }
        }
    }

    /// The agent says the turn it ran here just failed. Its own `Stop` hook can make it continue
    /// after it reported idle, and a request that then fails reports no work first, so the turn
    /// that looked settled ends now.
    fn note_failed_turn(&self, session_id: &str) {
        let mut panes = self.panes.lock();
        let Some(pane) = panes.get_mut(session_id) else {
            return;
        };
        if let Some((_, settled)) = &mut pane.turn {
            *settled = Some(self.now());
        }
    }

    fn ran_turn_at(&self, session_id: &str, at: i64) -> bool {
        let panes = self.panes.lock();
        let turn = panes.get(session_id).and_then(|pane| pane.turn);
        turn.is_some_and(|(began, settled)| at >= began && settled.is_none_or(|end| at <= end))
    }
}

/// Whether the screen shows an agent's running turn.
pub fn screen_shows_turn(text: &str, title: &str) -> bool {
    crate::agent_detect::default_engine()
        .detect(
            &crate::agent_detect::ScreenInput {
                rows: text.lines().map(str::to_string).collect(),
                title: title.to_string(),
            },
            None,
        )
        .is_some_and(|found| found.state == crate::agent_detect::AgentActivity::Working)
}

pub type WorkspaceLookup = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Observes every daemon-owned PTY.
pub struct AgentObserverHub {
    terminals: Arc<TerminalService>,
    bus: Arc<AgentEventBus>,
    slots: Slots,
    reports: Arc<ReportTimes>,
    timing: ObserverTiming,
    sources: Mutex<Option<Arc<AgentStateHub>>>,
    workspace_of: Mutex<Option<WorkspaceLookup>>,
    generation: AtomicU64,
}

impl AgentObserverHub {
    pub fn new(terminals: Arc<TerminalService>, bus: Arc<AgentEventBus>) -> Self {
        Self::with_timing(terminals, bus, ObserverTiming::default())
    }

    pub fn with_timing(
        terminals: Arc<TerminalService>,
        bus: Arc<AgentEventBus>,
        timing: ObserverTiming,
    ) -> Self {
        Self {
            terminals,
            reports: Arc::new(ReportTimes {
                bus: Arc::clone(&bus),
                panes: Mutex::new(HashMap::new()),
            }),
            bus,
            slots: Arc::new(Mutex::new(HashMap::new())),
            timing,
            sources: Mutex::new(None),
            workspace_of: Mutex::new(None),
            generation: AtomicU64::new(1),
        }
    }

    pub fn bus(&self) -> Arc<AgentEventBus> {
        Arc::clone(&self.bus)
    }

    pub fn attach(
        &self,
        states: Arc<AgentStateHub>,
        events: Arc<crate::remote::machine_events::MachineEvents>,
    ) {
        *self.sources.lock() = Some(states);
        self.bus.attach_machine_events(events);
    }

    pub fn set_workspace_lookup(&self, lookup: WorkspaceLookup) {
        *self.workspace_of.lock() = Some(lookup);
    }

    pub fn watched(&self) -> usize {
        self.slots.lock().len()
    }

    /// Start observing `session_id` unless it is already observed. A watch costs no parser of
    /// its own, so every session is observed.
    pub fn watch(&self, session_id: &str) -> bool {
        let mut slots = self.slots.lock();
        if slots.contains_key(session_id) {
            return true;
        }
        let generation = self.generation.fetch_add(1, Ordering::Relaxed);
        let (stop, stop_rx) = watch::channel(false);
        slots.insert(session_id.to_string(), Slot { generation, stop });
        drop(slots);

        let session_id = session_id.to_string();
        // Weak: the observer reads the pane through the service's own output hub, so a strong
        // handle would keep that hub's sender (and with it the whole service and its runtimes)
        // alive for as long as the observer waits on it.
        let terminals = Arc::downgrade(&self.terminals);
        let sources = self.sources.lock().clone();
        let workspace_of = self.workspace_of.lock().clone();
        let timing = self.timing;
        let slots = Arc::clone(&self.slots);
        let reports = Arc::clone(&self.reports);
        ferryx_foundation::task::spawn(async move {
            observe_session(
                session_id.clone(),
                terminals,
                Arc::clone(&reports),
                sources,
                workspace_of,
                timing,
                stop_rx,
            )
            .await;
            let mut slots = slots.lock();
            if slots
                .get(&session_id)
                .is_some_and(|slot| slot.generation == generation)
            {
                slots.remove(&session_id);
                reports.panes.lock().remove(&session_id);
            }
        });
        true
    }

    pub fn unwatch(&self, session_id: &str) {
        if let Some(slot) = self.slots.lock().remove(session_id) {
            let _ = slot.stop.send(true);
            self.reports.panes.lock().remove(session_id);
        }
    }

    /// When the agent running in `session_id` last reported its own state, or `None` while it
    /// has reported nothing.
    pub fn last_report(&self, session_id: &str) -> Option<i64> {
        self.reports.panes.lock().get(session_id)?.reported_at
    }

    /// Keeps that the turn the agent of `session_id` ran here failed just now.
    pub fn turn_failed(&self, session_id: &str) {
        self.reports.note_failed_turn(session_id);
    }

    /// Whether `at` falls in the newest turn the agent of `session_id` reported here.
    pub fn ran_turn_at(&self, session_id: &str, at: i64) -> bool {
        self.reports.ran_turn_at(session_id, at)
    }

    /// When the terminal of `session_id` last printed anything, or `None` while no observer
    /// follows it.
    pub fn last_output(&self, session_id: &str) -> Option<i64> {
        let panes = self.reports.panes.lock();
        Some(panes.get(session_id)?.output_at.load(Ordering::Relaxed))
    }

    /// Observe every PTY the terminal service currently owns.
    pub fn watch_live(&self) {
        for session_id in self.terminals.list_sessions() {
            self.watch(&session_id);
        }
    }
}

fn provider_report(states: &AgentStateHub, session_id: &str) -> Option<ProviderReport> {
    let state = states.current(session_id)?;
    Some(ProviderReport {
        agent: state.agent,
        state: state.state,
        self_reported: state.origin.is_provider_report(),
        detail: state.detail,
        outcome: state.outcome,
    })
}

/// The session's mirrored screen, or `None` once the service or the session is gone.
fn read_screen(
    terminals: &std::sync::Weak<TerminalService>,
    session_id: &str,
) -> Option<VisibleScreen> {
    terminals
        .upgrade()?
        .output_hub()
        .visible_screen_text(session_id)
}

#[derive(Clone, Copy)]
struct PublishFlags {
    quiet_elapsed: bool,
    heartbeat: bool,
    interrupted: bool,
}

fn is_live(state: AgentControlState) -> bool {
    matches!(
        state,
        AgentControlState::Working | AgentControlState::Blocked
    )
}

/// Whether the session's reading on the bus is live (Working or Blocked), kept from the bus's
/// own publishes so a wake never copies the reading under the bus lock.
struct Liveness {
    live: bool,
    /// Sequence of the reading `live` came from; an older publish still queued is ignored.
    sequence: u64,
}

impl Liveness {
    /// The bus's reading as a publish attempt left it (`None` once the session was removed).
    fn settle(&mut self, reading: Option<AgentObservation>) {
        match reading {
            Some(reading) => self.heard(&reading),
            None => self.live = false,
        }
    }

    /// A reading the bus published for this session, whoever published it.
    fn heard(&mut self, reading: &AgentObservation) {
        if reading.sequence >= self.sequence {
            self.live = is_live(reading.state);
            self.sequence = reading.sequence;
        }
    }
}

/// Publishes the reading when it changed (or renews a live one on a heartbeat) and returns the
/// session's reading on the bus afterwards, which the observer keeps as its liveness.
fn publish_if_changed(
    bus: &AgentEventBus,
    session_id: &str,
    workspace_of: Option<&WorkspaceLookup>,
    provider: Option<&ProviderReport>,
    screen: &VisibleScreen,
    flags: PublishFlags,
) -> Option<AgentObservation> {
    let previous = bus.latest(session_id);
    // A heartbeat renews only a reading the bus still holds as live.
    if flags.heartbeat
        && !previous
            .as_ref()
            .is_some_and(|reading| is_live(reading.state))
    {
        return previous;
    }
    let permissions = bus.permissions(session_id);
    let mut draft = classify_screen(
        provider,
        screen.cols,
        screen.rows,
        &screen.text,
        &screen.title,
        flags.quiet_elapsed,
        &permissions,
    );
    // Lowest-priority fallback: OSC 0/2 title heuristics (absorbed from JS `agentTitle.ts`).
    // Never overrides provider reports or manifest-based screen detection.
    if provider.is_none() && draft.state_source != AgentStateSource::Provider {
        let should_fallback = draft.state == AgentControlState::Unknown
            || (flags.quiet_elapsed
                && draft.state == AgentControlState::Idle
                && draft.prompt_id.is_none()
                && crate::agent_detect::default_engine()
                    .detect(
                        &crate::agent_detect::ScreenInput {
                            rows: screen.text.lines().map(str::to_string).collect(),
                            title: screen.title.clone(),
                        },
                        None,
                    )
                    .is_none());
        if should_fallback {
            if let Some(title_state) = classify_title_fallback(&screen.title) {
                draft.state = title_state;
                draft.state_source = AgentStateSource::Screen;
                draft.tier = crate::agent_control::AgentTier::Screen;
            }
        }
    }
    let live = is_live(draft.state);
    let expires = live.then(|| bus.lease_deadline(SESSION_STALE_MS));
    draft.outcome = provider.and_then(|report| report.outcome);
    draft.interrupted = flags.interrupted;
    draft.lease_expires_at_ms = expires;
    // No idle timer writes: remove an old lease only on the edge leaving a live state.
    if live || bus.verified_lease(session_id).is_some() {
        bus.set_verified_lease(session_id, expires);
    }
    draft.session_id = session_id.to_string();
    // The observer sees every screen change, so it is what notices a card leave and come back:
    // an identical re-ask after an answer is a new occurrence id, and the push fires for it.
    draft.prompt_id = crate::remote::reference_chat::prompts::note_reference_prompt_occurrence(
        session_id,
        draft.prompt_id.as_deref(),
        draft.screen_revision.as_deref().unwrap_or_default(),
        crate::remote::reference_chat::prompts::ReferencePromptReader::ScreenOnly,
    );
    draft.workspace_id = workspace_of.and_then(|lookup| lookup(session_id));
    let changed = match &previous {
        Some(previous) => !previous.same_reading(&draft),
        None => true,
    };
    if changed || (flags.heartbeat && live) {
        return Some(bus.publish(draft));
    }
    previous
}

async fn observe_session(
    session_id: String,
    terminals: std::sync::Weak<TerminalService>,
    reports: Arc<ReportTimes>,
    sources: Option<Arc<AgentStateHub>>,
    workspace_of: Option<WorkspaceLookup>,
    timing: ObserverTiming,
    mut stop: watch::Receiver<bool>,
) {
    let bus = Arc::clone(&reports.bus);
    let Some(service) = terminals.upgrade() else {
        return;
    };
    // The output stream is only a wake signal: the history is dropped and every chunk's
    // bytes are ignored, since the hub's screen mirror has already parsed them.
    let Some((_history, mut output)) = service.output_hub().subscribe(&session_id) else {
        return;
    };
    drop(service);
    let output_at = reports.output_clock(&session_id);
    let mut agent_rx = sources
        .as_ref()
        .map(|states| states.subscribe(&session_id).receiver);
    let note_retained = || {
        let retained = sources
            .as_ref()
            .and_then(|states| states.current(&session_id));
        if let Some(state) = retained {
            reports.note(&state);
        }
    };
    note_retained();

    let mut dirty = true;
    let mut quiet_done = false;
    let mut debounce_at = tokio::time::Instant::now() + timing.debounce;
    let mut quiet_at = tokio::time::Instant::now() + timing.quiet;
    let mut heartbeat_at = tokio::time::Instant::now() + timing.heartbeat;
    // Subscribe before reading the state, so no publish falls between the two.
    let mut readings = Some(bus.subscribe());
    let mut liveness = Liveness {
        live: bus.state_of(&session_id).is_some_and(is_live),
        sequence: 0,
    };
    // One timer for whichever of the debounce, quiet and heartbeat deadlines is next.
    let timer = tokio::time::sleep_until(debounce_at);
    tokio::pin!(timer);

    'observe: loop {
        let live = liveness.live;
        if !live {
            heartbeat_at = tokio::time::Instant::now() + timing.heartbeat;
        }
        let next = [
            dirty.then_some(debounce_at),
            (!dirty && !quiet_done).then_some(quiet_at),
            live.then_some(heartbeat_at),
        ]
        .into_iter()
        .flatten()
        .min();
        if let Some(deadline) = next {
            if timer.deadline() != deadline {
                timer.as_mut().reset(deadline);
            }
        }
        let agent_wait = async {
            match agent_rx.as_mut() {
                Some(receiver) => receiver.recv().await,
                None => std::future::pending().await,
            }
        };
        let reading_wait = async {
            match readings.as_mut() {
                Some(receiver) => receiver.recv().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            changed = stop.changed() => {
                if changed.is_err() || *stop.borrow() {
                    break;
                }
            }
            reading = reading_wait => {
                match reading {
                    Ok(reading) if reading.session_id == session_id => liveness.heard(&reading),
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        liveness.live = bus.state_of(&session_id).is_some_and(is_live);
                    }
                    Err(broadcast::error::RecvError::Closed) => readings = None,
                }
                // A reading another writer made live is verified one heartbeat from now.
                if !live && liveness.live {
                    heartbeat_at = tokio::time::Instant::now() + timing.heartbeat;
                }
            }
            incoming = output.recv() => {
                match incoming {
                    // A lagged receiver missed only wake-ups; the mirror saw every byte.
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {
                        // Chunks already queued are the same wake-up.
                        loop {
                            match output.try_recv() {
                                Ok(_) | Err(broadcast::error::TryRecvError::Lagged(_)) => {}
                                Err(broadcast::error::TryRecvError::Empty) => break,
                                Err(broadcast::error::TryRecvError::Closed) => break 'observe,
                            }
                        }
                        output_at.store(reports.now(), Ordering::Relaxed);
                        dirty = true;
                        quiet_done = false;
                        debounce_at = tokio::time::Instant::now() + timing.debounce;
                        quiet_at = tokio::time::Instant::now() + timing.quiet;
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            update = agent_wait => {
                match update {
                    Ok(update) if update.state.session_id == session_id => {
                        reports.note(&update.state);
                        // A report of the agent's own after its transcript showed the turn over
                        // is the next turn (a background job woke it), even when it reads
                        // working again with no idle between.
                        if update.state.origin.is_provider_report() {
                            bus.end_turn_over(&session_id);
                        }
                        // Each report is an edge of its own, published now from the report
                        // itself. Sampling the retained state when the debounce fires instead
                        // would fold a turn whose Working and Idle both arrive within one
                        // debounce (a fast turn, or reports queued behind pane output) into a
                        // single Idle, and a delivery would never see that turn start.
                        let Some(screen) = read_screen(&terminals, &session_id) else { break };
                        let provider = ProviderReport {
                            agent: update.state.agent.clone(),
                            state: update.state.state.clone(),
                            self_reported: update.state.origin.is_provider_report(),
                            detail: update.state.detail.clone(),
                            outcome: update.state.outcome,
                        };
                        liveness.settle(publish_if_changed(
                            &bus,
                            &session_id,
                            workspace_of.as_ref(),
                            Some(&provider),
                            &screen,
                            PublishFlags {
                                quiet_elapsed: false,
                                heartbeat: false,
                                interrupted: update.state.origin.interrupts_turn(),
                            },
                        ));
                        quiet_done = false;
                    }
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        if let Some(states) = sources.as_ref() {
                            agent_rx = Some(states.subscribe(&session_id).receiver);
                        }
                        note_retained();
                        dirty = true;
                        debounce_at = tokio::time::Instant::now();
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        agent_rx = None;
                    }
                }
            }
            () = &mut timer, if next.is_some() => {
                // The deadlines in their old priority: the debounce, then quiet, then heartbeat.
                let now = tokio::time::Instant::now();
                let flags = if dirty && now >= debounce_at {
                    dirty = false;
                    PublishFlags { quiet_elapsed: false, heartbeat: false, interrupted: false }
                } else if !dirty && !quiet_done && now >= quiet_at {
                    quiet_done = true;
                    PublishFlags { quiet_elapsed: true, heartbeat: false, interrupted: false }
                } else {
                    // Verify the session still exists and classify its current screen before
                    // renewing. A missing cue can settle after quiet instead of living forever.
                    heartbeat_at = now + timing.heartbeat;
                    PublishFlags { quiet_elapsed: quiet_done, heartbeat: true, interrupted: false }
                };
                let Some(screen) = read_screen(&terminals, &session_id) else { break };
                if let Some(states) = sources.as_ref() {
                    let reports_a_turn = states.current(&session_id).is_some_and(|state| {
                        state.state == "working" && state.origin.is_provider_report()
                    });
                    if reports_a_turn && crate::agent_detect::screen_shows_interrupted_turn(&screen.text) {
                        states.release_manual(&session_id);
                    }
                }
                let provider = sources.as_ref().and_then(|states| provider_report(states, &session_id));
                let interrupted = sources.as_ref().and_then(|states| states.current(&session_id))
                    .is_some_and(|state| state.origin.interrupts_turn());
                liveness.settle(publish_if_changed(&bus, &session_id, workspace_of.as_ref(), provider.as_ref(), &screen, PublishFlags { interrupted, ..flags }));
            }
        }
    }
    bus.set_verified_lease(&session_id, None);
}

fn is_spinner_glyph(ch: char) -> bool {
    matches!(ch, '\u{2800}'..='\u{28FF}' | '✦' | '✳' | '⏲')
}

fn normalize_terminal_title(raw: &str) -> String {
    static ANSI_ESCAPE_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\x1b\[[0-9;]*[a-zA-Z]").expect("valid ansi regex"));
    let stripped = raw
        .strip_prefix("\x1b]0;")
        .or_else(|| raw.strip_prefix("\x1b]2;"))
        .unwrap_or(raw);
    let stripped = stripped.strip_suffix('\x07').unwrap_or(stripped);
    let no_ansi = ANSI_ESCAPE_RE.replace_all(stripped, "");
    no_ansi
        .chars()
        .filter(|&c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_string()
}

fn parse_omp_title(normalized: &str) -> Option<(Option<char>, &str)> {
    let rest = normalized.strip_prefix('π')?;
    if let Some(after_colon) = rest.strip_prefix(':') {
        return Some((None, after_colon.trim()));
    }
    let after_space = rest.strip_prefix(' ')?;
    let mut chars = after_space.chars();
    let marker = chars.next()?;
    let is_marker = matches!(
        marker,
        '>' | '!' | ':' | '○' | '◔' | '◑' | '◕' | '●' | '|' | '/' | '\\' | '-'
    ) || ('\u{2800}'..='\u{28FF}').contains(&marker);
    if !is_marker {
        return None;
    }
    let tail = chars.as_str();
    if tail.is_empty() {
        Some((Some(marker), ""))
    } else if let Some(label) = tail.strip_prefix(' ') {
        Some((Some(marker), label.trim()))
    } else {
        None
    }
}

fn known_agent_matchers_re() -> &'static Regex {
    static KNOWN_AGENT_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)(?:\b(?:agy|antigravity|maho|omo|gjc|claude code|claude|codex|opencode|omp|oh-my-pi|pi|aider|cursor|grok|devin|droid|hermes|kimi|goose|cline|codebuff|rovo|openclaw|copilot|crush|mimo)\b|\bOC \| |\bsenpi - | - grok$|⛬(?:\s+droid\b)?)",
        )
        .expect("valid known agent regex")
    });
    &KNOWN_AGENT_RE
}

fn status_segment(normalized: &str) -> &str {
    static AGENT_PREFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)^(?:agy|antigravity|maho|omo|gjc|claude code|claude|codex|opencode|OC|omp|oh-my-pi|senpi|pi|aider|cursor|grok|devin|droid|⛬(?:\s+droid)?|hermes|kimi|goose|cline|codebuff|rovo|openclaw|copilot|crush|mimo)\s*[:\-–—|]?\s*",
        )
        .expect("valid agent prefix regex")
    });
    let without_decor = normalized.trim_start_matches(|c: char| !c.is_alphanumeric());
    if let Some(m) = AGENT_PREFIX_RE.find(without_decor) {
        let rest = without_decor[m.end()..].trim();
        if !rest.is_empty() {
            return rest;
        }
    }
    without_decor.trim()
}

/// Lowest-priority OSC 0/2 title fallback heuristics absorbed from `agentTitle.ts`.
pub fn classify_title_fallback(raw_title: &str) -> Option<AgentControlState> {
    static WAITING_AT_END_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)\b(?:waiting|awaiting|needs? input|requires? input|permission|action required|approval|confirm(?:ation)?|user input)(?:\.{3}|[.!\u{2026}]|\s)*$",
        )
        .expect("valid waiting end regex")
    });
    static DONE_AT_END_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\b(?:done|completed?|finished|idle)(?:\.{3}|[.!\u{2026}]|\s)*$")
            .expect("valid done end regex")
    });
    static WAITING_AT_SEGMENT_START_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)^(?:waiting|awaiting|needs? input|requires? input|permission|action required|approval|confirm(?:ation)?|user input)(?:$|[^\w-])",
        )
        .expect("valid waiting start regex")
    });
    static DONE_AT_SEGMENT_START_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^(?:done|completed?|finished|idle)(?:$|[^\w-])")
            .expect("valid done start regex")
    });
    static DONE_GLYPH_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[◇*](?:\s|$)").expect("valid done glyph regex"));
    static ACTION_REQUIRED_LEAD_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^action required\b").expect("valid action required regex")
    });
    static WORKING_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\b(?:working|thinking|running|executing|processing)\b")
            .expect("valid working regex")
    });

    let normalized = normalize_terminal_title(raw_title);
    if normalized.is_empty() {
        return None;
    }

    if let Some((marker, _label)) = parse_omp_title(&normalized) {
        return match marker {
            Some('!') => Some(AgentControlState::Blocked),
            None | Some('>') => None,
            Some(_) => Some(AgentControlState::Working),
        };
    }

    let has_spinner = normalized.chars().any(is_spinner_glyph);
    let is_agent_title =
        has_spinner || normalized == "✳" || known_agent_matchers_re().is_match(&normalized);
    if !is_agent_title {
        return None;
    }

    let without_decor = normalized.trim_start_matches(|c: char| !c.is_alphanumeric());
    if normalized.contains('✋')
        || WAITING_AT_END_RE.is_match(&normalized)
        || ACTION_REQUIRED_LEAD_RE.is_match(without_decor)
    {
        return Some(AgentControlState::Blocked);
    }
    if DONE_AT_END_RE.is_match(&normalized) || DONE_GLYPH_RE.is_match(&normalized) {
        return Some(AgentControlState::Idle);
    }
    if !has_spinner {
        let segment = status_segment(&normalized);
        if WAITING_AT_SEGMENT_START_RE.is_match(segment) {
            return Some(AgentControlState::Blocked);
        }
        if DONE_AT_SEGMENT_START_RE.is_match(segment) {
            return Some(AgentControlState::Idle);
        }
    }
    if has_spinner || WORKING_RE.is_match(&normalized) {
        return Some(AgentControlState::Working);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    use crate::agent_control::{AgentControlState, AgentStateSource};
    use crate::daemon::protocol::AgentStateOrigin;

    fn timing() -> ObserverTiming {
        ObserverTiming {
            debounce: Duration::from_millis(20),
            quiet: Duration::from_millis(60),
            heartbeat: Duration::from_millis(100),
        }
    }

    #[test]
    fn osc_working_title_survives_a_quiet_classification_with_blank_rows() {
        let hub = mirrored(80, 24, "title-only");
        hub.publish("title-only", "\x1b]0;⠋ Claude Code\x07".as_bytes().to_vec());
        let screen = hub.visible_screen_text("title-only").unwrap();
        assert!(screen.text.is_empty());
        for quiet in [false, true] {
            let reading = classify_screen(
                None,
                screen.cols,
                screen.rows,
                &screen.text,
                &screen.title,
                quiet,
                &[],
            );
            assert_eq!(reading.state, AgentControlState::Working);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn two_heartbeat_ticks_renew_an_unchanged_working_session() {
        use std::sync::atomic::AtomicI64;
        let now = Arc::new(AtomicI64::new(1_000));
        let clock = Arc::clone(&now);
        let bus = Arc::new(AgentEventBus::with_clock(
            32,
            Box::new(move || clock.load(Ordering::SeqCst)),
        ));
        let terminals = Arc::new(TerminalService::default());
        let observers =
            AgentObserverHub::with_timing(Arc::clone(&terminals), Arc::clone(&bus), timing());
        let session = "heartbeat-working";
        terminals.output_hub().register_session(session);
        terminals
            .output_hub()
            .publish(session, "\x1b]2;⠋ Claude Code\x07".as_bytes().to_vec());
        let mut readings = bus.subscribe();
        observers.watch(session);
        let initial = next_reading(&mut readings, session, AgentControlState::Working).await;
        assert_eq!(bus.verified_lease(session), Some(1_000 + SESSION_STALE_MS));
        for tick in 1..=2 {
            now.store(1_000 + tick * 100, Ordering::SeqCst);
            let renewed = next_reading(&mut readings, session, AgentControlState::Working).await;
            assert!(renewed.sequence > initial.sequence);
            assert_eq!(renewed.screen_revision, initial.screen_revision);
            assert_eq!(renewed.state_since_ms, initial.state_since_ms);
            assert_eq!(
                bus.verified_lease(session),
                Some(1_000 + tick * 100 + SESSION_STALE_MS)
            );
        }
        observers.unwatch(session);
    }

    #[tokio::test(start_paused = true)]
    async fn quiet_after_four_seconds_preserves_working_until_the_cue_disappears() {
        let terminals = Arc::new(TerminalService::default());
        let bus = Arc::new(AgentEventBus::new(32));
        let observers = AgentObserverHub::with_timing(
            Arc::clone(&terminals),
            Arc::clone(&bus),
            ObserverTiming {
                quiet: Duration::from_secs(4),
                heartbeat: Duration::from_secs(4),
                ..ObserverTiming::default()
            },
        );
        let session = "quiet-working-title";
        terminals.output_hub().register_session(session);
        terminals
            .output_hub()
            .publish(session, "\x1b]2;⠋ Claude Code\x07".as_bytes().to_vec());
        let mut readings = bus.subscribe();
        observers.watch(session);
        next_reading(&mut readings, session, AgentControlState::Working).await;
        // The heartbeat is after the quiet deadline and unchanged Working is only
        // published by that arm. Await that event, not a guessed scheduling delay.
        next_reading(&mut readings, session, AgentControlState::Working).await;
        assert_eq!(
            bus.latest(session).unwrap().state,
            AgentControlState::Working
        );
        terminals
            .output_hub()
            .publish(session, b"\x1b]2;\x07$ ".to_vec());
        next_reading(&mut readings, session, AgentControlState::Idle).await;
        assert_eq!(bus.verified_lease(session), None);
        observers.unwatch(session);
    }

    fn hub() -> (
        Arc<TerminalService>,
        Arc<AgentEventBus>,
        Arc<AgentObserverHub>,
    ) {
        let terminals = Arc::new(TerminalService::default());
        let bus = Arc::new(AgentEventBus::new(32));
        let observers = Arc::new(AgentObserverHub::with_timing(
            Arc::clone(&terminals),
            Arc::clone(&bus),
            timing(),
        ));
        (terminals, bus, observers)
    }

    #[tokio::test(start_paused = true)]
    async fn output_then_quiet_time_ends_idle_and_a_repeat_is_not_republished() {
        let (terminals, bus, observers) = hub();
        let session = "observer-quiet";
        terminals.output_hub().register_session(session);
        terminals
            .output_hub()
            .publish(session, b"hello\r\n".to_vec());
        let mut readings = bus.subscribe();
        assert!(observers.watch(session));
        next_reading(&mut readings, session, AgentControlState::Idle).await;
        let sequence = bus.latest(session).unwrap().sequence;
        assert_eq!(
            bus.latest(session).unwrap().state_source,
            AgentStateSource::Screen
        );
        tokio::time::advance(Duration::from_secs(100)).await;
        assert_eq!(
            bus.latest(session).unwrap().sequence,
            sequence,
            "the same idle reading is not published again when the pane stays quiet"
        );
        assert_eq!(
            bus.verified_lease(session),
            None,
            "idle never writes a heartbeat lease"
        );
        observers.unwatch(session);
    }

    #[tokio::test]
    async fn a_provider_report_is_published_without_waiting_for_the_quiet_timer() {
        let (terminals, bus, observers) = hub();
        let states = Arc::new(AgentStateHub::default());
        let session = "observer-provider";
        terminals.output_hub().register_session(session);
        states.publish_canonical(AgentState {
            session_id: session.into(),
            state: "working".into(),
            agent: Some("omo".into()),
            provider_session: None,
            detail: None,
            origin: AgentStateOrigin::Agent,
            outcome: None,
            kind: None,
        });
        observers.attach(
            states,
            Arc::new(crate::remote::machine_events::MachineEvents::new(8)),
        );
        let mut readings = bus.subscribe();
        assert!(observers.watch(session));
        next_reading(&mut readings, session, AgentControlState::Working).await;
        let reading = bus.latest(session).unwrap();
        assert_eq!(reading.state_source, AgentStateSource::Provider);
        observers.unwatch(session);
    }

    /// A stopped turn sends no end-of-turn report: the screen that says so ends it.
    #[tokio::test]
    async fn a_turn_stopped_on_screen_ends_the_working_report() {
        let (terminals, bus, observers) = hub();
        let states = Arc::new(AgentStateHub::default());
        let session = "observer-stopped-turn";
        terminals.output_hub().register_session(session);
        states.publish_canonical(report(session, "working"));
        observers.attach(
            Arc::clone(&states),
            Arc::new(crate::remote::machine_events::MachineEvents::new(8)),
        );
        let mut readings = bus.subscribe();
        assert!(observers.watch(session));
        next_reading(&mut readings, session, AgentControlState::Working).await;
        let rule = "─".repeat(60);
        let screen = format!(
            "  ⎿  Interrupted · What should Antigravity CLI do instead?\r\n{rule}\r\n>\r\n{rule}\r\n? for shortcuts      Gemini Neon"
        );
        terminals.output_hub().publish(session, screen.into_bytes());
        next_reading(&mut readings, session, AgentControlState::Idle).await;
        assert_eq!(states.current(session).unwrap().state, "idle");
        observers.unwatch(session);
    }

    /// Output chunks are only wake-ups: the observer reads the bus once when it starts and once
    /// per classified reading, never per chunk.
    #[tokio::test(start_paused = true)]
    async fn ten_thousand_chunks_read_the_bus_only_per_reading() {
        let (terminals, bus, observers) = hub();
        let session = "observer-chunks";
        terminals.output_hub().register_session(session);
        let mut readings = bus.subscribe();
        assert!(observers.watch(session));
        // Let the observer subscribe to the output before the first chunk.
        tokio::task::yield_now().await;
        for index in 0..10_000 {
            terminals
                .output_hub()
                .publish(session, format!("chunk {index}\r\n").into_bytes());
            // Run the observer once per chunk, so every chunk is its own wake.
            tokio::task::yield_now().await;
        }
        let mut changes = 0u64;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let reading = readings.recv().await.expect("bus open");
                if reading.session_id == session {
                    changes += 1;
                    if reading.state == AgentControlState::Idle {
                        return;
                    }
                }
            }
        })
        .await
        .expect("the pane settled idle");
        tokio::time::advance(timing().heartbeat * 5).await;
        assert!(
            bus.reader_lock_count() <= changes + 1,
            "{} bus reads for {changes} readings",
            bus.reader_lock_count()
        );
        observers.unwatch(session);
    }

    /// A live screen reading that loses its working cue settles Idle only after the quiet
    /// window, and the heartbeat stops renewing it.
    #[tokio::test(start_paused = true)]
    async fn working_settles_idle_after_the_quiet_window_and_stops_renewing() {
        let (terminals, bus, observers) = hub();
        let session = "observer-working-to-idle";
        terminals.output_hub().register_session(session);
        terminals
            .output_hub()
            .publish(session, "\x1b]2;⠋ Claude Code\x07".as_bytes().to_vec());
        let mut readings = bus.subscribe();
        observers.watch(session);
        next_reading(&mut readings, session, AgentControlState::Working).await;
        assert!(bus.verified_lease(session).is_some());
        let cue_cleared = tokio::time::Instant::now();
        terminals
            .output_hub()
            .publish(session, b"\x1b]2;\x07compiled 3 crates\r\n".to_vec());
        let idle = next_reading(&mut readings, session, AgentControlState::Idle).await;
        assert!(
            cue_cleared.elapsed() >= timing().quiet,
            "idle after {:?}",
            cue_cleared.elapsed()
        );
        assert_eq!(bus.verified_lease(session), None);
        tokio::time::advance(timing().heartbeat * 5).await;
        assert_eq!(
            bus.latest(session).unwrap().sequence,
            idle.sequence,
            "an idle pane is not renewed"
        );
        observers.unwatch(session);
    }

    /// The observer's liveness follows its provider-report readings too: after Working then
    /// Idle reports, no heartbeat renews the session.
    #[tokio::test(start_paused = true)]
    async fn a_provider_idle_report_stops_the_heartbeat() {
        let (terminals, bus, observers) = hub();
        let states = Arc::new(AgentStateHub::default());
        let session = "observer-provider-idle";
        terminals.output_hub().register_session(session);
        observers.attach(
            Arc::clone(&states),
            Arc::new(crate::remote::machine_events::MachineEvents::new(8)),
        );
        let mut readings = bus.subscribe();
        assert!(observers.watch(session));
        states.publish_canonical(report(session, "working"));
        next_reading(&mut readings, session, AgentControlState::Working).await;
        // The heartbeat renews a live provider reading ...
        next_reading(&mut readings, session, AgentControlState::Working).await;
        states.publish_canonical(report(session, "idle"));
        let idle = next_reading(&mut readings, session, AgentControlState::Idle).await;
        // ... and stops once the report is idle.
        tokio::time::advance(timing().heartbeat * 5).await;
        assert_eq!(bus.latest(session).unwrap().sequence, idle.sequence);
        assert_eq!(bus.verified_lease(session), None);
        observers.unwatch(session);
    }

    /// A conversation reopened here ends in the failure of a turn another run made.
    #[test]
    fn a_time_belongs_to_a_turn_only_when_the_agent_ran_it_here() {
        let now = Arc::new(AtomicI64::new(1_000));
        let clock = Arc::clone(&now);
        let bus = AgentEventBus::with_clock(8, Box::new(move || clock.load(Ordering::SeqCst)));
        let times = ReportTimes {
            bus: Arc::new(bus),
            panes: Mutex::new(HashMap::new()),
        };
        let session = "observer-turn";
        let at = |ms: i64, state: &str| {
            now.store(ms, Ordering::SeqCst);
            times.note(&report(session, state));
        };
        at(1_000, "idle");
        times.note_failed_turn(session);
        assert!(!times.ran_turn_at(session, 900), "a start is no turn");
        assert!(!times.ran_turn_at(session, 1_000));
        at(2_000, "working");
        at(3_000, "blocked");
        at(4_000, "working");
        assert!(times.ran_turn_at(session, 2_500));
        at(5_000, "idle");
        at(6_000, "idle");
        assert!(times.ran_turn_at(session, 4_900));
        assert!(!times.ran_turn_at(session, 1_900));
        assert!(!times.ran_turn_at(session, 5_500), "another run made it");
        // Its own Stop hook made it continue, and the next request failed before any tool call.
        now.store(7_000, Ordering::SeqCst);
        times.note_failed_turn(session);
        times.note(&report(session, "idle"));
        assert!(times.ran_turn_at(session, 6_900));
        at(8_000, "idle");
        assert!(!times.ran_turn_at(session, 7_500));
        let mut released = report(session, "idle");
        released.origin = AgentStateOrigin::ProcessReleased;
        times.note(&released);
        assert!(!times.ran_turn_at(session, 4_900));
    }

    #[test]
    fn a_screen_shows_a_turn_only_while_one_runs() {
        macro_rules! screen {
            ($name:literal) => {
                include_str!(concat!(
                    "../../../../crates/ferryx-agent-detect/src/fixtures/screens/",
                    $name,
                    ".screen"
                ))
            };
        }
        assert!(screen_shows_turn(screen!("claude/local1-working"), ""));
        assert!(!screen_shows_turn(screen!("claude/after-turn-idle"), ""));
        assert!(screen_shows_turn("", "⠋ Claude Code"));
        assert!(!screen_shows_turn("", "✳ Claude Code"));
    }

    /// A heartbeat moves the bus sequence and leaves the report time; the agent's next report
    /// moves both.
    #[tokio::test(start_paused = true)]
    async fn only_the_agents_own_reports_move_its_report_time() {
        use std::sync::atomic::AtomicI64;
        let now = Arc::new(AtomicI64::new(1_000));
        let clock = Arc::clone(&now);
        let bus = Arc::new(AgentEventBus::with_clock(
            32,
            Box::new(move || clock.load(Ordering::SeqCst)),
        ));
        let terminals = Arc::new(TerminalService::default());
        let observers =
            AgentObserverHub::with_timing(Arc::clone(&terminals), Arc::clone(&bus), timing());
        let states = Arc::new(AgentStateHub::default());
        let session = "observer-report-time";
        terminals.output_hub().register_session(session);
        observers.attach(
            Arc::clone(&states),
            Arc::new(crate::remote::machine_events::MachineEvents::new(8)),
        );
        let mut readings = bus.subscribe();
        assert!(observers.watch(session));
        next_reading(&mut readings, session, AgentControlState::Idle).await;
        assert_eq!(observers.last_report(session), None);

        states.publish_canonical(report(session, "working"));
        let first = next_reading(&mut readings, session, AgentControlState::Working).await;
        assert_eq!(observers.last_report(session), Some(1_000));
        now.store(2_000, Ordering::SeqCst);
        let renewed = next_reading(&mut readings, session, AgentControlState::Working).await;
        assert!(renewed.sequence > first.sequence);
        assert_eq!(observers.last_report(session), Some(1_000));
        assert_eq!(observers.last_output(session), Some(1_000));

        // Output moves the output time at once: a spinner that never pauses counts.
        now.store(2_500, Ordering::SeqCst);
        terminals
            .output_hub()
            .publish(session, b"compiling\r\n".to_vec());
        next_reading(&mut readings, session, AgentControlState::Working).await;
        assert_eq!(observers.last_output(session), Some(2_500));
        assert_eq!(observers.last_report(session), Some(1_000));

        now.store(3_000, Ordering::SeqCst);
        states.publish_canonical(report(session, "idle"));
        next_reading(&mut readings, session, AgentControlState::Idle).await;
        assert_eq!(observers.last_report(session), Some(3_000));
        assert_eq!(observers.last_output(session), Some(2_500));
        observers.unwatch(session);
        assert_eq!(observers.last_report(session), None);
        assert_eq!(observers.last_output(session), None);
    }

    /// The observer's liveness follows every bus publish for its session, not only its own:
    /// a live reading another writer publishes is verified (here settled back to Idle) one
    /// heartbeat later, as when the observer read the bus on every wake.
    #[tokio::test(start_paused = true)]
    async fn a_live_reading_published_by_another_writer_is_verified_on_the_next_heartbeat() {
        let (terminals, bus, observers) = hub();
        let session = "observer-foreign-working";
        terminals.output_hub().register_session(session);
        terminals
            .output_hub()
            .publish(session, b"plain output\r\n".to_vec());
        let mut readings = bus.subscribe();
        assert!(observers.watch(session));
        next_reading(&mut readings, session, AgentControlState::Idle).await;
        let foreign = bus.publish(crate::agent_control::events::ObservationDraft {
            session_id: session.into(),
            state: AgentControlState::Working,
            state_source: ferryx_agent_control_proto::AgentStateSource::Screen,
            tier: ferryx_agent_control_proto::AgentTier::Screen,
            prompt_id: None,
            kind: None,
            screen_revision: Some("foreign-rev".into()),
            workspace_id: None,
            outcome: None,
            lease_expires_at_ms: None,
            interrupted: false,
        });
        let published = tokio::time::Instant::now();
        let settled = next_reading(&mut readings, session, AgentControlState::Idle).await;
        assert!(settled.sequence > foreign.sequence);
        let elapsed = published.elapsed();
        assert!(
            elapsed >= timing().heartbeat && elapsed < timing().heartbeat * 2,
            "verified after {elapsed:?}"
        );
        observers.unwatch(session);
    }

    fn report(session: &str, value: &str) -> AgentState {
        AgentState {
            session_id: session.into(),
            state: value.into(),
            agent: Some("omo".into()),
            provider_session: None,
            detail: None,
            origin: AgentStateOrigin::Agent,
            outcome: None,
            kind: None,
        }
    }

    /// Waits, subscribed before the caller's trigger, for the reading after `after` that
    /// matches `state`, under a bounded deadline.
    async fn next_reading(
        receiver: &mut broadcast::Receiver<crate::agent_control::events::AgentObservation>,
        session: &str,
        state: AgentControlState,
    ) -> crate::agent_control::events::AgentObservation {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let reading = receiver.recv().await.expect("bus open");
                if reading.session_id == session && reading.state == state {
                    return reading;
                }
            }
        })
        .await
        .expect("the reading was published")
    }

    /// A corrective (second) turn on a pane that already ran one: the agent reports Working and
    /// Idle back to back, well inside one debounce. Each report is an edge, so the bus logs the
    /// Working start between the two Idles, where a delivery's cursor finds it.
    #[tokio::test]
    async fn a_second_turn_faster_than_the_debounce_still_logs_its_start() {
        let terminals = Arc::new(TerminalService::default());
        let bus = Arc::new(AgentEventBus::new(32));
        // A debounce far longer than the turn: sampling at the debounce would see only Idle.
        let observers = Arc::new(AgentObserverHub::with_timing(
            Arc::clone(&terminals),
            Arc::clone(&bus),
            ObserverTiming {
                debounce: Duration::from_millis(500),
                quiet: Duration::from_secs(5),
                heartbeat: Duration::from_millis(SESSION_HEARTBEAT_MS as u64),
            },
        ));
        let states = Arc::new(AgentStateHub::default());
        let session = "observer-fast-second-turn";
        terminals.output_hub().register_session(session);
        observers.attach(
            Arc::clone(&states),
            Arc::new(crate::remote::machine_events::MachineEvents::new(8)),
        );
        let mut readings = bus.subscribe();
        assert!(observers.watch(session));

        // The first turn, then the pane settles idle.
        states.publish_canonical(report(session, "working"));
        next_reading(&mut readings, session, AgentControlState::Working).await;
        states.publish_canonical(report(session, "idle"));
        let settled = next_reading(&mut readings, session, AgentControlState::Idle).await;

        // The corrective delivery's cursor, then a sub-debounce Working -> Idle turn, with
        // pane output in between (the typed instruction and the turn's own output).
        let cursor = bus.head();
        terminals
            .output_hub()
            .publish(session, b"corrective instruction\r\n".to_vec());
        states.publish_canonical(report(session, "working"));
        terminals
            .output_hub()
            .publish(session, b"turn 2: verify.sh exited 0\r\n".to_vec());
        states.publish_canonical(report(session, "idle"));

        let started = next_reading(&mut readings, session, AgentControlState::Working).await;
        let ended = next_reading(&mut readings, session, AgentControlState::Idle).await;
        assert!(started.sequence > cursor && started.sequence > settled.sequence);
        assert!(ended.sequence > started.sequence);
        let replay = bus.replay(cursor);
        let crate::agent_control::events::AgentReplay::Events { events, .. } = replay else {
            panic!("the cursor is inside the log");
        };
        let start_logged = events.iter().any(|reading| {
            reading.session_id == session
                && reading.sequence > cursor
                && reading.state == AgentControlState::Working
        });
        assert!(
            start_logged,
            "the second turn's start is in the log after the delivery cursor: {events:?}"
        );
        observers.unwatch(session);
    }

    /// sps N1: an agent that reports working again without idle between (a background job woke
    /// it) starts a new turn, which the previous turn's turn-over proof must not cover.
    #[tokio::test]
    async fn a_second_working_report_ends_the_turn_over_proof() {
        let (terminals, bus, observers) = hub();
        let states = Arc::new(AgentStateHub::default());
        let session = "observer-working-twice";
        terminals.output_hub().register_session(session);
        observers.attach(
            Arc::clone(&states),
            Arc::new(crate::remote::machine_events::MachineEvents::new(8)),
        );
        let mut readings = bus.subscribe();
        assert!(observers.watch(session));
        let working = |detail: &str| AgentState {
            detail: Some(detail.into()),
            ..report(session, "working")
        };
        states.publish_canonical(working("turn a"));
        let reading = next_reading(&mut readings, session, AgentControlState::Working).await;
        bus.note_turn_over(&reading);
        assert!(bus.turn_over_covers(&reading), "turn a is over");

        states.publish_canonical(working("turn b"));
        tokio::time::timeout(Duration::from_secs(5), async {
            while bus.turn_over_covers(&bus.latest(session).expect("a reading")) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the new report ended the proof");
        observers.unwatch(session);
    }

    /// Every session is observed now that a watch costs no parser of its own: 80 panes all
    /// reach a reading.
    #[tokio::test]
    async fn eighty_sessions_are_all_observed_and_classified() {
        let (terminals, bus, observers) = hub();
        let mut readings = bus.subscribe();
        let sessions: Vec<String> = (0..80)
            .map(|index| format!("observer-many-{index}"))
            .collect();
        for session in &sessions {
            terminals.output_hub().register_session(session);
            terminals
                .output_hub()
                .publish(session, format!("{session}\r\n$ ").into_bytes());
            assert!(observers.watch(session));
        }
        assert_eq!(observers.watched(), sessions.len());
        // The bus holds fewer readings than there are sessions, so a lagged receiver is only a
        // wake-up here; the retained latest reading of each session is what is checked.
        let all_idle = || {
            sessions.iter().all(|session| {
                bus.latest(session)
                    .is_some_and(|reading| reading.state == AgentControlState::Idle)
            })
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            while !all_idle() {
                match readings.recv().await {
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => panic!("bus closed"),
                }
            }
        })
        .await
        .expect("every session reached a quiet-time reading");
        for session in &sessions {
            observers.unwatch(session);
        }
    }

    /// The engine the observer used to own: a private parser at the pane size with no
    /// scrollback, read top to bottom. Kept here only as the reference the mirror must match.
    struct OldEngine(ferryx_native_vt::NativeTerminal);

    impl OldEngine {
        fn new(cols: u16, rows: u16) -> Self {
            let mut engine = ferryx_native_vt::NativeTerminal::new(cols, rows).unwrap();
            engine.set_pty_writes_suppressed(true);
            engine.set_scrollback_limit_lines(Some(0)).unwrap();
            Self(engine)
        }

        fn feed(&mut self, bytes: &[u8]) {
            use ferryx_native_vt::TerminalEngine;
            self.0.feed(bytes).unwrap();
        }

        fn resize(&mut self, cols: u16, rows: u16) {
            use ferryx_native_vt::TerminalEngine;
            self.0.resize(cols, rows, 8, 16).unwrap();
        }

        fn screen(&self) -> VisibleScreen {
            use ferryx_native_vt::TerminalEngine;
            let (cols, rows) = self.0.dimensions().unwrap();
            // The old reader started at row 0, which is the top of the screen only while no
            // scrollback is retained; start past whatever the parser kept so the reference is
            // the visible screen either way.
            let top = self.0.scrollback_rows().unwrap();
            let mut lines: Vec<String> = (top..top + usize::from(rows))
                .map(|row| self.0.screen_row_text(row).unwrap().trim_end().to_string())
                .collect();
            while lines.last().is_some_and(|line| line.is_empty()) {
                lines.pop();
            }
            VisibleScreen {
                title: self.0.title().unwrap(),
                text: lines.join("\n"),
                cols,
                rows,
                alt_screen: self.0.is_alternate_screen().unwrap(),
            }
        }
    }

    fn provider() -> ProviderReport {
        ProviderReport {
            agent: Some("claude".into()),
            state: "working".into(),
            self_reported: true,
            detail: None,
            outcome: None,
        }
    }

    /// The mirror's screen and the old engine's screen are the same text at the same size, and
    /// classify to the same reading with and without a provider report.
    fn assert_same_classification(mirror: &VisibleScreen, old: &VisibleScreen) {
        assert_eq!(mirror, old);
        let provider = provider();
        for report in [None, Some(&provider)] {
            for quiet in [false, true] {
                assert_eq!(
                    classify_screen(
                        report,
                        mirror.cols,
                        mirror.rows,
                        &mirror.text,
                        &mirror.title,
                        quiet,
                        &[]
                    ),
                    classify_screen(
                        report,
                        old.cols,
                        old.rows,
                        &old.text,
                        &old.title,
                        quiet,
                        &[]
                    ),
                );
            }
        }
    }

    fn mirrored(cols: u16, rows: u16, session: &str) -> crate::terminal::TerminalOutputHub {
        let hub = crate::terminal::TerminalOutputHub::default();
        hub.register_session(session);
        hub.record_initial_size(session, cols, rows);
        hub
    }

    fn scrolling_output(lines: usize) -> Vec<u8> {
        let mut bytes = Vec::new();
        for line in 0..lines {
            bytes.extend_from_slice(format!("output line {line}\r\n").as_bytes());
        }
        bytes
    }

    const PERMISSION_SCREEN: &[u8] = b"  Run this command?\r\n  rm -rf build/\r\n\r\n  Do you want to proceed?\r\n  1. Yes  2. No";

    #[test]
    fn mirror_text_classifies_like_the_old_engine_for_the_same_bytes() {
        let chunks: [&[u8]; 3] = [
            &scrolling_output(60),
            b"\x1b[31mcolored\x1b[0m\r\n",
            PERMISSION_SCREEN,
        ];
        let session = "observer-equal";
        let hub = mirrored(80, 24, session);
        let mut old = OldEngine::new(80, 24);
        for chunk in chunks {
            hub.publish(session, chunk.to_vec());
            old.feed(chunk);
            let screen = hub.visible_screen_text(session).unwrap();
            assert!(
                !screen.text.contains("output line 0\n"),
                "scrollback is not part of the screen"
            );
            assert_same_classification(&screen, &old.screen());
        }
    }

    #[test]
    fn alternate_screen_text_comes_from_the_mirror() {
        let session = "observer-alt";
        let hub = mirrored(80, 24, session);
        let mut old = OldEngine::new(80, 24);
        let mut bytes = scrolling_output(40);
        bytes.extend_from_slice(b"\x1b[?1049h\x1b[H");
        bytes.extend_from_slice(PERMISSION_SCREEN);
        hub.publish(session, bytes.clone());
        old.feed(&bytes);
        let screen = hub.visible_screen_text(session).unwrap();
        assert!(screen.alt_screen);
        assert!(
            screen.text.starts_with("  Run this command?"),
            "{:?}",
            screen.text
        );
        assert_same_classification(&screen, &old.screen());

        hub.publish(session, b"\x1b[?1049l".to_vec());
        old.feed(b"\x1b[?1049l");
        let screen = hub.visible_screen_text(session).unwrap();
        assert!(!screen.alt_screen);
        assert!(screen.text.contains("output line 39"));
        assert_same_classification(&screen, &old.screen());
    }

    /// The size comes from the mirror, which the hub resizes on every recorded resize. The
    /// output stays within the screen before the grow: growing rows over retained scrollback
    /// pulls history down in the mirror (as in the real pane), which the old engine kept none of.
    #[test]
    fn a_recorded_resize_reaches_the_mirror_text() {
        let session = "observer-resize";
        let hub = mirrored(80, 24, session);
        let mut old = OldEngine::new(80, 24);
        hub.publish(session, scrolling_output(10));
        old.feed(&scrolling_output(10));
        assert_same_classification(&hub.visible_screen_text(session).unwrap(), &old.screen());

        hub.record_resize(session, 120, 40);
        old.resize(120, 40);
        hub.publish(session, PERMISSION_SCREEN.to_vec());
        old.feed(PERMISSION_SCREEN);
        let screen = hub.visible_screen_text(session).unwrap();
        assert_eq!((screen.cols, screen.rows), (120, 40));
        assert_same_classification(&screen, &old.screen());

        hub.record_resize(session, 50, 12);
        old.resize(50, 12);
        let screen = hub.visible_screen_text(session).unwrap();
        assert_eq!((screen.cols, screen.rows), (50, 12));
        assert_same_classification(&screen, &old.screen());
    }

    /// `publish_gap` writes a seam line into the mirror that the old engine never received; the
    /// observer's text leaves it out (and restores the rows it scrolled away), so the reading is
    /// unchanged. A narrow pane wraps the seam over two rows.
    #[test]
    fn the_gap_seam_is_not_part_of_the_classified_text() {
        for (cols, rows) in [(80, 24), (40, 10)] {
            let session = format!("observer-gap-{cols}");
            let hub = mirrored(cols, rows, &session);
            let mut old = OldEngine::new(cols, rows);
            hub.publish(&session, scrolling_output(30));
            old.feed(&scrolling_output(30));
            hub.publish_gap(&session).unwrap();
            let screen = hub.visible_screen_text(&session).unwrap();
            assert!(
                !screen.text.contains("Ferryx: output stream gap"),
                "{:?}",
                screen.text
            );
            assert_same_classification(&screen, &old.screen());

            hub.publish(&session, b"after the gap\r\n".to_vec());
            old.feed(b"after the gap\r\n");
            hub.publish_gap(&session).unwrap();
            hub.publish(&session, PERMISSION_SCREEN.to_vec());
            old.feed(PERMISSION_SCREEN);
            let screen = hub.visible_screen_text(&session).unwrap();
            assert!(
                !screen.text.contains("Ferryx: output stream gap"),
                "{:?}",
                screen.text
            );
            assert_same_classification(&screen, &old.screen());
        }
    }

    /// Measures (records, does not assert) how long `visible_screen_text` holds the mirror
    /// lock for a full 300x100 screen with full scrollback: the copy-out in `visible_rows`.
    #[test]
    fn mirror_lock_hold_for_a_large_screen_is_recorded() {
        let mut mirror = crate::terminal::screen_mirror::ScreenMirror::new(300, 100).unwrap();
        let mut bytes = Vec::new();
        for line in 0..2_500 {
            bytes.extend_from_slice(format!("line {line:05} {}\r\n", "y".repeat(280)).as_bytes());
        }
        mirror.feed(&bytes);
        let mut holds = Vec::new();
        let mut rows = None;
        for _ in 0..20 {
            let started = Instant::now();
            rows = mirror.visible_rows();
            holds.push(started.elapsed());
        }
        holds.sort();
        eprintln!(
            "agent observer mirror lock hold 300x100: median={:?} max={:?}",
            holds[holds.len() / 2],
            holds[holds.len() - 1]
        );
        let screen = rows.unwrap().into_screen();
        assert_eq!((screen.cols, screen.rows), (300, 100));
        assert!(screen.text.contains("line 02499"));
    }

    macro_rules! agent_screen {
        ($agent:literal, $name:literal) => {
            (
                concat!($agent, "/", $name),
                include_str!(concat!(
                    "../../../../crates/ferryx-agent-detect/src/fixtures/screens/",
                    $agent,
                    "/",
                    $name,
                    ".screen"
                )),
            )
        };
    }

    /// Captured agent screens (tmux capture-pane) in every state the observer reports:
    /// Claude, Codex and omo (the `omp` manifest) working, blocked on an approval or question,
    /// and idle at the prompt, plus the reference-chat approval card.
    const AGENT_SCREENS: &[(&str, &str)] = &[
        agent_screen!("claude", "working"),
        agent_screen!("claude", "lc-working"),
        agent_screen!("claude", "local1-working"),
        agent_screen!("claude", "approval"),
        agent_screen!("claude", "trust"),
        agent_screen!("claude", "idle"),
        agent_screen!("claude", "after-turn-idle"),
        agent_screen!("claude", "done"),
        agent_screen!("codex", "working"),
        agent_screen!("codex", "lc-working"),
        agent_screen!("codex", "local1-working"),
        agent_screen!("codex", "approval"),
        agent_screen!("codex", "idle"),
        agent_screen!("codex", "after-turn-idle"),
        agent_screen!("codex", "done"),
        agent_screen!("omp", "working"),
        agent_screen!("omp", "working-2"),
        agent_screen!("omp", "approval"),
        agent_screen!("omp", "question-single"),
        agent_screen!("omp", "question-multi"),
        agent_screen!("omp", "idle"),
        agent_screen!("omp", "idle-after-turn"),
        agent_screen!("omp", "idle-after-interrupt"),
        (
            "reference-chat/claude-approval-command",
            include_str!("../../../../crates/ferryx-remote-chat/src/fixtures/claude/prompt/approval-command.screen"),
        ),
    ];

    /// The bytes a program writes to draw `screen` under `title`: set the title, clear, home,
    /// then the rows.
    fn draw(title: &str, screen: &str) -> Vec<u8> {
        let mut bytes = format!("\x1b]2;{title}\x07\x1b[2J\x1b[H").into_bytes();
        bytes.extend_from_slice(
            screen
                .trim_end_matches('\n')
                .replace('\n', "\r\n")
                .as_bytes(),
        );
        bytes
    }

    /// Todo 26 detection parity: for every captured agent screen, under no title and the Claude
    /// working/idle titles, the observer's verdict from the shared mirror equals the verdict from
    /// the private engine it used to own. Checked at the session geometry the capture fits and at
    /// 300x100 behind 2,500 lines of scrollback (the large-screen fixture).
    #[test]
    fn agent_screen_verdicts_match_the_old_private_engine() {
        let mut states = std::collections::BTreeMap::<String, usize>::new();
        let mut compared = 0;
        for (name, text) in AGENT_SCREENS {
            let width = text
                .lines()
                .map(|line| line.chars().count())
                .max()
                .unwrap_or(0);
            let cols = u16::try_from(width.max(80)).unwrap();
            let rows = u16::try_from(text.lines().count().max(24)).unwrap();
            let mut prelude = Vec::new();
            for line in 0..2_500 {
                prelude.extend_from_slice(
                    format!("line {line:05} {}\r\n", "y".repeat(280)).as_bytes(),
                );
            }
            for (geometry, (cols, rows), history) in [
                ("session", (cols, rows), &[][..]),
                ("300x100", (300, 100), prelude.as_slice()),
            ] {
                for title in ["", "⠋ Claude Code", "✳ Claude Code"] {
                    let session = format!("parity-{name}-{geometry}-{title}");
                    let hub = mirrored(cols, rows, &session);
                    let mut old = OldEngine::new(cols, rows);
                    if !history.is_empty() {
                        hub.publish(&session, history.to_vec());
                        old.feed(history);
                    }
                    let bytes = draw(title, text);
                    hub.publish(&session, bytes.clone());
                    old.feed(&bytes);
                    let screen = hub.visible_screen_text(&session).unwrap();
                    assert_eq!(
                        (screen.cols, screen.rows),
                        (cols, rows),
                        "{name} {geometry}"
                    );
                    assert_same_classification(&screen, &old.screen());
                    let verdict = classify_screen(
                        None,
                        screen.cols,
                        screen.rows,
                        &screen.text,
                        &screen.title,
                        false,
                        &[],
                    );
                    eprintln!(
                        "L26_PARITY fixture={name} geometry={geometry}({cols}x{rows}) title={title:?} state={:?} source={:?} prompt={} identical=true",
                        verdict.state,
                        verdict.state_source,
                        verdict.prompt_id.is_some(),
                    );
                    *states.entry(format!("{:?}", verdict.state)).or_default() += 1;
                    compared += 1;
                }
            }
        }
        eprintln!("L26_PARITY_SUMMARY compared={compared} states={states:?}");
        for state in ["Working", "Blocked", "Idle"] {
            assert!(
                states.contains_key(state),
                "the fixture set reaches {state}: {states:?}"
            );
        }
    }

    /// Todo 26 QA: a scripted fake agent on a real PTY draws a working screen, then an approval
    /// card; the observer, reading only the daemon mirror, reports Working and then Blocked.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_scripted_agent_on_a_real_pty_goes_working_then_blocked() {
        const APPROVAL_SCREEN: &str = include_str!(
            "../../../../crates/ferryx-remote-chat/src/fixtures/claude/prompt/approval-command.screen"
        );
        let (directory, script) = ferryx_foundation::blocking::run_blocking(|| {
            let directory = tempfile::tempdir().unwrap();
            let script = directory.path().join("fake-agent");
            std::fs::write(
                &script,
                format!(
                    concat!(
                        "printf '\\033]2;⠋ Claude Code\\007\\033[2J\\033[HWorking on task...\\r\\n'\n",
                        "read step\n",
                        "printf '\\033]2;Claude Code\\007\\033[2J\\033[H'\n",
                        "cat <<'__FERRYX_APPROVAL__'\n{approval}\n__FERRYX_APPROVAL__\n",
                        "read answer\n",
                    ),
                    approval = APPROVAL_SCREEN.trim_end(),
                ),
            )
            .unwrap();
            Ok((directory, script))
        })
        .await
        .unwrap();
        let (terminals, bus, observers) = hub();
        let mut command = portable_pty::CommandBuilder::new("/bin/bash");
        command.args(["--noprofile", "--norc", "-i"]);
        let (id, _lifecycle) = terminals
            .spawn_resolved_with_id(
                uuid::Uuid::new_v4().to_string(),
                command,
                120,
                40,
                crate::terminal::pty::ResolvedSpawnContext {
                    root: directory.path().to_owned(),
                    cwd: directory.path().to_owned(),
                    managed_workspace_id: None,
                },
            )
            .unwrap();
        let mut readings = bus.subscribe();
        assert!(observers.watch(&id));
        let started = Instant::now();
        terminals
            .write_input(&id, format!("/bin/sh '{}'\n", script.display()).as_bytes())
            .unwrap();
        let working = next_reading(&mut readings, &id, AgentControlState::Working).await;
        let working_at = started.elapsed();
        let answered = Instant::now();
        terminals.write_input(&id, b"\n").unwrap();
        let blocked = next_reading(&mut readings, &id, AgentControlState::Blocked).await;
        eprintln!(
            "L26_AGENT working_after_ms={} blocked_after_step_ms={} working_seq={} blocked_seq={} blocked_prompt={:?} source={:?}",
            working_at.as_millis(),
            answered.elapsed().as_millis(),
            working.sequence,
            blocked.sequence,
            blocked.prompt_id.is_some(),
            blocked.state_source,
        );
        assert!(blocked.sequence > working.sequence);
        observers.unwatch(&id);
        terminals.close_session(&id).await.unwrap();
        drop(directory);
    }

    #[test]
    fn osc_title_fallback_classifies_agent_titles_and_ignores_bare_or_shell_titles() {
        assert_eq!(
            classify_title_fallback("maho: working on patch"),
            Some(AgentControlState::Working)
        );
        assert_eq!(
            classify_title_fallback("hermes: permission required"),
            Some(AgentControlState::Blocked)
        );
        assert_eq!(
            classify_title_fallback("codex: done (3 files)"),
            Some(AgentControlState::Idle)
        );
        assert_eq!(
            classify_title_fallback("π ⠋ fixing build"),
            Some(AgentControlState::Working)
        );
        assert_eq!(
            classify_title_fallback("π ! approve tool"),
            Some(AgentControlState::Blocked)
        );
        assert_eq!(classify_title_fallback("π > ready"), None);
        assert_eq!(classify_title_fallback("Claude Code"), None);
        assert_eq!(classify_title_fallback("vim - done"), None);
        assert_eq!(classify_title_fallback("cargo running"), None);
    }

    #[tokio::test(start_paused = true)]
    async fn title_fallback_is_lowest_priority_behind_provider_and_screen_rules() {
        let (terminals, bus, observers) = hub();
        let states = Arc::new(AgentStateHub::default());
        let session = "observer-title-fallback";
        terminals.output_hub().register_session(session);
        observers.attach(
            Arc::clone(&states),
            Arc::new(crate::remote::machine_events::MachineEvents::new(8)),
        );
        let mut readings = bus.subscribe();
        assert!(observers.watch(session));

        // 1. Unmatched manifest agent title (`hermes`) triggers fallback Working.
        terminals
            .output_hub()
            .publish(session, b"\x1b]2;hermes: processing files\x07".to_vec());
        next_reading(&mut readings, session, AgentControlState::Working).await;

        // 2. Title transitions to waiting -> Blocked.
        terminals
            .output_hub()
            .publish(session, b"\x1b]2;hermes: approval needed\x07".to_vec());
        next_reading(&mut readings, session, AgentControlState::Blocked).await;

        // 3. Provider self-report overrides title fallback completely.
        terminals
            .output_hub()
            .publish(session, b"\x1b]2;hermes: approval needed\x07".to_vec());
        states.publish_canonical(report(session, "working"));
        next_reading(&mut readings, session, AgentControlState::Working).await;
        assert_eq!(
            bus.latest(session).unwrap().state_source,
            AgentStateSource::Provider
        );

        observers.unwatch(session);
    }
}
