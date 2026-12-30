use crate::browser::bridge::TrustedBridgeKind;
use crate::browser::model::*;
use crate::browser::security::{validate_url, BrowserError};
use parking_lot::{Mutex, RwLock};
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};
use uuid::Uuid;

#[derive(Debug)]
pub struct ManagedBrowserSession {
    pub browser_id: String,
    pub webview_label: String,
    pub workspace_id: Option<String>,
    pub worktree_path: Option<String>,
    pub profile_id: BrowserProfileId,
    pub generation: u64,
    pub url: String,
    pub title: Option<String>,
    pub loading: bool,
    pub can_go_back: bool,
    pub can_go_forward: bool,
    pub zoom_factor: f64,
    pub load_error: Option<String>,
    pub load_error_code: Option<String>,
    /// The address the engine reported with the tab's current load failure. A load the page
    /// started (a link, a form, a script redirect) can fail before it commits, and then `url` is
    /// still the previous document's. Cleared with `load_error_code`.
    failed_url: Option<String>,
    pub private_profile_degraded: bool,
    pub visible: bool,
    pub bounds: Option<LogicalRect>,
    pub automation_targets: HashMap<String, String>,
    pub remote_targets: HashMap<String, String>,
    pub instance_id: String,
    pub viewport_revision: u64,
    pub remote_snapshot_id: Option<String>,
    pub map_revision: u64,
    pub creation_sequence: u64,
    /// Which guest -> host channel the platform installed for this tab.
    pub trusted_bridge: TrustedBridgeKind,
    pub engine: BrowserEngine,
    history: Vec<String>,
    history_index: usize,
    /// Set once the platform reports real engine history flags. The shadow
    /// vector below cannot represent fragment navigations or `pushState`
    /// entries the engine recorded, so once the engine has spoken it owns
    /// `can_go_back`/`can_go_forward` and the vector is only a fallback for
    /// platforms that expose no native flags.
    native_history_flags: bool,
    /// The engine reported the pending load as committed (`PageLoadEvent::Started`). The load
    /// watchdog only expires loads that never got this far, so a long-poll or streaming main
    /// document that committed is never cut off.
    load_committed: bool,
    /// The page an engine tab was opened at while a navigation made during the open is now
    /// loading in its place (see [`BrowserManager::begin_superseding_load`]). Engine load events
    /// carry no generation, so until the engine reports another address, that page's address
    /// and its one load end are dropped instead of passing for the queued page's.
    superseded_url: Option<String>,
}

fn browser_state(s: &ManagedBrowserSession) -> BrowserState {
    BrowserState {
        browser_id: s.browser_id.clone(),
        webview_label: s.webview_label.clone(),
        workspace_id: s.workspace_id.clone(),
        worktree_path: s.worktree_path.clone(),
        profile_id: s.profile_id.clone(),
        generation: s.generation,
        url: s.url.clone(),
        title: s.title.clone(),
        loading: s.loading,
        can_go_back: s.can_go_back,
        can_go_forward: s.can_go_forward,
        zoom_factor: s.zoom_factor,
        load_error: s.load_error.clone(),
        load_error_code: s.load_error_code.clone(),
        failed_url: s.failed_url.clone(),
        private_profile_degraded: s.private_profile_degraded,
        visible: s.visible,
        trusted_bridge: s.trusted_bridge,
        engine: s.engine,
        certificate_overridden: crate::browser::certificate_overrides::covers(
            s.engine,
            &s.profile_id,
            &s.url,
        ),
        session_sequence: s.creation_sequence,
    }
}

fn sync_history_flags(session: &mut ManagedBrowserSession) {
    if session.native_history_flags {
        return;
    }
    session.can_go_back = session.history_index > 0;
    session.can_go_forward = session.history_index + 1 < session.history.len();
}

fn push_history_url(session: &mut ManagedBrowserSession, url: &str) {
    if session
        .history
        .get(session.history_index)
        .is_some_and(|current| current == url)
    {
        sync_history_flags(session);
        return;
    }

    session
        .history
        .truncate(session.history_index.saturating_add(1));
    session.history.push(url.to_string());
    if session.history.len() > HISTORY_ENTRY_CAP {
        // Oldest entries fall off the front; the engine still owns what lies beyond the cap.
        let excess = session.history.len() - HISTORY_ENTRY_CAP;
        session.history.drain(..excess);
    }
    session.history_index = session.history.len().saturating_sub(1);
    sync_history_flags(session);
}

/// Most shadow-history entries kept per tab; a long-lived tab otherwise grows without bound.
pub const HISTORY_ENTRY_CAP: usize = 500;

// Same strict charset as `is_valid_named_profile_id` in model.rs (ASCII
// alphanumeric first byte, then alphanumeric / `.` / `_` / `-`), plus `:` —
// frontend ids are colon-separated (`tab:<uuid>`, `restored-browser:<id>`) and
// `browser_id` never reaches a filesystem path or a webview label (that is
// `browser-{fresh-uuid}`) — with a 256-byte cap instead of 64. Invalid ids
// fall back to the generated UUID.
fn is_valid_browser_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes.len() > 256 || !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    bytes
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(*byte, b':' | b'.' | b'_' | b'-'))
}

/// Most native user-initiated records kept per tab (design 4.3).
pub const NATIVE_USER_INITIATED_CAP: usize = 16;
/// At most this many admitted popups per opener tab per POPUP_RATE_WINDOW.
pub const POPUP_RATE_CAP: usize = 5;
pub const POPUP_RATE_WINDOW: std::time::Duration = std::time::Duration::from_secs(1);

/// How long a scripted-open note waits for its native new-window request.
pub const SCRIPTED_OPEN_TTL: std::time::Duration = std::time::Duration::from_secs(2);

/// The path that claimed a popup click; see [`BrowserManager::claim_broker_popup`].
#[derive(Debug, Clone, PartialEq, Eq)]
enum PopupClaimant {
    /// The broker's admitted popupOpen.
    Broker,
    /// The webview's native new-window request, which opens the click as tab `tab`.
    Native { tab: String },
}

/// What the broker's popupOpen found when it claimed its click.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrokerPopupClaim {
    /// No native request opened this click: the broker opens the tab.
    Claimed,
    /// The native request already opened this click as tab `tab`.
    OpenedNatively { tab: String },
}

struct PopupClaim {
    claimant: PopupClaimant,
    url: String,
    at: Instant,
}

/// Takes the native (`native`) or broker claim on `url` made within the activation window,
/// dropping stale claims.
fn take_popup_claim_in(
    claims: &mut Vec<PopupClaim>,
    url: &str,
    native: bool,
    now: Instant,
) -> Option<PopupClaimant> {
    let window = Duration::from_millis(crate::browser::bridge::ACTIVATION_WINDOW_MS);
    claims.retain(|claim| {
        now.checked_duration_since(claim.at)
            .is_none_or(|age| age <= window)
    });
    let index = claims.iter().position(|claim| {
        matches!(claim.claimant, PopupClaimant::Native { .. }) == native && claim.url == url
    })?;
    Some(claims.remove(index).claimant)
}

fn push_popup_claim(
    claims: &mut Vec<PopupClaim>,
    claimant: PopupClaimant,
    url: &str,
    now: Instant,
) {
    claims.push(PopupClaim {
        claimant,
        url: url.to_string(),
        at: now,
    });
    if claims.len() > 2 * POPUP_RATE_CAP {
        claims.remove(0);
    }
}

/// Per-tab trusted-bridge bookkeeping that never leaves the host.
#[derive(Default)]
struct BridgeRegistry {
    /// One-time element-pick tokens: armed by the host, consumed by an admitted pick.
    armed_pick_tokens: HashMap<String, String>,
    /// Tokens consumed by an admitted pick and not yet read by finish.
    consumed_pick_tokens: HashMap<String, String>,
    /// Native user-initiated navigations / new-window requests, newest last.
    native_user_initiated: HashMap<String, Vec<(String, Instant)>>,
    /// Native guest view pointers (macOS WKWebView) registered by the platform install.
    guest_views: HashMap<String, usize>,
    /// Admitted popup opens per opener within the last POPUP_RATE_WINDOW, oldest first.
    popup_opens: HashMap<String, Vec<Instant>>,
    /// Popup clicks claimed per tab, newest last. Windows sends one window.open click down both
    /// paths (broker popupOpen and native new-window); the second arrival finds the first's claim.
    popup_claims: HashMap<String, Vec<PopupClaim>>,
    /// The one link each tab offered to open outside it; the offer bar can only confirm that one.
    pending_offers: HashMap<String, String>,
    /// URLs the page-world shim is about to pass to the engine's own window.open, newest last;
    /// see [`BrowserManager::note_scripted_open`].
    scripted_opens: HashMap<String, Vec<(String, Instant)>>,
    /// Native new-window tab ids whose page handle was closed before the tab was created; see
    /// [`BrowserManager::mark_closed_before_create`]. Oldest first, capped.
    closed_before_create: Vec<String>,
    /// Per-window native page focus state (keyed by window label, or `""` when unattached).
    page_focus: HashMap<String, WindowPageFocusState>,
}

const PROGRAMMATIC_PAGE_FOCUS_SUPPRESSION: Duration = Duration::from_millis(300);

#[derive(Default)]
struct WindowPageFocusState {
    focused_page: Option<String>,
    suppressed_until: HashMap<String, Instant>,
}

#[derive(Default, Clone)]
pub struct BrowserManager {
    sessions: Arc<RwLock<HashMap<String, ManagedBrowserSession>>>,
    creation_counter: Arc<AtomicU64>,
    bridge: Arc<Mutex<BridgeRegistry>>,
    /// Told about state changes the manager makes on its own, outside any webview callback
    /// (today: the trusted bridge kind, which Windows upgrades from a CDP completion).
    state_listener: Arc<RwLock<Option<BrowserStateListener>>>,
    /// The app theme web content follows; `None` until the UI first reports it.
    appearance: Arc<Mutex<Option<BrowserAppearance>>>,
    /// Native challenge completions waiting for the user's answer, by challenge id.
    pending_challenges: Arc<Mutex<HashMap<String, PendingChallenge>>>,
    /// Feeds [`LoadWatchdog`]; started on the first armed load.
    load_watchdog: Arc<Mutex<Option<mpsc::Sender<WatchedLoad>>>>,
    /// Tabs the UI holds without a session, as it last reported them, in its order.
    suspended: Arc<RwLock<Vec<SuspendedBrowser>>>,
}

/// How long a load may go without committing before the tab reports a timeout. Only the wait
/// for the first response is bounded; a committed document may stream for as long as it likes.
/// Armed by navigations and reloads only: a history move can land on a same-document entry
/// (`pushState`, a fragment) that never reports a commit.
pub const LOAD_STALL_TIMEOUT: Duration = Duration::from_secs(60);

/// An engine page event that [`BrowserManager::drops_superseded_engine_event`] sorts.
#[derive(Clone, Copy, Debug)]
pub enum EngineLoadEvent<'a> {
    Address(&'a str),
    Started,
    /// A load end, with the main-frame URL the engine reported (if any).
    Finished(Option<&'a str>),
}

/// One armed load: (deadline, browser id, generation the load started).
type WatchedLoad = (Instant, String, u64);

type SharedSessions = RwLock<HashMap<String, ManagedBrowserSession>>;

/// Woken whenever a tab's webview visibility changes (`set_visible`, the frontend's record of
/// showing or hiding a webview pane). Shared across manager clones so a waiter needs no manager
/// reference; the reader re-checks the tab's own `visible` after each wake.
pub fn browser_visibility_changed() -> &'static tokio::sync::Notify {
    static CHANGED: std::sync::LazyLock<tokio::sync::Notify> =
        std::sync::LazyLock::new(tokio::sync::Notify::new);
    &CHANGED
}

/// Ends a load that never committed: `loading` off, error code `timeout`. Only the load of
/// `generation` is touched, so a superseded load expires as a no-op without any cancellation
/// bookkeeping.
fn expire_stalled_load(
    sessions: &SharedSessions,
    browser_id: &str,
    generation: u64,
) -> Option<BrowserState> {
    let mut guard = sessions.write();
    let s = guard.get_mut(browser_id)?;
    if !s.loading || s.load_committed || s.generation != generation || s.load_error.is_some() {
        return None;
    }
    let code = crate::browser::load_error::LoadErrorCode::Timeout;
    s.loading = false;
    s.load_error = Some(code.message(&s.url));
    s.load_error_code = Some(code.as_str().to_string());
    Some(browser_state(s))
}

/// The thread behind [`BrowserManager::arm_load_watchdog`]. It holds the manager only weakly
/// and exits once every manager clone (and so the sender) is gone.
fn run_load_watchdog(
    receiver: mpsc::Receiver<WatchedLoad>,
    sessions: std::sync::Weak<SharedSessions>,
    listener: std::sync::Weak<RwLock<Option<BrowserStateListener>>>,
) {
    let mut armed: BinaryHeap<Reverse<WatchedLoad>> = BinaryHeap::new();
    loop {
        let next = match armed.peek() {
            Some(Reverse((deadline, _, _))) => {
                receiver.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            }
            None => receiver
                .recv()
                .map_err(|_| mpsc::RecvTimeoutError::Disconnected),
        };
        match next {
            Ok(load) => armed.push(Reverse(load)),
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        let now = Instant::now();
        while armed
            .peek()
            .is_some_and(|Reverse((deadline, _, _))| *deadline <= now)
        {
            let Some(Reverse((_, browser_id, generation))) = armed.pop() else {
                break;
            };
            let Some(sessions) = sessions.upgrade() else {
                return;
            };
            let Some(state) = expire_stalled_load(&sessions, &browser_id, generation) else {
                continue;
            };
            drop(sessions);
            tracing::warn!(browser_id = %browser_id, "browser load got no response in time; reporting a timeout");
            let current = listener
                .upgrade()
                .and_then(|listener| listener.read().clone());
            if let Some(listener) = current {
                listener(&state);
            }
        }
    }
}

/// Where a challenge answer goes: the native completion handler waiting for it.
pub type PendingChallenge = std::sync::mpsc::Sender<BrowserChallengeAnswer>;

/// Receives a tab's state after a manager-originated change. Called without manager locks held.
pub type BrowserStateListener = Arc<dyn Fn(&BrowserState) + Send + Sync>;

impl BrowserManager {
    pub fn new() -> Self {
        Self {
            sessions: Arc::new(RwLock::new(HashMap::new())),
            creation_counter: Arc::new(AtomicU64::new(0)),
            bridge: Arc::new(Mutex::new(BridgeRegistry::default())),
            state_listener: Arc::new(RwLock::new(None)),
            appearance: Arc::new(Mutex::new(None)),
            pending_challenges: Arc::new(Mutex::new(HashMap::new())),
            load_watchdog: Arc::new(Mutex::new(None)),
            suspended: Arc::new(RwLock::new(Vec::new())),
        }
    }

    /// Expires the load of `generation` if it has not committed by `deadline`. The expiry
    /// reaches the UI through the state listener.
    fn arm_load_watchdog_at(&self, browser_id: &str, generation: u64, deadline: Instant) {
        let mut slot = self.load_watchdog.lock();
        let mut load = (deadline, browser_id.to_string(), generation);
        if let Some(sender) = slot.as_ref() {
            match sender.send(load) {
                Ok(()) => return,
                // The thread is gone; start a new one with this load.
                Err(mpsc::SendError(unsent)) => load = unsent,
            }
        }
        let (sender, receiver) = mpsc::channel();
        let sessions = Arc::downgrade(&self.sessions);
        let listener = Arc::downgrade(&self.state_listener);
        let spawned = std::thread::Builder::new()
            .name("browser-load-watchdog".into())
            .spawn(move || run_load_watchdog(receiver, sessions, listener));
        match spawned {
            Ok(_) => {
                let _ = sender.send(load);
                *slot = Some(sender);
            }
            Err(error) => {
                tracing::warn!(%error, "could not start the browser load watchdog; stalled loads keep spinning")
            }
        }
    }

    fn arm_load_watchdog(&self, browser_id: &str, generation: u64) {
        self.arm_load_watchdog_at(browser_id, generation, Instant::now() + LOAD_STALL_TIMEOUT);
    }

    pub fn appearance(&self) -> Option<BrowserAppearance> {
        self.appearance.lock().clone()
    }

    pub fn set_appearance(&self, appearance: BrowserAppearance) {
        *self.appearance.lock() = Some(appearance);
    }

    /// Holds `sender` until [`Self::take_challenge`] hands it the answer for `challenge_id`.
    pub fn insert_challenge(&self, challenge_id: String, sender: PendingChallenge) {
        self.pending_challenges.lock().insert(challenge_id, sender);
    }

    pub fn take_challenge(&self, challenge_id: &str) -> Option<PendingChallenge> {
        self.pending_challenges.lock().remove(challenge_id)
    }

    /// Answers `Cancel` for a challenge the engine dropped (the request ended). Its waiter then
    /// closes it as for any answer: the pane hears `browser_challenge_closed` from there.
    pub fn cancel_challenge(&self, challenge_id: &str) {
        if let Some(sender) = self.take_challenge(challenge_id) {
            let _ = sender.send(BrowserChallengeAnswer::Cancel);
        }
    }

    /// Answers `Cancel` for every challenge of `browser_id`: its load was left (a navigation
    /// started, or the engine stopped or superseded it), so nothing can answer them any more.
    pub fn cancel_tab_challenges(&self, browser_id: &str) {
        let senders: Vec<PendingChallenge> = {
            let mut pending = self.pending_challenges.lock();
            let ids: Vec<String> = pending
                .keys()
                .filter(|id| crate::browser::load_error::challenge_belongs_to(id, browser_id))
                .cloned()
                .collect();
            ids.iter().filter_map(|id| pending.remove(id)).collect()
        };
        for sender in senders {
            let _ = sender.send(BrowserChallengeAnswer::Cancel);
        }
    }

    /// Registers `ask` and hands `answered` the user's answer, or `Cancel` after
    /// [`crate::browser::load_error::CHALLENGE_TIMEOUT`] (a native request that is never
    /// answered stalls the tab's networking). `answered` runs on a helper thread, after the
    /// answer was noted (see [`Self::note_challenge_answer`]).
    pub fn wait_for_challenge_answer(
        &self,
        ask: &BrowserChallenge,
        answered: impl FnOnce(BrowserChallengeAnswer) + Send + 'static,
    ) {
        let challenge_id = ask.challenge_id.clone();
        let (sender, receiver) = mpsc::channel();
        self.insert_challenge(challenge_id.clone(), sender);
        let manager = self.clone();
        let waiter_id = challenge_id.clone();
        let asked = ask.clone();
        let answered = Arc::new(Mutex::new(Some(answered)));
        let waiter_answered = Arc::clone(&answered);
        let spawned = std::thread::Builder::new()
            .name("browser-challenge".into())
            .spawn(move || {
                let answer = receiver
                    .recv_timeout(crate::browser::load_error::CHALLENGE_TIMEOUT)
                    .unwrap_or(BrowserChallengeAnswer::Cancel);
                manager.take_challenge(&waiter_id);
                manager.note_challenge_answer(&asked, &answer);
                if let Some(answered) = waiter_answered.lock().take() {
                    answered(answer);
                }
            });
        if let Err(error) = spawned {
            tracing::warn!(%error, "could not wait for a browser challenge answer; cancelling it");
            self.take_challenge(&challenge_id);
            if let Some(answered) = answered.lock().take() {
                answered(BrowserChallengeAnswer::Cancel);
            }
        }
    }

    /// Ends the tab's current load with a native failure `code`. The code outlives the
    /// engine's trailing load-finished event and is cleared by the next load start.
    /// `failed_url` is the address the engine says failed, when it names one; a load the page
    /// started that fails before it commits never changes the session's `url`.
    pub fn fail_load(
        &self,
        browser_id: &str,
        code: crate::browser::load_error::LoadErrorCode,
        failed_url: Option<&str>,
    ) -> Result<BrowserState, BrowserError> {
        let mut guard = self.sessions.write();
        let s = guard
            .get_mut(browser_id)
            .ok_or_else(|| BrowserError::NotFound(browser_id.to_string()))?;
        s.failed_url = failed_url
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .map(str::to_string);
        s.loading = false;
        s.load_error = Some(code.message(s.failed_url.as_deref().unwrap_or(&s.url)));
        s.load_error_code = Some(code.as_str().to_string());
        Ok(browser_state(s))
    }

    /// The server answered the pending load with a challenge, so the load now waits for the
    /// user and the stall watchdog must leave it alone.
    pub fn mark_load_answered(&self, browser_id: &str) {
        if let Some(s) = self.sessions.write().get_mut(browser_id) {
            s.load_committed = true;
        }
    }

    /// Tells the state listener about a change made outside any webview callback.
    pub fn notify_state(&self, state: &BrowserState) {
        let listener = self.state_listener.read().clone();
        if let Some(listener) = listener {
            listener(state);
        }
    }

    /// The user's answer to `ask`: a proceed past a certificate makes the tab's engine load the
    /// host past it from now on (see [`crate::browser::certificate_overrides`]).
    pub fn note_challenge_answer(&self, ask: &BrowserChallenge, answer: &BrowserChallengeAnswer) {
        if ask.kind == BrowserChallengeKind::Certificate
            && *answer == BrowserChallengeAnswer::Proceed
        {
            self.accept_certificate(&ask.browser_id, &ask.host);
        }
    }

    /// Records that `browser_id`'s engine loads `host` past its certificate error, and reports
    /// every tab that engine store now shows that host in, so each window drops its lock.
    pub fn accept_certificate(&self, browser_id: &str, host: &str) {
        let scope = self
            .sessions
            .read()
            .get(browser_id)
            .map(|s| (s.engine, s.profile_id.clone()));
        let Some((engine, profile)) = scope else {
            return;
        };
        let Some(host) = crate::browser::certificate_overrides::record(engine, &profile, host)
        else {
            return;
        };
        let covered: Vec<BrowserState> = self
            .sessions
            .read()
            .values()
            .filter(|s| {
                crate::browser::certificate_overrides::host_of(&s.url).as_deref()
                    == Some(host.as_str())
            })
            .map(browser_state)
            .filter(|state| state.certificate_overridden)
            .collect();
        for state in &covered {
            self.notify_state(state);
        }
    }

    /// Whether `browser_id`'s engine store already proceeded past `host`'s certificate, with
    /// `host` as the engine names it in a challenge.
    pub fn accepts_certificate(&self, browser_id: &str, host: &str) -> bool {
        self.sessions.read().get(browser_id).is_some_and(|s| {
            crate::browser::certificate_overrides::accepts(s.engine, &s.profile_id, host)
        })
    }

    /// Marks a private tab that had to share the default data store.
    pub fn set_private_profile_degraded(
        &self,
        browser_id: &str,
        degraded: bool,
    ) -> Result<BrowserState, BrowserError> {
        let mut guard = self.sessions.write();
        let s = guard
            .get_mut(browser_id)
            .ok_or_else(|| BrowserError::NotFound(browser_id.to_string()))?;
        s.private_profile_degraded = degraded;
        Ok(browser_state(s))
    }

    /// Installs the receiver for manager-originated state changes, replacing any earlier one.
    pub fn set_state_listener(&self, listener: BrowserStateListener) {
        *self.state_listener.write() = Some(listener);
    }

    pub fn register_session(
        &self,
        req: CreateBrowserRequest,
    ) -> Result<BrowserState, BrowserError> {
        let valid_url = validate_url(&req.url)?;
        if let Some(ref bounds) = req.bounds {
            if !bounds.is_valid() {
                return Err(BrowserError::InvalidBounds);
            }
        }

        let uuid = Uuid::new_v4().to_string();
        let requested_browser_id = req
            .browser_id
            .as_deref()
            .map(str::trim)
            .filter(|value| is_valid_browser_id(value))
            .map(str::to_string);
        let browser_id = requested_browser_id.unwrap_or_else(|| uuid.clone());
        // One write guard covers the duplicate check and the insert, so two racing
        // creates for the same id cannot both pass the check and replace each other.
        let mut guard = self.sessions.write();
        let slot = match guard.entry(browser_id.clone()) {
            std::collections::hash_map::Entry::Occupied(_) => {
                return Err(BrowserError::Internal(format!(
                    "browser session id already exists: {browser_id}"
                )));
            }
            std::collections::hash_map::Entry::Vacant(slot) => slot,
        };
        let webview_label = format!("browser-{uuid}");
        let profile_id = req.profile.unwrap_or(BrowserProfileId::Default);
        let visible = req.visible.unwrap_or(true);
        let zoom_factor = req.zoom_factor.unwrap_or(1.0).clamp(0.25, 5.0);

        let creation_sequence = self.creation_counter.fetch_add(1, Ordering::SeqCst);
        let session = ManagedBrowserSession {
            browser_id: browser_id.clone(),
            webview_label: webview_label.clone(),
            workspace_id: req.workspace_id,
            worktree_path: req.worktree_path,
            profile_id,
            generation: 1,
            url: valid_url.clone(),
            title: None,
            loading: false,
            can_go_back: false,
            can_go_forward: false,
            zoom_factor,
            load_error: None,
            load_error_code: None,
            failed_url: None,
            private_profile_degraded: false,
            visible,
            bounds: req.bounds,
            automation_targets: HashMap::new(),
            remote_targets: HashMap::new(),
            instance_id: uuid.clone(),
            viewport_revision: 1,
            remote_snapshot_id: None,
            map_revision: 0,
            creation_sequence,
            trusted_bridge: TrustedBridgeKind::Unavailable,
            engine: BrowserEngine::Chromium,
            history: vec![valid_url],
            history_index: 0,
            native_history_flags: false,
            load_committed: false,
            superseded_url: None,
        };

        let state = browser_state(&session);
        slot.insert(session);
        Ok(state)
    }

    pub fn get_state(&self, browser_id: &str) -> Result<BrowserState, BrowserError> {
        let guard = self.sessions.read();
        let s = guard
            .get(browser_id)
            .ok_or_else(|| BrowserError::NotFound(browser_id.to_string()))?;
        Ok(browser_state(s))
    }

    pub fn get_bounds(&self, browser_id: &str) -> Result<Option<LogicalRect>, BrowserError> {
        let guard = self.sessions.read();
        let s = guard
            .get(browser_id)
            .ok_or_else(|| BrowserError::NotFound(browser_id.to_string()))?;
        Ok(s.bounds.clone())
    }

    /// Records the engine that draws this tab; set right after creation.
    pub fn set_engine(
        &self,
        browser_id: &str,
        engine: BrowserEngine,
    ) -> Result<BrowserState, BrowserError> {
        let mut guard = self.sessions.write();
        let s = guard
            .get_mut(browser_id)
            .ok_or_else(|| BrowserError::NotFound(browser_id.to_string()))?;
        s.engine = engine;
        Ok(browser_state(s))
    }

    pub fn is_visible(&self, browser_id: &str) -> Result<bool, BrowserError> {
        let guard = self.sessions.read();
        let s = guard
            .get(browser_id)
            .ok_or_else(|| BrowserError::NotFound(browser_id.to_string()))?;
        Ok(s.visible)
    }

    pub fn get_webview_label(&self, browser_id: &str) -> Result<String, BrowserError> {
        let guard = self.sessions.read();
        guard
            .get(browser_id)
            .map(|session| session.webview_label.clone())
            .ok_or_else(|| BrowserError::NotFound(browser_id.to_string()))
    }

    /// The tab's recorded addresses, oldest first (newest last); empty for an unknown tab.
    pub fn history_snapshot(&self, browser_id: &str) -> Vec<String> {
        self.sessions
            .read()
            .get(browser_id)
            .map(|session| session.history.clone())
            .unwrap_or_default()
    }

    pub fn webview_labels_for_profile(&self, profile_id: &BrowserProfileId) -> Vec<String> {
        self.sessions
            .read()
            .values()
            .filter(|session| &session.profile_id == profile_id)
            .map(|session| session.webview_label.clone())
            .collect()
    }

    pub fn update_url(&self, browser_id: &str, new_url: &str) -> Result<String, BrowserError> {
        self.update_url_with_context(
            browser_id,
            new_url,
            crate::browser::security::BrowserSecurityContext::Local,
        )
    }

    /// Validates `new_url` under `context` (remote callers must pass
    /// `BrowserSecurityContext::Remote`) and records it as the session's URL.
    pub fn update_url_with_context(
        &self,
        browser_id: &str,
        new_url: &str,
        context: crate::browser::security::BrowserSecurityContext,
    ) -> Result<String, BrowserError> {
        let valid_url = crate::browser::security::validate_url_with_context(new_url, context)?;
        let mut guard = self.sessions.write();
        let s = guard
            .get_mut(browser_id)
            .ok_or_else(|| BrowserError::NotFound(browser_id.to_string()))?;
        self.begin_url_load(s, browser_id, &valid_url);
        Ok(valid_url)
    }

    /// Starts the load of `valid_url` as a new document of its own generation.
    fn begin_url_load(&self, s: &mut ManagedBrowserSession, browser_id: &str, valid_url: &str) {
        if s.url != valid_url {
            push_history_url(s, valid_url);
            s.url = valid_url.to_string();
        }
        s.generation += 1;
        s.automation_targets.clear();
        s.remote_targets.clear();
        s.remote_snapshot_id = None;
        s.loading = true;
        s.load_committed = false;
        s.load_error = None;
        s.load_error_code = None;
        s.failed_url = None;
        s.superseded_url = None;
        self.arm_load_watchdog(browser_id, s.generation);
        self.cancel_tab_challenges(browser_id);
    }

    /// Starts the load of `url` (a navigation queued while the engine opened the tab at
    /// `superseded_url`) and, under the same lock, marks the opened page's late events as stale
    /// (see [`Self::drops_superseded_engine_event`]).
    pub fn begin_superseding_load(
        &self,
        browser_id: &str,
        url: &str,
        superseded_url: &str,
    ) -> Result<BrowserState, BrowserError> {
        let valid_url = crate::browser::security::validate_url_with_context(
            url,
            crate::browser::security::BrowserSecurityContext::Local,
        )?;
        let mut guard = self.sessions.write();
        let s = guard
            .get_mut(browser_id)
            .ok_or_else(|| BrowserError::NotFound(browser_id.to_string()))?;
        self.begin_url_load(s, browser_id, &valid_url);
        s.superseded_url = Some(superseded_url.to_string());
        Ok(browser_state(s))
    }

    /// Whether an engine event of a tab belongs to the page a queued navigation replaced, and so
    /// must be dropped. While the guard is set, that page's address and its load end are dropped:
    /// a load end whose main-frame URL is that page's, or one with no URL (an engine that predates
    /// the field sends none). A load end at any other URL is the queued page's and is
    /// kept. The queued page's first event ends the guard: another address, a load start
    /// (Chromium keeps a load running through a navigation that interrupts it), or a kept load
    /// end. The dropped load end ends it too, so at most one is lost.
    pub fn drops_superseded_engine_event(
        &self,
        browser_id: &str,
        event: EngineLoadEvent<'_>,
    ) -> bool {
        let mut guard = self.sessions.write();
        let Some(s) = guard.get_mut(browser_id) else {
            return false;
        };
        let Some(superseded) = s.superseded_url.as_deref() else {
            return false;
        };
        let drop = match event {
            EngineLoadEvent::Address(address) => address == superseded,
            EngineLoadEvent::Started => false,
            EngineLoadEvent::Finished(url) => url.is_none_or(|url| url == superseded),
        };
        if !matches!(event, EngineLoadEvent::Address(address) if address == superseded) {
            s.superseded_url = None;
        }
        drop
    }

    /// Ends the guard [`Self::begin_superseding_load`] set: the queued navigation never reached
    /// the engine, so the page it would have replaced is still the engine's and its events count.
    pub fn end_superseding(&self, browser_id: &str) {
        if let Some(s) = self.sessions.write().get_mut(browser_id) {
            s.superseded_url = None;
        }
    }

    /// Rolls back a navigation that turned into a download: the engine never committed it, so the
    /// page (and its URL) is still the previous one, and no load event will ever clear `loading`.
    /// Only a session whose current URL is `url` is touched. Returns the restored state, if any.
    pub fn abandon_navigation_to(&self, browser_id: &str, url: &str) -> Option<BrowserState> {
        let mut guard = self.sessions.write();
        let s = guard.get_mut(browser_id)?;
        if s.url != url {
            return None;
        }
        if s.history_index > 0
            && s.history
                .get(s.history_index)
                .is_some_and(|entry| entry == url)
        {
            s.history.remove(s.history_index);
            s.history_index -= 1;
            s.url = s.history[s.history_index].clone();
        }
        s.loading = false;
        sync_history_flags(s);
        Some(browser_state(s))
    }

    /// The address a Reload must load again when the tab's last load failed, or `None` when a
    /// plain engine reload is right. A load that fails before it commits (refused, DNS, TLS,
    /// timeout) leaves the engine on the previous document, so its own reload would load that
    /// page again instead of the one the error panel names. That is the address the engine
    /// reported with the failure (a load the page started never changed `url`), else `url`.
    pub fn failed_load_url(&self, browser_id: &str) -> Result<Option<String>, BrowserError> {
        let guard = self.sessions.read();
        let s = guard
            .get(browser_id)
            .ok_or_else(|| BrowserError::NotFound(browser_id.to_string()))?;
        let failed = !s.loading && (s.load_error.is_some() || s.load_error_code.is_some());
        Ok(failed.then(|| s.failed_url.clone().unwrap_or_else(|| s.url.clone())))
    }

    pub fn begin_reload(&self, browser_id: &str) -> Result<BrowserState, BrowserError> {
        let mut guard = self.sessions.write();
        let s = guard
            .get_mut(browser_id)
            .ok_or_else(|| BrowserError::NotFound(browser_id.to_string()))?;
        s.generation += 1;
        s.automation_targets.clear();
        s.remote_targets.clear();
        s.remote_snapshot_id = None;
        s.loading = true;
        s.load_committed = false;
        s.load_error = None;
        s.load_error_code = None;
        s.failed_url = None;
        // A new load of its own: a guard over a page a queued navigation replaced no longer holds.
        s.superseded_url = None;
        self.arm_load_watchdog(browser_id, s.generation);
        self.cancel_tab_challenges(browser_id);
        sync_history_flags(s);
        Ok(browser_state(s))
    }

    pub fn begin_history_navigation(
        &self,
        browser_id: &str,
        forward: bool,
    ) -> Result<BrowserState, BrowserError> {
        self.begin_history_dispatch(browser_id, forward)
            .map(|(state, _dispatch)| state)
    }

    /// Like `begin_history_navigation`, plus whether the platform history call
    /// (`goBack()`/`history.back()`) must be dispatched. Dispatch is reported
    /// separately from `loading`: off macOS an engine-only entry is dispatched
    /// without a pending load, because a no-op `history.back()` fires no event
    /// that would ever clear one.
    pub fn begin_history_dispatch(
        &self,
        browser_id: &str,
        forward: bool,
    ) -> Result<(BrowserState, bool), BrowserError> {
        let started = self.begin_history_dispatch_with_engine_fallback(
            browser_id,
            forward,
            cfg!(not(target_os = "macos")),
        )?;
        // A dispatched move leaves the document a challenge was raised for.
        if started.1 {
            self.cancel_tab_challenges(browser_id);
        }
        Ok(started)
    }

    /// `engine_resolves_unrecorded_history`: whether the platform dispatch
    /// (`history.back()`/`history.forward()` off macOS) must run even when the
    /// shadow vector has no entry in that direction. Same-document navigations
    /// (`pushState`, fragments) never reach the vector, so without native
    /// history flags only the engine knows whether the move is possible.
    fn begin_history_dispatch_with_engine_fallback(
        &self,
        browser_id: &str,
        forward: bool,
        engine_resolves_unrecorded_history: bool,
    ) -> Result<(BrowserState, bool), BrowserError> {
        let mut guard = self.sessions.write();
        let s = guard
            .get_mut(browser_id)
            .ok_or_else(|| BrowserError::NotFound(browser_id.to_string()))?;

        if s.native_history_flags {
            // The engine already decided whether this move is possible. Guessing
            // from the shadow vector here used to abort the navigation before the
            // platform code could run `goBack()`, which stranded every entry the
            // vector never saw. The real URL arrives with the load callback, so
            // nothing is updated optimistically.
            let can_navigate = if forward {
                s.can_go_forward
            } else {
                s.can_go_back
            };
            if !can_navigate {
                s.loading = false;
                return Ok((browser_state(s), false));
            }
            // Same-URL history entries can replace the document/state without
            // a URL change. Invalidate the snapshot when dispatch begins.
            s.generation += 1;
            s.automation_targets.clear();
            s.remote_targets.clear();
            s.remote_snapshot_id = None;
            s.loading = true;
            s.load_committed = false;
            s.load_error = None;
            s.load_error_code = None;
            s.failed_url = None;
            s.superseded_url = None;
            return Ok((browser_state(s), true));
        }

        let next_index = if forward {
            (s.history_index + 1 < s.history.len()).then_some(s.history_index + 1)
        } else {
            s.history_index.checked_sub(1)
        };

        let Some(next_index) = next_index else {
            s.loading = false;
            sync_history_flags(s);
            if !engine_resolves_unrecorded_history {
                return Ok((browser_state(s), false));
            }
            // pushState/fragment entries never reach the shadow vector, so only the
            // engine knows whether this move exists. Dispatch it without guessing a
            // URL; a real move reports its URL through the bridge. The snapshot is
            // invalidated because the document state may change in place.
            s.generation += 1;
            s.automation_targets.clear();
            s.remote_targets.clear();
            s.remote_snapshot_id = None;
            s.superseded_url = None;
            return Ok((browser_state(s), true));
        };

        s.history_index = next_index;
        s.url = s.history[next_index].clone();
        s.generation += 1;
        s.automation_targets.clear();
        s.remote_targets.clear();
        s.remote_snapshot_id = None;
        s.loading = true;
        s.load_committed = false;
        s.load_error = None;
        s.load_error_code = None;
        s.failed_url = None;
        s.superseded_url = None;
        sync_history_flags(s);
        Ok((browser_state(s), true))
    }

    pub fn cancel_history_navigation(
        &self,
        browser_id: &str,
        forward: bool,
    ) -> Result<BrowserState, BrowserError> {
        let mut guard = self.sessions.write();
        let s = guard
            .get_mut(browser_id)
            .ok_or_else(|| BrowserError::NotFound(browser_id.to_string()))?;
        if s.native_history_flags {
            // Nothing was moved optimistically under engine-owned history, so the
            // cancel path only has to clear the pending load.
            s.loading = false;
            return Ok(browser_state(s));
        }

        let restored_index = if forward {
            s.history_index.checked_sub(1)
        } else {
            (s.history_index + 1 < s.history.len()).then_some(s.history_index + 1)
        };
        if let Some(index) = restored_index {
            s.history_index = index;
            s.url = s.history[index].clone();
        }
        s.loading = false;
        sync_history_flags(s);
        Ok(browser_state(s))
    }

    /// An engine tab started loading a main-frame document: a reload, a history move, a form
    /// post or a navigation the engine began on its own, possibly to the same URL. Unless a
    /// load is already pending (`begin_reload`, `update_url` or a history dispatch already
    /// invalidated the document), refs observed on the previous document become stale.
    pub fn begin_engine_load(
        &self,
        browser_id: &str,
        can_go_back: bool,
        can_go_forward: bool,
    ) -> Result<BrowserState, BrowserError> {
        let mut guard = self.sessions.write();
        let s = guard
            .get_mut(browser_id)
            .ok_or_else(|| BrowserError::NotFound(browser_id.to_string()))?;
        if !s.loading {
            s.generation += 1;
            s.automation_targets.clear();
            s.remote_targets.clear();
            s.remote_snapshot_id = None;
            s.loading = true;
            s.load_error = None;
            s.load_error_code = None;
            s.failed_url = None;
        }
        // The engine has the load in hand and reports its own network failures and timeouts,
        // so the watchdog never cuts off a slow Chromium page.
        s.load_committed = true;
        s.can_go_back = can_go_back;
        s.can_go_forward = can_go_forward;
        s.native_history_flags = true;
        Ok(browser_state(s))
    }

    pub fn set_bounds(&self, browser_id: &str, bounds: LogicalRect) -> Result<(), BrowserError> {
        if !bounds.is_valid() {
            return Err(BrowserError::InvalidBounds);
        }
        let mut guard = self.sessions.write();
        let s = guard
            .get_mut(browser_id)
            .ok_or_else(|| BrowserError::NotFound(browser_id.to_string()))?;
        s.bounds = Some(bounds);
        s.viewport_revision += 1;
        Ok(())
    }

    pub fn record_automation_targets(
        &self,
        browser_id: &str,
        generation: u64,
        targets: Vec<BrowserAutomationTarget>,
    ) -> Result<(), BrowserError> {
        let mut guard = self.sessions.write();
        let session = guard
            .get_mut(browser_id)
            .ok_or_else(|| BrowserError::NotFound(browser_id.to_string()))?;
        if session.generation != generation {
            return Err(BrowserError::AutomationSnapshotStale);
        }
        session.automation_targets = targets
            .into_iter()
            .map(|target| (target.reference, target.selector))
            .collect();
        Ok(())
    }

    pub fn automation_target(
        &self,
        browser_id: &str,
        generation: u64,
        reference: &str,
    ) -> Result<String, BrowserError> {
        let guard = self.sessions.read();
        let session = guard
            .get(browser_id)
            .ok_or_else(|| BrowserError::NotFound(browser_id.to_string()))?;
        if session.generation != generation {
            return Err(BrowserError::AutomationSnapshotStale);
        }
        session
            .automation_targets
            .get(reference)
            .cloned()
            .ok_or_else(|| BrowserError::AutomationTargetNotFound(reference.to_string()))
    }

    /// Records what an agent observe issued: each ref with the fingerprint (tag, role, name)
    /// its node had. Shares the per-generation automation map, so navigation clears it.
    pub fn record_observed_refs(
        &self,
        browser_id: &str,
        generation: u64,
        refs: Vec<(String, String)>,
    ) -> Result<(), BrowserError> {
        self.record_automation_targets(
            browser_id,
            generation,
            refs.into_iter()
                .map(|(reference, fingerprint)| BrowserAutomationTarget {
                    reference,
                    selector: fingerprint,
                })
                .collect(),
        )
    }

    /// The fingerprint the current generation's observe recorded for `reference`.
    pub fn observed_ref(
        &self,
        browser_id: &str,
        generation: u64,
        reference: &str,
    ) -> Result<String, BrowserError> {
        self.automation_target(browser_id, generation, reference)
    }

    pub fn assert_automation_generation(
        &self,
        browser_id: &str,
        generation: u64,
    ) -> Result<(), BrowserError> {
        let current = self.get_state(browser_id)?;
        if current.generation != generation {
            return Err(BrowserError::AutomationSnapshotStale);
        }
        Ok(())
    }

    /// The registered session's [`BrowserState::session_sequence`], if `browser_id` has one.
    pub fn session_sequence(&self, browser_id: &str) -> Option<u64> {
        self.sessions
            .read()
            .get(browser_id)
            .map(|s| s.creation_sequence)
    }

    pub fn get_instance_id(&self, browser_id: &str) -> Result<String, BrowserError> {
        let guard = self.sessions.read();
        let s = guard
            .get(browser_id)
            .ok_or_else(|| BrowserError::NotFound(browser_id.to_string()))?;
        Ok(s.instance_id.clone())
    }

    pub fn get_viewport_revision(&self, browser_id: &str) -> Result<u64, BrowserError> {
        let guard = self.sessions.read();
        let s = guard
            .get(browser_id)
            .ok_or_else(|| BrowserError::NotFound(browser_id.to_string()))?;
        Ok(s.viewport_revision)
    }

    pub fn record_remote_snapshot(
        &self,
        browser_id: &str,
        generation: u64,
        targets: Vec<BrowserAutomationTarget>,
    ) -> Result<(String, u64), BrowserError> {
        let mut guard = self.sessions.write();
        let session = guard
            .get_mut(browser_id)
            .ok_or_else(|| BrowserError::NotFound(browser_id.to_string()))?;
        if session.generation != generation {
            return Err(BrowserError::AutomationSnapshotStale);
        }
        let fresh_snapshot_id = Uuid::new_v4().to_string();
        session.remote_snapshot_id = Some(fresh_snapshot_id.clone());
        session.map_revision += 1;
        session.remote_targets = targets
            .into_iter()
            .map(|target| (target.reference, target.selector))
            .collect();
        Ok((fresh_snapshot_id, session.map_revision))
    }

    pub fn verify_remote_target(
        &self,
        browser_id: &str,
        snapshot_id: &str,
        map_revision: u64,
        reference: &str,
    ) -> Result<String, BrowserError> {
        let guard = self.sessions.read();
        let session = guard
            .get(browser_id)
            .ok_or_else(|| BrowserError::NotFound(browser_id.to_string()))?;
        if snapshot_id.trim().is_empty()
            || session.remote_snapshot_id.as_deref() != Some(snapshot_id)
            || session.map_revision != map_revision
        {
            return Err(BrowserError::AutomationSnapshotStale);
        }
        session
            .remote_targets
            .get(reference)
            .cloned()
            .ok_or_else(|| BrowserError::AutomationTargetNotFound(reference.to_string()))
    }

    pub fn get_geometry(
        &self,
        browser_id: &str,
    ) -> Result<(Option<LogicalRect>, f64, u64), BrowserError> {
        let guard = self.sessions.read();
        let s = guard
            .get(browser_id)
            .ok_or_else(|| BrowserError::NotFound(browser_id.to_string()))?;
        Ok((s.bounds.clone(), s.zoom_factor, s.viewport_revision))
    }

    pub fn get_identity_snapshot(
        &self,
        browser_id: &str,
    ) -> Result<(BrowserState, String, Option<LogicalRect>, u64), BrowserError> {
        let guard = self.sessions.read();
        let s = guard
            .get(browser_id)
            .ok_or_else(|| BrowserError::NotFound(browser_id.to_string()))?;
        Ok((
            browser_state(s),
            s.instance_id.clone(),
            s.bounds.clone(),
            s.viewport_revision,
        ))
    }

    pub fn set_visible(&self, browser_id: &str, visible: bool) -> Result<(), BrowserError> {
        let mut guard = self.sessions.write();
        let s = guard
            .get_mut(browser_id)
            .ok_or_else(|| BrowserError::NotFound(browser_id.to_string()))?;
        s.visible = visible;
        drop(guard);
        browser_visibility_changed().notify_waiters();
        Ok(())
    }

    /// Whether the tab's webview is currently hidden (the frontend's last `set_visible` for it).
    /// A tab with no recorded state is treated as shown, so the visibility wait never parks on a
    /// tab the frontend has not touched.
    pub fn is_hidden(&self, browser_id: &str) -> bool {
        self.sessions
            .read()
            .get(browser_id)
            .is_some_and(|session| !session.visible)
    }

    pub fn set_zoom(&self, browser_id: &str, zoom: f64) -> Result<f64, BrowserError> {
        let clamped = zoom.clamp(0.25, 5.0);
        let mut guard = self.sessions.write();
        let s = guard
            .get_mut(browser_id)
            .ok_or_else(|| BrowserError::NotFound(browser_id.to_string()))?;
        s.zoom_factor = clamped;
        s.viewport_revision += 1;
        Ok(clamped)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_navigation_state(
        &self,
        browser_id: &str,
        url: Option<String>,
        title: Option<String>,
        loading: Option<bool>,
        can_go_back: Option<bool>,
        can_go_forward: Option<bool>,
        error: Option<String>,
    ) -> Result<BrowserState, BrowserError> {
        let mut guard = self.sessions.write();
        let s = guard
            .get_mut(browser_id)
            .ok_or_else(|| BrowserError::NotFound(browser_id.to_string()))?;

        if let Some(u) = url {
            if s.url != u {
                push_history_url(s, &u);
                s.url = u;
                s.generation += 1;
                s.automation_targets.clear();
                s.remote_targets.clear();
                s.remote_snapshot_id = None;
                s.map_revision += 1;
                s.load_error = None;
                s.load_error_code = None;
                s.failed_url = None;
            }
        }
        if let Some(t) = title {
            s.title = Some(t);
        }
        if let Some(l) = loading {
            s.loading = l;
            if l {
                // A committed document replaces whatever failed before it.
                s.load_committed = true;
                s.load_error = None;
                s.load_error_code = None;
                s.failed_url = None;
            }
        }
        if let Some(error) = error {
            s.load_error = Some(error);
        } else if loading == Some(false) && s.load_error_code.is_none() {
            // A native failure report (it carries a code) outlives the load-finished event
            // WebKitGTK and WebView2 send after it; the next load start clears it.
            s.load_error = None;
        }
        if let Some(value) = can_go_back {
            s.can_go_back = value;
            s.native_history_flags = true;
        }
        if let Some(value) = can_go_forward {
            s.can_go_forward = value;
            s.native_history_flags = true;
        }
        sync_history_flags(s);

        Ok(browser_state(s))
    }

    pub fn has_sessions(&self) -> bool {
        !self.sessions.read().is_empty()
    }

    pub fn remove_session(&self, browser_id: &str) -> Option<ManagedBrowserSession> {
        self.remove_session_unless_newer(browser_id, None)
            .unwrap_or(None)
    }

    /// Removes `browser_id`'s session unless the one registered now is newer than `sequence`
    /// (its [`BrowserState::session_sequence`]): a close sent for an older session must not end
    /// one created again under the same id. `Err` carries the newer session's sequence; `None`
    /// removes whatever is registered.
    pub fn remove_session_unless_newer(
        &self,
        browser_id: &str,
        sequence: Option<u64>,
    ) -> Result<Option<ManagedBrowserSession>, u64> {
        let removed = {
            let mut sessions = self.sessions.write();
            let live = sessions.get(browser_id).map(|s| s.creation_sequence);
            if let (Some(expected), Some(live)) = (sequence, live) {
                if live > expected {
                    return Err(live);
                }
            }
            let removed = sessions.remove(browser_id);
            if let Some(session) = removed.as_ref() {
                let store_open = sessions
                    .values()
                    .any(|s| s.engine == session.engine && s.profile_id == session.profile_id);
                if !store_open {
                    crate::browser::certificate_overrides::end_session(
                        session.engine,
                        &session.profile_id,
                    );
                }
            }
            removed
        };
        {
            let mut bridge = self.bridge.lock();
            bridge.armed_pick_tokens.remove(browser_id);
            bridge.consumed_pick_tokens.remove(browser_id);
            bridge.native_user_initiated.remove(browser_id);
            bridge.guest_views.remove(browser_id);
            bridge.popup_opens.remove(browser_id);
            bridge.popup_claims.remove(browser_id);
            bridge.pending_offers.remove(browser_id);
            bridge.scripted_opens.remove(browser_id);
            for state in bridge.page_focus.values_mut() {
                if state.focused_page.as_deref() == Some(browser_id) {
                    state.focused_page = None;
                }
                state.suppressed_until.remove(browser_id);
            }
            bridge.page_focus.retain(|_, state| {
                state.focused_page.is_some() || !state.suppressed_until.is_empty()
            });
        }
        #[cfg(all(feature = "desktop", target_os = "windows"))]
        if let Some(session) = removed.as_ref() {
            crate::browser::bridge::worlds::forget_webview(&session.webview_label);
        }
        Ok(removed)
    }

    /// Host-side popup cap: records and admits an open for `opener` at `now` unless it
    /// already opened POPUP_RATE_CAP popups within POPUP_RATE_WINDOW.
    pub fn admit_popup_open(&self, opener: &str, now: Instant) -> bool {
        let mut bridge = self.bridge.lock();
        let opens = bridge.popup_opens.entry(opener.to_string()).or_default();
        opens.retain(|at| {
            now.checked_duration_since(*at)
                .is_none_or(|age| age < POPUP_RATE_WINDOW)
        });
        if opens.len() >= POPUP_RATE_CAP {
            return false;
        }
        opens.push(now);
        true
    }

    /// Claims the broker's popupOpen click for `url` at `now`. When the native request already
    /// opened the same URL within the activation window, that claim is taken and its tab is
    /// returned: this arrival is the duplicate and only binds its handle to that tab. The check
    /// and the record share one lock, so exactly one of the two arrivals opens the click.
    pub fn claim_broker_popup(
        &self,
        browser_id: &str,
        url: &str,
        now: Instant,
    ) -> BrokerPopupClaim {
        let mut bridge = self.bridge.lock();
        let claims = bridge
            .popup_claims
            .entry(browser_id.to_string())
            .or_default();
        if let Some(PopupClaimant::Native { tab }) = take_popup_claim_in(claims, url, true, now) {
            return BrokerPopupClaim::OpenedNatively { tab };
        }
        push_popup_claim(claims, PopupClaimant::Broker, url, now);
        BrokerPopupClaim::Claimed
    }

    /// Claims the native new-window click for `url` that is about to open as tab `tab`.
    /// Returns false when the broker claimed the same URL within the activation window: that
    /// claim is taken and this arrival is the duplicate to drop. One lock, as above.
    pub fn claim_native_popup(&self, browser_id: &str, url: &str, tab: &str, now: Instant) -> bool {
        let mut bridge = self.bridge.lock();
        let claims = bridge
            .popup_claims
            .entry(browser_id.to_string())
            .or_default();
        if take_popup_claim_in(claims, url, false, now).is_some() {
            return false;
        }
        push_popup_claim(
            claims,
            PopupClaimant::Native {
                tab: tab.to_string(),
            },
            url,
            now,
        );
        true
    }

    /// Takes the broker's claim on `url` without recording one, for a native request that
    /// opens nothing itself. Returns whether the broker already opened this click.
    pub fn take_broker_popup_claim(&self, browser_id: &str, url: &str, now: Instant) -> bool {
        self.bridge
            .lock()
            .popup_claims
            .get_mut(browser_id)
            .is_some_and(|claims| take_popup_claim_in(claims, url, false, now).is_some())
    }

    /// Drops the native claim for tab `tab` when that tab will not be created after all (the
    /// popup cap refused it, or no window creates it), so a later broker popupOpen for the
    /// click opens its own tab instead of binding to one that never exists.
    pub fn release_native_popup_claim(&self, browser_id: &str, tab: &str) {
        if let Some(claims) = self.bridge.lock().popup_claims.get_mut(browser_id) {
            claims.retain(|claim| !matches!(&claim.claimant, PopupClaimant::Native { tab: claimed } if claimed == tab));
        }
    }

    /// Records that native new-window tab `tab` must not be created: its page handle closed
    /// before the UI's create arrived, so the create is refused instead of landing a plain tab.
    pub fn mark_closed_before_create(&self, tab: &str) {
        let mut bridge = self.bridge.lock();
        if bridge.closed_before_create.iter().any(|id| id == tab) {
            return;
        }
        if bridge.closed_before_create.len() >= 4 * POPUP_RATE_CAP {
            bridge.closed_before_create.remove(0);
        }
        bridge.closed_before_create.push(tab.to_string());
    }

    /// Takes the closed-before-create mark for `tab`; true means its create must be refused.
    pub fn take_closed_before_create(&self, tab: &str) -> bool {
        let mut bridge = self.bridge.lock();
        match bridge.closed_before_create.iter().position(|id| id == tab) {
            Some(index) => {
                bridge.closed_before_create.remove(index);
                true
            }
            None => false,
        }
    }

    /// Records that the tab's page called window.open for `url` and the shim is about to run the
    /// engine's own open (Windows), so the native new-window request that follows is scripted.
    pub fn note_scripted_open(&self, browser_id: &str, url: &str, now: Instant) {
        let mut bridge = self.bridge.lock();
        let notes = bridge
            .scripted_opens
            .entry(browser_id.to_string())
            .or_default();
        notes.retain(|(_, at)| {
            now.checked_duration_since(*at)
                .is_none_or(|age| age <= SCRIPTED_OPEN_TTL)
        });
        notes.push((url.to_string(), now));
        if notes.len() > 2 * POPUP_RATE_CAP {
            notes.remove(0);
        }
    }

    /// Takes a scripted-open note for `url` recorded within [`SCRIPTED_OPEN_TTL`]. Only a native
    /// request that takes one is a page's window.open; a context-menu "open in new window",
    /// shift-click or iframe `_blank` link finds none.
    pub fn take_scripted_open(&self, browser_id: &str, url: &str, now: Instant) -> bool {
        let mut bridge = self.bridge.lock();
        let Some(notes) = bridge.scripted_opens.get_mut(browser_id) else {
            return false;
        };
        notes.retain(|(_, at)| {
            now.checked_duration_since(*at)
                .is_none_or(|age| age <= SCRIPTED_OPEN_TTL)
        });
        match notes.iter().position(|(seen, _)| seen == url) {
            Some(index) => {
                notes.remove(index);
                true
            }
            None => false,
        }
    }

    /// Records `url` as the tab's pending offer unless one is already up. Returns whether it
    /// was recorded: the UI shows one prompt per tab, so a later offer must not replace the
    /// link the prompt on screen names.
    pub fn offer_new_window(&self, browser_id: &str, url: &str) -> bool {
        let mut bridge = self.bridge.lock();
        if bridge.pending_offers.contains_key(browser_id) {
            return false;
        }
        bridge
            .pending_offers
            .insert(browser_id.to_string(), url.to_string());
        true
    }

    /// Takes the tab's pending offer when it is exactly `url`.
    pub fn take_new_window_offer(&self, browser_id: &str, url: &str) -> bool {
        let mut bridge = self.bridge.lock();
        if bridge
            .pending_offers
            .get(browser_id)
            .is_some_and(|pending| pending == url)
        {
            bridge.pending_offers.remove(browser_id);
            true
        } else {
            false
        }
    }

    /// Records the channel kind the platform install achieved for this tab.
    pub fn set_trusted_bridge(
        &self,
        browser_id: &str,
        kind: TrustedBridgeKind,
    ) -> Result<BrowserState, BrowserError> {
        let (state, changed) = {
            let mut guard = self.sessions.write();
            let s = guard
                .get_mut(browser_id)
                .ok_or_else(|| BrowserError::NotFound(browser_id.to_string()))?;
            let changed = s.trusted_bridge != kind;
            s.trusted_bridge = kind;
            (browser_state(s), changed)
        };
        // The pick capability depends on this kind and it can change long after creation
        // (Windows upgrades it from the async leak probe), so the UI must hear about it.
        if changed {
            self.notify_state(&state);
        }
        Ok(state)
    }

    /// Arms a fresh one-time pick token for this tab, replacing any earlier one.
    pub fn arm_pick_token(&self, browser_id: &str) -> String {
        let token = Uuid::new_v4().to_string();
        let mut bridge = self.bridge.lock();
        bridge.consumed_pick_tokens.remove(browser_id);
        bridge
            .armed_pick_tokens
            .insert(browser_id.to_string(), token.clone());
        token
    }

    pub fn armed_pick_token(&self, browser_id: &str) -> Option<String> {
        self.bridge
            .lock()
            .armed_pick_tokens
            .get(browser_id)
            .cloned()
    }

    /// Moves the armed token to consumed if it equals `token`. One arm yields one pick.
    pub fn consume_pick_token(&self, browser_id: &str, token: &str) -> bool {
        let mut bridge = self.bridge.lock();
        if bridge.armed_pick_tokens.get(browser_id).map(String::as_str) != Some(token) {
            return false;
        }
        bridge.armed_pick_tokens.remove(browser_id);
        bridge
            .consumed_pick_tokens
            .insert(browser_id.to_string(), token.to_string());
        true
    }

    /// Takes the consumed token for finish; None means no admitted pick is pending.
    pub fn take_consumed_pick_token(&self, browser_id: &str) -> Option<String> {
        self.bridge.lock().consumed_pick_tokens.remove(browser_id)
    }

    /// Drops both the armed and the consumed token (picker removed).
    pub fn clear_pick_tokens(&self, browser_id: &str) {
        let mut bridge = self.bridge.lock();
        bridge.armed_pick_tokens.remove(browser_id);
        bridge.consumed_pick_tokens.remove(browser_id);
    }

    /// Records a native user-initiated navigation or new-window request for `url`.
    /// Called only by platform code observing a native event (the Windows step), never
    /// with page-supplied data alone.
    pub fn record_native_user_initiated(&self, browser_id: &str, url: &str, at: Instant) {
        let mut bridge = self.bridge.lock();
        let ring = bridge
            .native_user_initiated
            .entry(browser_id.to_string())
            .or_default();
        ring.push((url.to_string(), at));
        if ring.len() > NATIVE_USER_INITIATED_CAP {
            let excess = ring.len() - NATIVE_USER_INITIATED_CAP;
            ring.drain(..excess);
        }
    }

    pub fn recent_native_user_initiated(&self, browser_id: &str) -> Vec<(String, Instant)> {
        self.bridge
            .lock()
            .native_user_initiated
            .get(browser_id)
            .cloned()
            .unwrap_or_default()
    }

    /// Registers the native guest view pointer (macOS WKWebView) for key attribution.
    /// Called from the platform install inside `with_webview`.
    pub fn register_guest_view(&self, browser_id: &str, ptr: usize) {
        self.bridge
            .lock()
            .guest_views
            .insert(browser_id.to_string(), ptr);
    }

    /// The browser whose registered guest view pointer is `ptr`.
    pub fn browser_for_guest_view(&self, ptr: usize) -> Option<String> {
        self.bridge
            .lock()
            .guest_views
            .iter()
            .find(|(_, registered)| **registered == ptr)
            .map(|(browser_id, _)| browser_id.clone())
    }

    /// Cheap pre-check for key monitors: no registered guest view means no guest focus.
    pub fn has_guest_views(&self) -> bool {
        !self.bridge.lock().guest_views.is_empty()
    }

    /// Marks an upcoming programmatic focus/creation/show transition on `browser_id` so the
    /// resulting OS focus callback does not bounce focus back to a pane the user did not click.
    pub fn begin_programmatic_page_focus(
        &self,
        window_label: Option<&str>,
        browser_id: &str,
        set_focused: bool,
    ) {
        self.begin_programmatic_page_focus_for(
            window_label,
            browser_id,
            PROGRAMMATIC_PAGE_FOCUS_SUPPRESSION,
            set_focused,
        );
    }

    pub fn begin_programmatic_page_focus_for(
        &self,
        window_label: Option<&str>,
        browser_id: &str,
        duration: Duration,
        set_focused: bool,
    ) {
        self.begin_programmatic_page_focus_at(
            window_label,
            browser_id,
            Instant::now() + duration,
            set_focused,
        );
    }

    pub(crate) fn begin_programmatic_page_focus_at(
        &self,
        window_label: Option<&str>,
        browser_id: &str,
        until: Instant,
        set_focused: bool,
    ) {
        if browser_id.trim().is_empty() {
            return;
        }
        let mut bridge = self.bridge.lock();
        let entry = bridge
            .page_focus
            .entry(window_label.unwrap_or_default().to_string())
            .or_default();
        let slot = entry
            .suppressed_until
            .entry(browser_id.to_string())
            .or_insert(until);
        if *slot < until {
            *slot = until;
        }
        if set_focused {
            entry.focused_page = Some(browser_id.to_string());
        }
    }

    /// Prepares for a mouse press inside `browser_id`: the next focus record counts as the user's.
    /// It drops a pending programmatic window, and also the current record, because AppKit does
    /// not report a page focused by code (a page created shown), so the record can be stale.
    pub fn expect_user_page_focus(&self, window_label: Option<&str>, browser_id: &str) {
        let mut bridge = self.bridge.lock();
        if let Some(entry) = bridge.page_focus.get_mut(window_label.unwrap_or_default()) {
            entry.suppressed_until.remove(browser_id);
            entry.focused_page = None;
        }
    }

    /// Records that native focus entered `browser_id` in `window_label`. Returns `true` only on
    /// an actual change that is not suppressed by a recent programmatic focus.
    pub fn record_user_page_focus(&self, window_label: Option<&str>, browser_id: &str) -> bool {
        self.record_user_page_focus_at(window_label, browser_id, Instant::now())
    }

    pub(crate) fn record_user_page_focus_at(
        &self,
        window_label: Option<&str>,
        browser_id: &str,
        now: Instant,
    ) -> bool {
        if browser_id.trim().is_empty() {
            return false;
        }
        let mut bridge = self.bridge.lock();
        let entry = bridge
            .page_focus
            .entry(window_label.unwrap_or_default().to_string())
            .or_default();
        entry.suppressed_until.retain(|_, deadline| *deadline > now);
        if entry.suppressed_until.contains_key(browser_id) {
            // Focus did move, only not by the user: a click back into the page focused before
            // must count as a change (a Chromium tab never reports losing focus).
            entry.focused_page = Some(browser_id.to_string());
            return false;
        }
        if entry.focused_page.as_deref() == Some(browser_id) {
            return false;
        }
        entry.focused_page = Some(browser_id.to_string());
        true
    }

    /// Clears the window's tracked focused page when native focus moves back to the app DOM or
    /// away from all guest pages, so clicking the same page again re-emits `browser_page_focused`.
    pub fn clear_user_page_focus(&self, window_label: Option<&str>) {
        let key = window_label.unwrap_or_default();
        let mut bridge = self.bridge.lock();
        if let Some(entry) = bridge.page_focus.get_mut(key) {
            entry.focused_page = None;
            if entry.suppressed_until.is_empty() {
                bridge.page_focus.remove(key);
            }
        }
    }

    /// Clears the window's tracked focused page only if `browser_id` is currently recorded as
    /// focused, so a delayed blur from an earlier pane cannot erase a newer pane's focus.
    pub fn clear_user_page_focus_if(&self, window_label: Option<&str>, browser_id: &str) {
        let key = window_label.unwrap_or_default();
        let mut bridge = self.bridge.lock();
        if let Some(entry) = bridge.page_focus.get_mut(key) {
            if entry.focused_page.as_deref() == Some(browser_id) {
                entry.focused_page = None;
                if entry.suppressed_until.is_empty() {
                    bridge.page_focus.remove(key);
                }
            }
        }
    }

    pub fn list_sessions(&self) -> Vec<BrowserSessionSummary> {
        let guard = self.sessions.read();
        order_sessions_by_creation(
            guard
                .values()
                .map(|s| {
                    (
                        s.creation_sequence,
                        BrowserSessionSummary {
                            browser_id: s.browser_id.clone(),
                            webview_label: s.webview_label.clone(),
                            workspace_id: s.workspace_id.clone(),
                            profile_id: s.profile_id.clone(),
                            url: s.url.clone(),
                            title: s.title.clone(),
                            visible: s.visible,
                            engine: s.engine,
                            zoom_factor: s.zoom_factor,
                            suspended: false,
                        },
                    )
                })
                .collect(),
        )
    }

    /// Replaces the tabs the UI holds without a session. An entry that cannot be restored (an
    /// invalid id or URL, a private tab, a repeated id) is dropped, so a lease never creates one.
    pub fn set_suspended(&self, tabs: Vec<SuspendedBrowser>) {
        let mut seen = std::collections::HashSet::new();
        let kept = tabs
            .into_iter()
            .filter_map(|mut tab| {
                tab.url = validate_url(&tab.url).ok()?;
                let restorable = is_valid_browser_id(&tab.browser_id)
                    && !tab
                        .profile
                        .as_ref()
                        .is_some_and(BrowserProfileId::is_private)
                    && seen.insert(tab.browser_id.clone());
                restorable.then_some(tab)
            })
            .take(MAX_SUSPENDED_TABS)
            .collect();
        *self.suspended.write() = kept;
    }

    /// The suspended tab `browser_id`, unless it has a session by now.
    pub fn suspended_tab(&self, browser_id: &str) -> Option<SuspendedBrowser> {
        if self.sessions.read().contains_key(browser_id) {
            return None;
        }
        self.suspended
            .read()
            .iter()
            .find(|tab| tab.browser_id == browser_id)
            .cloned()
    }

    /// Every tab `ferryx browser list` reports: the live sessions in creation order, then the
    /// suspended tabs that have no session (`suspended: true`).
    pub fn list_sessions_with_suspended(&self) -> Vec<BrowserSessionSummary> {
        let mut sessions = self.list_sessions();
        let suspended = self.suspended.read();
        let sessions_guard = self.sessions.read();
        sessions.extend(
            suspended
                .iter()
                .filter(|tab| !sessions_guard.contains_key(&tab.browser_id))
                .map(SuspendedBrowser::summary),
        );
        sessions
    }

    /// The page a tab shows: its session's URL, or the URL a suspended tab will open with.
    pub fn tab_url(&self, browser_id: &str) -> Option<String> {
        match self.get_state(browser_id) {
            Ok(state) => Some(state.url),
            Err(_) => self.suspended_tab(browser_id).map(|tab| tab.url),
        }
    }
}

/// Most suspended tabs the UI may report; a larger report keeps its first entries.
const MAX_SUSPENDED_TABS: usize = 1024;

/// Orders browser sessions by creation sequence.
///
/// `tab list` indices are the CLI's index space for `tab switch` and `tab close`, so they must be
/// stable between calls; a `HashMap` walk is not.
pub fn order_sessions_by_creation(
    sessions: Vec<(u64, BrowserSessionSummary)>,
) -> Vec<BrowserSessionSummary> {
    let mut ordered = sessions;
    ordered.sort_by_key(|(sequence, _)| *sequence);
    ordered.into_iter().map(|(_, session)| session).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tab created after a theme push gets the last appearance (ipc/browser.rs applies
    /// `manager.appearance()` at creation), including the system flag.
    #[test]
    fn the_last_pushed_appearance_is_kept_for_new_tabs() {
        let manager = BrowserManager::new();
        assert_eq!(manager.appearance(), None);
        let dark = BrowserAppearance {
            dark: true,
            system: false,
            background: Some("#101010".into()),
        };
        manager.set_appearance(dark.clone());
        assert_eq!(manager.appearance(), Some(dark));
        let system = BrowserAppearance {
            dark: false,
            system: true,
            background: None,
        };
        manager.set_appearance(system.clone());
        assert_eq!(manager.appearance(), Some(system));
    }

    #[test]
    fn a_navigation_that_became_a_download_restores_the_page_url() {
        let manager = BrowserManager::new();
        manager
            .register_session(create_request("download-a"))
            .unwrap();
        manager
            .update_url("download-a", "https://example.com/file.zip")
            .unwrap();
        let state = manager
            .abandon_navigation_to("download-a", "https://example.com/file.zip")
            .unwrap();
        assert_eq!(state.url, "https://example.com/");
        assert!(!state.loading);
        assert_eq!(
            manager.history_snapshot("download-a"),
            vec!["https://example.com/".to_string()]
        );
        assert!(manager
            .abandon_navigation_to("download-a", "https://example.com/other.zip")
            .is_none());
    }

    #[test]
    fn history_snapshot_lists_a_tab_addresses_oldest_first() {
        let manager = BrowserManager::new();
        manager
            .register_session(create_request("history-a"))
            .unwrap();
        manager
            .update_url("history-a", "https://accounts.google.com/")
            .unwrap();
        assert_eq!(
            manager.history_snapshot("history-a"),
            vec![
                "https://example.com/".to_string(),
                "https://accounts.google.com/".to_string()
            ]
        );
        assert!(manager.history_snapshot("history-missing").is_empty());
    }

    #[test]
    fn a_close_for_an_older_session_keeps_the_one_created_again_under_its_id() {
        let manager = BrowserManager::new();
        let old = manager
            .register_session(create_request("reborn-a"))
            .unwrap()
            .session_sequence;
        manager.remove_session("reborn-a");
        let new = manager
            .register_session(create_request("reborn-a"))
            .unwrap()
            .session_sequence;
        assert!(new > old);

        assert_eq!(
            manager
                .remove_session_unless_newer("reborn-a", Some(old))
                .err(),
            Some(new)
        );
        assert_eq!(
            manager.session_sequence("reborn-a"),
            Some(new),
            "the newer session is still live"
        );
        let removed = manager
            .remove_session_unless_newer("reborn-a", Some(new))
            .unwrap();
        assert_eq!(removed.map(|s| s.creation_sequence), Some(new));
        assert!(manager
            .remove_session_unless_newer("reborn-a", Some(new))
            .unwrap()
            .is_none());

        // A close without a sequence (an older UI) removes whatever is registered.
        manager
            .register_session(create_request("reborn-a"))
            .unwrap();
        assert!(manager
            .remove_session_unless_newer("reborn-a", None)
            .unwrap()
            .is_some());
    }

    #[test]
    fn identity_snapshot_reads_the_live_session_and_fails_after_close() {
        let manager = BrowserManager::new();
        manager
            .register_session(create_request("identity-a"))
            .unwrap();
        let bounds = LogicalRect {
            x: 1.0,
            y: 2.0,
            width: 300.0,
            height: 200.0,
        };
        manager.set_bounds("identity-a", bounds.clone()).unwrap();
        let (state, instance_id, snap_bounds, viewport_revision) =
            manager.get_identity_snapshot("identity-a").unwrap();
        assert_eq!(state.browser_id, "identity-a");
        assert_eq!(instance_id, manager.get_instance_id("identity-a").unwrap());
        assert!(!instance_id.is_empty());
        assert_eq!(snap_bounds, Some(bounds));
        assert_eq!(viewport_revision, 2);
        manager.remove_session("identity-a");
        assert!(matches!(
            manager.get_identity_snapshot("identity-a"),
            Err(BrowserError::NotFound(_))
        ));
    }

    #[test]
    fn shadow_history_is_capped_and_keeps_the_newest_entries() {
        let manager = BrowserManager::new();
        manager
            .register_session(create_request("history-cap"))
            .unwrap();
        for index in 0..(HISTORY_ENTRY_CAP + 25) {
            manager
                .update_url("history-cap", &format!("https://example.com/page-{index}"))
                .unwrap();
        }
        let guard = manager.sessions.read();
        let session = guard.get("history-cap").unwrap();
        assert_eq!(session.history.len(), HISTORY_ENTRY_CAP);
        assert_eq!(session.history_index, HISTORY_ENTRY_CAP - 1);
        assert_eq!(
            session.history.last().map(String::as_str),
            Some(format!("https://example.com/page-{}", HISTORY_ENTRY_CAP + 24).as_str())
        );
        assert!(session.can_go_back && !session.can_go_forward);
    }

    #[test]
    fn popup_opens_are_capped_per_opener_per_second() {
        let manager = BrowserManager::new();
        let start = Instant::now();
        for index in 0..POPUP_RATE_CAP {
            assert!(
                manager.admit_popup_open("opener-a", start),
                "open {index} must be admitted"
            );
        }
        assert!(!manager.admit_popup_open("opener-a", start));
        assert!(
            !manager.admit_popup_open("opener-a", start + std::time::Duration::from_millis(999))
        );
        // Another opener has its own budget.
        assert!(manager.admit_popup_open("opener-b", start));
        // Once the window has passed, opens are admitted again.
        assert!(manager.admit_popup_open("opener-a", start + POPUP_RATE_WINDOW));
        // Removing the session clears its budget.
        manager.remove_session("opener-b");
        for _ in 0..POPUP_RATE_CAP {
            assert!(manager.admit_popup_open("opener-b", start));
        }
    }

    #[test]
    fn popup_claims_drop_whichever_side_arrives_second() {
        use BrokerPopupClaim::{Claimed, OpenedNatively};
        let manager = BrowserManager::new();
        let start = Instant::now();
        let x = "https://a.test/x";
        let native = |tab: &str| OpenedNatively {
            tab: tab.to_string(),
        };
        // Broker first: the native request for the same click is the duplicate.
        assert_eq!(manager.claim_broker_popup("tab-a", x, start), Claimed);
        assert!(!manager.claim_native_popup("tab-a", x, "pop-1", start));
        // That pair is spent; native first makes the broker popupOpen the duplicate, and the
        // broker learns the native tab so it can bind its handle there.
        assert!(manager.claim_native_popup("tab-a", x, "pop-2", start));
        assert_eq!(
            manager.claim_broker_popup("tab-a", x, start),
            native("pop-2")
        );
        // A native request that opens nothing only takes a broker claim, never records one.
        assert!(!manager.take_broker_popup_claim("tab-a", x, start));
        assert_eq!(manager.claim_broker_popup("tab-a", x, start), Claimed);
        assert!(manager.take_broker_popup_claim("tab-a", x, start));
        assert_eq!(
            manager.claim_broker_popup("tab-a", x, start),
            Claimed,
            "the take recorded a claim"
        );
        assert!(manager.take_broker_popup_claim("tab-a", x, start));
        // A released native claim no longer makes the broker bind to a tab that never opens.
        assert!(manager.claim_native_popup("tab-a", x, "pop-r", start));
        manager.release_native_popup_claim("tab-a", "pop-other");
        manager.release_native_popup_claim("tab-b", "pop-r");
        manager.release_native_popup_claim("tab-a", "pop-r");
        assert_eq!(manager.claim_broker_popup("tab-a", x, start), Claimed);
        assert!(manager.take_broker_popup_claim("tab-a", x, start));
        // The same side twice is two clicks; another tab or URL never matches.
        assert_eq!(manager.claim_broker_popup("tab-a", x, start), Claimed);
        assert_eq!(manager.claim_broker_popup("tab-a", x, start), Claimed);
        assert!(manager.claim_native_popup("tab-b", x, "pop-3", start));
        assert!(manager.claim_native_popup("tab-a", "https://a.test/other", "pop-4", start));
        // A claim older than the activation window no longer matches.
        let late = start + Duration::from_millis(crate::browser::bridge::ACTIVATION_WINDOW_MS + 1);
        assert!(manager.claim_native_popup("tab-a", x, "pop-5", late));
        // Closing the tab drops its claims: the late native claim no longer matches.
        manager.remove_session("tab-a");
        assert_eq!(manager.claim_broker_popup("tab-a", x, late), Claimed);
    }

    #[test]
    fn the_first_pending_offer_wins_until_taken_or_the_tab_closes() {
        let manager = BrowserManager::new();
        assert!(manager.offer_new_window("offer-a", "mailto:a@b.test"));
        // A second offer while the prompt is up keeps the first link.
        assert!(!manager.offer_new_window("offer-a", "zoommtg://x"));
        assert!(!manager.take_new_window_offer("offer-a", "zoommtg://x"));
        assert!(manager.take_new_window_offer("offer-a", "mailto:a@b.test"));
        assert!(!manager.take_new_window_offer("offer-a", "mailto:a@b.test"));
        // Closing the tab clears its slot.
        assert!(manager.offer_new_window("offer-a", "mailto:a@b.test"));
        manager.remove_session("offer-a");
        assert!(!manager.take_new_window_offer("offer-a", "mailto:a@b.test"));
        assert!(manager.offer_new_window("offer-a", "tel:+1555"));
    }

    #[test]
    fn pick_tokens_are_one_time_and_cleared_with_the_session() {
        let manager = BrowserManager::new();
        let state = manager.register_session(create_request("pick-b")).unwrap();
        assert_eq!(state.trusted_bridge, TrustedBridgeKind::Unavailable);
        let token = manager.arm_pick_token("pick-b");
        assert_eq!(
            manager.armed_pick_token("pick-b").as_deref(),
            Some(token.as_str())
        );
        assert!(!manager.consume_pick_token("pick-b", "guess"));
        assert!(manager.consume_pick_token("pick-b", &token));
        // Consumed: a replay finds nothing armed.
        assert!(!manager.consume_pick_token("pick-b", &token));
        assert_eq!(manager.armed_pick_token("pick-b"), None);
        assert_eq!(
            manager.take_consumed_pick_token("pick-b").as_deref(),
            Some(token.as_str())
        );
        assert_eq!(manager.take_consumed_pick_token("pick-b"), None);
        // Re-arming replaces; removal clears everything.
        let first = manager.arm_pick_token("pick-b");
        let second = manager.arm_pick_token("pick-b");
        assert_ne!(first, second);
        assert!(!manager.consume_pick_token("pick-b", &first));
        manager.clear_pick_tokens("pick-b");
        assert_eq!(manager.armed_pick_token("pick-b"), None);
        manager.arm_pick_token("pick-b");
        manager.remove_session("pick-b");
        assert_eq!(manager.armed_pick_token("pick-b"), None);
    }

    #[test]
    fn native_user_initiated_ring_is_capped_per_browser() {
        let manager = BrowserManager::new();
        let now = Instant::now();
        for index in 0..(NATIVE_USER_INITIATED_CAP + 5) {
            manager.record_native_user_initiated("ring-a", &format!("https://e.com/{index}"), now);
        }
        manager.record_native_user_initiated("ring-b", "https://other.com/", now);
        let ring = manager.recent_native_user_initiated("ring-a");
        assert_eq!(ring.len(), NATIVE_USER_INITIATED_CAP);
        assert_eq!(
            ring.first().map(|(url, _)| url.as_str()),
            Some("https://e.com/5")
        );
        assert_eq!(
            ring.last().map(|(url, _)| url.clone()),
            Some(format!("https://e.com/{}", NATIVE_USER_INITIATED_CAP + 4))
        );
        assert_eq!(manager.recent_native_user_initiated("ring-b").len(), 1);
        assert!(manager.recent_native_user_initiated("ring-none").is_empty());
    }

    #[test]
    fn guest_views_resolve_to_their_browser_and_trusted_bridge_is_recorded() {
        let manager = BrowserManager::new();
        manager.register_session(create_request("view-b")).unwrap();
        assert!(!manager.has_guest_views());
        manager.register_guest_view("view-b", 0x1234);
        assert!(manager.has_guest_views());
        assert_eq!(
            manager.browser_for_guest_view(0x1234).as_deref(),
            Some("view-b")
        );
        assert_eq!(manager.browser_for_guest_view(0x9999), None);
        let state = manager
            .set_trusted_bridge("view-b", TrustedBridgeKind::Isolated)
            .unwrap();
        assert_eq!(state.trusted_bridge, TrustedBridgeKind::Isolated);
        assert!(manager
            .set_trusted_bridge("missing", TrustedBridgeKind::Isolated)
            .is_err());
        manager.remove_session("view-b");
        assert_eq!(manager.browser_for_guest_view(0x1234), None);
        assert!(!manager.has_guest_views());
    }

    #[test]
    fn list_sessions_reports_each_tab_engine() {
        // Given a tab explicitly moved to the legacy System variant and a default Chromium tab,
        // when the sessions are listed, then each summary carries its own engine (what
        // `ferryx browser list` prints).
        let manager = BrowserManager::new();
        manager
            .register_session(create_request("engine-system"))
            .unwrap();
        manager
            .set_engine("engine-system", BrowserEngine::System)
            .unwrap();
        manager
            .register_session(create_request("engine-chromium"))
            .unwrap();
        let engines: Vec<(String, BrowserEngine)> = manager
            .list_sessions()
            .into_iter()
            .map(|s| (s.browser_id, s.engine))
            .collect();
        assert_eq!(
            engines,
            vec![
                ("engine-system".to_string(), BrowserEngine::System),
                ("engine-chromium".to_string(), BrowserEngine::Chromium),
            ]
        );
        let json = serde_json::to_value(manager.list_sessions()).unwrap();
        assert_eq!(json[0]["engine"], "system");
        assert_eq!(json[1]["engine"], "chromium");
    }

    #[test]
    fn list_sessions_reports_each_tab_zoom() {
        // Given a tab zoomed to 125%, when the sessions are listed, then the summary carries
        // the zoom and serializes it as `zoomFactor` (what `ferryx browser list` prints).
        let manager = BrowserManager::new();
        manager
            .register_session(create_request("zoom-default"))
            .unwrap();
        manager
            .register_session(create_request("zoom-set"))
            .unwrap();
        manager.set_zoom("zoom-set", 1.25).unwrap();
        let sessions = manager.list_sessions();
        assert_eq!(sessions[0].zoom_factor, 1.0);
        assert_eq!(sessions[1].zoom_factor, 1.25);
        let json = serde_json::to_value(&sessions).unwrap();
        assert_eq!(json[1]["zoomFactor"], 1.25);
    }

    fn create_request(browser_id: &str) -> CreateBrowserRequest {
        CreateBrowserRequest {
            browser_id: Some(browser_id.to_string()),
            workspace_id: None,
            worktree_path: None,
            url: "https://example.com/".to_string(),
            profile: None,
            zoom_factor: None,
            bounds: None,
            visible: Some(true),
        }
    }

    fn summary(browser_id: &str) -> BrowserSessionSummary {
        BrowserSessionSummary {
            browser_id: browser_id.to_string(),
            webview_label: format!("browser-{browser_id}"),
            workspace_id: None,
            profile_id: BrowserProfileId::Default,
            url: "https://example.com/".to_string(),
            title: None,
            visible: true,
            engine: BrowserEngine::System,
            zoom_factor: 1.0,
            suspended: false,
        }
    }

    #[test]
    fn concurrent_register_with_same_id_admits_exactly_one_session() {
        // A-CORE-7: the duplicate-id check and the insert must be one atomic step, so
        // racing creates for the same frontend id never replace a live session.
        const THREADS: usize = 32;
        for round in 0..20 {
            let manager = BrowserManager::new();
            let browser_id = format!("restored-browser:race-{round}");
            let barrier = Arc::new(std::sync::Barrier::new(THREADS));
            let handles: Vec<_> = (0..THREADS)
                .map(|_| {
                    let manager = manager.clone();
                    let barrier = Arc::clone(&barrier);
                    let request = create_request(&browser_id);
                    std::thread::spawn(move || {
                        barrier.wait();
                        manager.register_session(request)
                    })
                })
                .collect();
            let results: Vec<_> = handles
                .into_iter()
                .map(|handle| handle.join().expect("register thread"))
                .collect();
            let ok_count = results.iter().filter(|result| result.is_ok()).count();
            assert_eq!(ok_count, 1, "round {round}: exactly one create may win");
            for result in results.iter().filter(|result| result.is_err()) {
                assert!(matches!(
                    result,
                    Err(BrowserError::Internal(message)) if message.contains("browser session id already exists")
                ));
            }
            assert_eq!(manager.sessions.read().len(), 1);
        }
    }

    #[test]
    fn history_without_native_flags_dispatches_unrecorded_engine_entries() {
        // A-CORE-8: a pushState/hash entry never reaches the shadow vector, so with no
        // native flags the engine (history.back()/forward()) must still be asked.
        let manager = BrowserManager::new();
        let state = manager
            .register_session(create_request("spa-history"))
            .expect("register");
        assert!(!state.can_go_back);

        let (back, dispatch_back) = manager
            .begin_history_dispatch_with_engine_fallback("spa-history", false, true)
            .expect("begin back");
        assert!(dispatch_back, "back must be dispatched to the engine");
        assert!(
            !back.loading,
            "a possibly no-op engine move must not leave a stuck load"
        );
        assert_eq!(
            back.url, state.url,
            "no shadow entry, so the URL is not guessed"
        );
        assert!(back.generation > state.generation);

        let (forward, dispatch_forward) = manager
            .begin_history_dispatch_with_engine_fallback("spa-history", true, true)
            .expect("begin forward");
        assert!(dispatch_forward, "forward must be dispatched to the engine");
        assert!(!forward.loading);
        assert!(forward.generation > back.generation);

        // macOS keeps vetoing from the shadow vector until WebKit reports flags.
        let vetoed_manager = BrowserManager::new();
        vetoed_manager
            .register_session(create_request("mac-history"))
            .expect("register");
        let (vetoed, dispatch_vetoed) = vetoed_manager
            .begin_history_dispatch_with_engine_fallback("mac-history", false, false)
            .expect("begin back");
        assert!(!dispatch_vetoed);
        assert!(!vetoed.loading);
    }

    #[test]
    fn list_sessions_follows_creation_order_not_hash_order() {
        // Given three sessions created in an order that no id sort would reproduce, when the
        // manager lists them, then the CLI sees them in creation order.
        let manager = BrowserManager::new();
        for browser_id in ["zzz-first", "aaa-second", "mmm-third"] {
            manager
                .register_session(create_request(browser_id))
                .expect("register session");
        }

        let listed: Vec<String> = manager
            .list_sessions()
            .into_iter()
            .map(|session| session.browser_id)
            .collect();

        assert_eq!(listed, vec!["zzz-first", "aaa-second", "mmm-third"]);

        // The index space the CLI's `tab switch` relies on is identical on every listing.
        let manager = BrowserManager::new();
        for browser_id in ["b-1", "b-2", "b-3", "b-4", "b-5"] {
            manager
                .register_session(create_request(browser_id))
                .expect("register session");
        }

        let first: Vec<String> = manager
            .list_sessions()
            .into_iter()
            .map(|session| session.browser_id)
            .collect();
        let second: Vec<String> = manager
            .list_sessions()
            .into_iter()
            .map(|session| session.browser_id)
            .collect();

        assert_eq!(first, second);
        assert_eq!(first, vec!["b-1", "b-2", "b-3", "b-4", "b-5"]);
    }

    fn suspended(browser_id: &str, url: &str) -> SuspendedBrowser {
        SuspendedBrowser {
            browser_id: browser_id.to_string(),
            url: url.to_string(),
            title: Some("Restored".to_string()),
            workspace_id: Some("ws-restored".to_string()),
            worktree_path: None,
            profile: Some(BrowserProfileId::Default),
            zoom_factor: None,
        }
    }

    #[test]
    fn suspended_tabs_are_listed_after_live_sessions_until_they_get_one() {
        let manager = BrowserManager::new();
        manager
            .register_session(create_request("live-1"))
            .expect("register session");
        manager.set_suspended(vec![
            suspended("restored-1", "https://restored.test/a"),
            suspended("live-1", "https://example.com/"),
            suspended("restored-2", "https://restored.test/b"),
        ]);

        let listed = manager.list_sessions_with_suspended();
        let ids: Vec<(&str, bool)> = listed
            .iter()
            .map(|session| (session.browser_id.as_str(), session.suspended))
            .collect();
        assert_eq!(
            ids,
            vec![
                ("live-1", false),
                ("restored-1", true),
                ("restored-2", true)
            ]
        );
        let restored = &listed[1];
        assert_eq!(restored.url, "https://restored.test/a");
        assert!(!restored.visible);
        // The index space of `tab switch` / `tab close --index` stays live sessions only.
        assert_eq!(manager.list_sessions().len(), 1);
        // Admission reads a suspended tab's URL; a live session's own URL wins.
        assert_eq!(
            manager.tab_url("restored-2").as_deref(),
            Some("https://restored.test/b")
        );
        assert!(manager.suspended_tab("live-1").is_none());

        // Once the tab has a session it is listed once, as live.
        manager
            .register_session(SuspendedBrowser::create_request(&suspended(
                "restored-1",
                "https://restored.test/a",
            )))
            .expect("restore session");
        let ids: Vec<(String, bool)> = manager
            .list_sessions_with_suspended()
            .into_iter()
            .map(|session| (session.browser_id, session.suspended))
            .collect();
        assert_eq!(
            ids,
            vec![
                ("live-1".to_string(), false),
                ("restored-1".to_string(), false),
                ("restored-2".to_string(), true),
            ]
        );
    }

    #[test]
    fn a_suspended_report_keeps_only_tabs_a_lease_may_restore() {
        let manager = BrowserManager::new();
        let mut private = suspended("private-1", "https://restored.test/p");
        private.profile = Some(BrowserProfileId::Private);
        manager.set_suspended(vec![
            suspended("ok-1", "https://restored.test/a"),
            suspended("bad id with spaces", "https://restored.test/b"),
            suspended("bad-url", "javascript:alert(1)"),
            private,
            suspended("ok-1", "https://restored.test/duplicate"),
        ]);
        let listed = manager.list_sessions_with_suspended();
        assert_eq!(listed.len(), 1, "{listed:?}");
        assert_eq!(listed[0].url, "https://restored.test/a");

        // Each report replaces the last one.
        manager.set_suspended(Vec::new());
        assert!(manager.list_sessions_with_suspended().is_empty());
        assert!(manager.tab_url("ok-1").is_none());
    }

    #[test]
    fn order_sessions_by_creation_sorts_an_arbitrary_sequence_set() {
        // Given sessions paired with out-of-order sequences, when they are ordered, then the
        // result follows the sequences rather than the input positions.
        let ordered = order_sessions_by_creation(vec![
            (7, summary("third")),
            (1, summary("first")),
            (4, summary("second")),
        ]);

        assert_eq!(
            ordered
                .into_iter()
                .map(|session| session.browser_id)
                .collect::<Vec<_>>(),
            vec!["first", "second", "third"]
        );
    }

    #[test]
    fn creation_sequence_increases_with_every_registered_session() {
        // Given two sessions, when both are registered, then the second holds a strictly larger
        // creation sequence so the ordering cannot tie.
        let manager = BrowserManager::new();
        let first = manager
            .register_session(create_request("seq-first"))
            .expect("register first session");
        let second = manager
            .register_session(create_request("seq-second"))
            .expect("register second session");

        let sequences: Vec<u64> = manager
            .list_sessions()
            .into_iter()
            .map(|session| {
                manager
                    .sessions
                    .read()
                    .get(&session.browser_id)
                    .expect("managed session")
                    .creation_sequence
            })
            .collect();

        assert_eq!(sequences.len(), 2);
        assert!(sequences[0] < sequences[1]);
        assert_ne!(first.browser_id, second.browser_id);
    }

    #[test]
    fn engine_load_start_invalidates_refs_of_the_previous_document() {
        // A same-URL reload the engine starts on its own (toolbar, location.reload(), a form
        // post) sends no new address, only a load start; refs from the old page must go stale.
        let manager = BrowserManager::new();
        let state = manager
            .register_session(create_request("engine-load"))
            .expect("register");
        manager
            .record_observed_refs(
                "engine-load",
                state.generation,
                vec![("e1".to_string(), "button|Submit".to_string())],
            )
            .expect("record refs");
        assert!(manager
            .observed_ref("engine-load", state.generation, "e1")
            .is_ok());

        let loading = manager
            .begin_engine_load("engine-load", true, false)
            .expect("engine load start");
        assert!(loading.loading);
        assert_eq!(loading.url, state.url);
        assert_eq!(loading.generation, state.generation + 1);
        assert!(loading.can_go_back && !loading.can_go_forward);
        assert!(matches!(
            manager.observed_ref("engine-load", state.generation, "e1"),
            Err(BrowserError::AutomationSnapshotStale)
        ));
        assert!(matches!(
            manager.automation_target("engine-load", loading.generation, "e1"),
            Err(BrowserError::AutomationTargetNotFound(_))
        ));
    }

    /// R5 defect 2: after a queued navigation replaces the page an engine tab was opened at,
    /// that page's address and its one load end are dropped; the queued page's first event (a
    /// load start or another address) ends the guard, and a plain navigation clears it.
    #[test]
    fn a_superseding_load_drops_the_replaced_page_events_until_the_new_page_reports() {
        let manager = BrowserManager::new();
        manager
            .register_session(create_request("supersede"))
            .expect("register");
        let state = manager
            .begin_superseding_load(
                "supersede",
                "https://example.com/next",
                "https://example.com/",
            )
            .expect("queued load");
        assert!(state.loading);
        assert_eq!(state.url, "https://example.com/next");
        let opened_end = EngineLoadEvent::Finished(Some("https://example.com/"));
        let drops = |event| manager.drops_superseded_engine_event("supersede", event);
        assert!(drops(EngineLoadEvent::Address("https://example.com/")));
        assert!(drops(opened_end), "the replaced page's load end");
        assert!(!drops(opened_end), "one load end at most");

        let supersede = || {
            manager
                .begin_superseding_load(
                    "supersede",
                    "https://example.com/next",
                    "https://example.com/",
                )
                .expect("queued load");
        };
        supersede();
        assert!(
            !drops(EngineLoadEvent::Started),
            "the queued page's load start"
        );
        assert!(
            !drops(opened_end),
            "a load end after a start is the queued page's"
        );

        supersede();
        assert!(!drops(EngineLoadEvent::Address("https://example.com/next")));
        assert!(
            !drops(EngineLoadEvent::Address("https://example.com/")),
            "the guard ended"
        );

        // An engine that predates the URL field reports none with a load end; it counts as the old page's.
        supersede();
        assert!(drops(EngineLoadEvent::Finished(None)));

        supersede();
        manager
            .update_url("supersede", "https://example.com/other")
            .expect("navigate");
        assert!(!drops(opened_end), "a later navigation clears the guard");

        // R6 item 2: a queued navigation the engine refused leaves the opened page's events alone.
        supersede();
        manager.end_superseding("supersede");
        assert!(!drops(EngineLoadEvent::Address("https://example.com/")));
    }

    /// R6 item 1: Chromium can merge the queued navigation into the opened page's running load,
    /// so the queued page reports no load start; if it never commits (a 204), no address comes
    /// either. Its load end carries its own URL and must end the load, not be dropped and left to
    /// the stall watchdog's timeout.
    #[test]
    fn a_merged_queued_load_end_at_the_queued_url_is_kept() {
        let manager = BrowserManager::new();
        manager
            .register_session(create_request("merged"))
            .expect("register");
        manager
            .begin_superseding_load("merged", "https://example.com/next", "https://example.com/")
            .expect("queued load");
        assert!(!manager.drops_superseded_engine_event(
            "merged",
            EngineLoadEvent::Finished(Some("https://example.com/next"))
        ));
        assert!(
            !manager.drops_superseded_engine_event(
                "merged",
                EngineLoadEvent::Address("https://example.com/")
            ),
            "the kept load end ended the guard"
        );
    }

    /// R6 item 3: a reload or a history move is a load of its own, so a guard set by an earlier
    /// queued navigation does not drop that load's events.
    #[test]
    fn a_reload_or_history_move_clears_the_superseding_guard() {
        let manager = BrowserManager::new();
        manager
            .register_session(create_request("guard-reset"))
            .expect("register");
        let opened_end = EngineLoadEvent::Finished(Some("https://example.com/"));
        let supersede = || {
            manager
                .begin_superseding_load(
                    "guard-reset",
                    "https://example.com/next",
                    "https://example.com/",
                )
                .expect("queued load");
        };

        supersede();
        manager.begin_reload("guard-reset").expect("reload");
        assert!(
            !manager.drops_superseded_engine_event("guard-reset", opened_end),
            "after a reload"
        );

        // Shadow-vector history: /next was pushed, so Back has an entry to move to.
        supersede();
        manager
            .begin_history_dispatch("guard-reset", false)
            .expect("back");
        assert!(
            !manager.drops_superseded_engine_event("guard-reset", opened_end),
            "after a recorded move"
        );

        // An unrecorded move the engine resolves (pushState entries).
        supersede();
        manager
            .begin_history_dispatch_with_engine_fallback("guard-reset", true, true)
            .expect("forward");
        assert!(
            !manager.drops_superseded_engine_event("guard-reset", opened_end),
            "after an engine-resolved move"
        );

        // Engine-owned history flags.
        manager
            .update_navigation_state(
                "guard-reset",
                None,
                None,
                None,
                Some(true),
                Some(false),
                None,
            )
            .expect("flags");
        supersede();
        manager
            .begin_history_dispatch("guard-reset", false)
            .expect("back");
        assert!(
            !manager.drops_superseded_engine_event("guard-reset", opened_end),
            "after an engine-owned move"
        );
    }

    #[test]
    fn reload_followed_by_engine_load_start_bumps_generation_once() {
        let manager = BrowserManager::new();
        let state = manager
            .register_session(create_request("engine-reload"))
            .expect("register");
        let reloading = manager.begin_reload("engine-reload").expect("begin reload");
        assert_eq!(reloading.generation, state.generation + 1);

        let loading = manager
            .begin_engine_load("engine-reload", false, false)
            .expect("engine load start");
        assert_eq!(loading.generation, reloading.generation);
        assert!(loading.loading);

        // Once that load finished, the next load start is a new document again.
        manager
            .update_navigation_state(
                "engine-reload",
                None,
                None,
                Some(false),
                Some(false),
                Some(false),
                None,
            )
            .expect("load finished");
        let next = manager
            .begin_engine_load("engine-reload", false, false)
            .expect("next engine load start");
        assert_eq!(next.generation, reloading.generation + 1);
    }

    fn watchdog_manager(id: &str) -> BrowserManager {
        let manager = BrowserManager::new();
        manager
            .register_session(create_request(id))
            .expect("register");
        manager
    }

    #[test]
    fn stalled_load_expires_only_for_its_generation() {
        let manager = watchdog_manager("stall");
        let old = manager.begin_reload("stall").expect("reload");
        manager
            .update_url("stall", "https://example.com/next")
            .expect("navigate");
        assert!(expire_stalled_load(&manager.sessions, "stall", old.generation).is_none());

        let current = manager.get_state("stall").expect("state").generation;
        let expired = expire_stalled_load(&manager.sessions, "stall", current).expect("expired");
        assert!(!expired.loading);
        assert_eq!(expired.load_error_code.as_deref(), Some("timeout"));
        assert!(expired.load_error.is_some());
        // A new load clears the stale code.
        let next = manager.begin_reload("stall").expect("reload");
        assert_eq!(next.load_error_code, None);
    }

    #[test]
    fn native_failure_code_survives_the_trailing_load_finished_event() {
        let manager = watchdog_manager("fail");
        manager
            .update_url("fail", "https://down.invalid/")
            .expect("navigate");
        manager
            .fail_load("fail", crate::browser::load_error::LoadErrorCode::Dns, None)
            .expect("fail");
        let finished = manager
            .update_navigation_state("fail", None, None, Some(false), None, None, None)
            .expect("finished");
        assert_eq!(finished.load_error_code.as_deref(), Some("dns"));
        assert!(finished.load_error.is_some());
        let retried = manager.begin_reload("fail").expect("retry");
        assert_eq!(retried.load_error_code, None);
        assert_eq!(retried.load_error, None);
    }

    #[test]
    fn retry_after_a_failed_load_targets_the_failed_url_not_the_previous_page() {
        let manager = watchdog_manager("retry");
        manager
            .update_url("retry", "https://ok.example/")
            .expect("first page");
        manager
            .update_navigation_state("retry", None, None, Some(true), None, None, None)
            .expect("committed");
        manager
            .update_navigation_state("retry", None, None, Some(false), None, None, None)
            .expect("finished");
        assert_eq!(manager.failed_load_url("retry").expect("state"), None);

        manager
            .update_url("retry", "http://127.0.0.1:9/")
            .expect("navigate");
        assert_eq!(
            manager.failed_load_url("retry").expect("state"),
            None,
            "a load in flight is no failure"
        );
        manager
            .fail_load(
                "retry",
                crate::browser::load_error::LoadErrorCode::ConnectionRefused,
                None,
            )
            .expect("refused");
        assert_eq!(
            manager.failed_load_url("retry").expect("state").as_deref(),
            Some("http://127.0.0.1:9/")
        );

        // The retry's own load commits: nothing failed any more.
        manager
            .update_url("retry", "http://127.0.0.1:9/")
            .expect("retry");
        manager
            .update_navigation_state("retry", None, None, Some(true), None, None, None)
            .expect("committed");
        assert_eq!(manager.failed_load_url("retry").expect("state"), None);
        assert!(manager.failed_load_url("missing").is_err());
    }

    /// A load the page started (a link, a form, a script redirect) that fails before it commits
    /// never changes `url` (WebKit reports the address only at commit), so Retry must load the
    /// address the engine named with the failure, not the page still on screen.
    #[test]
    fn retry_after_a_page_started_failure_targets_the_engine_reported_url() {
        use crate::browser::load_error::LoadErrorCode;
        let manager = watchdog_manager("page-failed");
        manager
            .update_navigation_state("page-failed", None, None, Some(true), None, None, None)
            .expect("committed");
        manager
            .update_navigation_state("page-failed", None, None, Some(false), None, None, None)
            .expect("finished");

        let failed = manager
            .fail_load(
                "page-failed",
                LoadErrorCode::Dns,
                Some("https://down.invalid/next"),
            )
            .expect("dns");
        assert_eq!(
            failed.url, "https://example.com/",
            "the previous document is still the tab's"
        );
        assert!(failed
            .load_error
            .as_deref()
            .is_some_and(|message| message.contains("down.invalid")));
        assert_eq!(
            manager
                .failed_load_url("page-failed")
                .expect("state")
                .as_deref(),
            Some("https://down.invalid/next")
        );

        // The trailing load-finished event keeps the failure and its address.
        manager
            .update_navigation_state("page-failed", None, None, Some(false), None, None, None)
            .expect("finished");
        assert_eq!(
            manager
                .failed_load_url("page-failed")
                .expect("state")
                .as_deref(),
            Some("https://down.invalid/next")
        );

        // An empty address from the engine falls back to the tab's own URL.
        manager
            .fail_load("page-failed", LoadErrorCode::Dns, Some("  "))
            .expect("dns");
        assert_eq!(
            manager
                .failed_load_url("page-failed")
                .expect("state")
                .as_deref(),
            Some("https://example.com/")
        );
    }

    /// The failed address goes with the failure: a commit clears it, so a later failure that
    /// names no address retries the tab's own URL instead of a stale one.
    #[test]
    fn a_commit_clears_the_failed_url() {
        use crate::browser::load_error::LoadErrorCode;
        let manager = watchdog_manager("failed-cleared");
        manager
            .fail_load(
                "failed-cleared",
                LoadErrorCode::Timeout,
                Some("https://slow.invalid/"),
            )
            .expect("timeout");
        manager
            .update_navigation_state("failed-cleared", None, None, Some(true), None, None, None)
            .expect("committed");
        assert_eq!(
            manager.failed_load_url("failed-cleared").expect("state"),
            None
        );
        manager
            .update_navigation_state("failed-cleared", None, None, Some(false), None, None, None)
            .expect("finished");

        manager
            .fail_load("failed-cleared", LoadErrorCode::Offline, None)
            .expect("offline");
        assert_eq!(
            manager
                .failed_load_url("failed-cleared")
                .expect("state")
                .as_deref(),
            Some("https://example.com/")
        );
        // Every load start clears it too.
        manager
            .fail_load(
                "failed-cleared",
                LoadErrorCode::Dns,
                Some("https://down.invalid/"),
            )
            .expect("dns");
        manager.begin_reload("failed-cleared").expect("reload");
        manager
            .update_navigation_state(
                "failed-cleared",
                None,
                None,
                Some(false),
                None,
                None,
                Some("stopped".into()),
            )
            .expect("stopped");
        assert_eq!(
            manager
                .failed_load_url("failed-cleared")
                .expect("state")
                .as_deref(),
            Some("https://example.com/")
        );
    }

    #[test]
    fn a_challenged_load_is_left_to_the_user() {
        let manager = watchdog_manager("ask");
        let load = manager.begin_reload("ask").expect("reload");
        manager.mark_load_answered("ask");
        assert!(expire_stalled_load(&manager.sessions, "ask", load.generation).is_none());
    }

    #[test]
    fn committed_load_never_expires() {
        let manager = watchdog_manager("commit");
        let load = manager.begin_reload("commit").expect("reload");
        manager
            .update_navigation_state("commit", None, None, Some(true), None, None, None)
            .expect("committed");
        assert!(expire_stalled_load(&manager.sessions, "commit", load.generation).is_none());
    }

    #[test]
    fn watchdog_reports_an_expired_load_through_the_state_listener() {
        let manager = watchdog_manager("listen");
        let (sender, receiver) = std::sync::mpsc::channel();
        let sender = Mutex::new(sender);
        manager.set_state_listener(Arc::new(move |state: &BrowserState| {
            let _ = sender.lock().send(state.clone());
        }));
        let load = manager.begin_reload("listen").expect("reload");
        // Already past its deadline: the watchdog expires it as soon as it is armed.
        manager.arm_load_watchdog_at("listen", load.generation, Instant::now());
        let state = receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("expiry reported");
        assert_eq!(state.browser_id, "listen");
        assert_eq!(state.load_error_code.as_deref(), Some("timeout"));
        assert!(!manager.get_state("listen").expect("state").loading);
    }

    /// N1: a navigation or reload leaves the challenged load, so the tab's pending challenges
    /// are answered `Cancel` at once (the native request is released) and another tab's stay.
    #[test]
    fn starting_a_navigation_cancels_only_that_tabs_challenges() {
        let manager = watchdog_manager("nav");
        manager
            .register_session(create_request("nav-other"))
            .expect("register");
        for start in ["reload", "navigate"] {
            let (mine, mine_answer) = std::sync::mpsc::channel();
            let (other, other_answer) = std::sync::mpsc::channel();
            manager.insert_challenge(crate::browser::load_error::challenge_id("nav"), mine);
            manager.insert_challenge(crate::browser::load_error::challenge_id("nav-other"), other);
            match start {
                "reload" => {
                    manager.begin_reload("nav").expect("reload");
                }
                _ => {
                    manager
                        .update_url("nav", "https://example.com/elsewhere")
                        .expect("navigate");
                }
            }
            assert_eq!(
                mine_answer.try_recv(),
                Ok(BrowserChallengeAnswer::Cancel),
                "{start}"
            );
            assert_eq!(
                other_answer.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty),
                "{start}"
            );
            assert_eq!(manager.pending_challenges.lock().len(), 1, "{start}");
            manager.pending_challenges.lock().clear();
        }
    }

    /// D5: a challenge the engine dropped is answered `Cancel` through its waiter, which is
    /// where the bridges emit `browser_challenge_closed`.
    #[test]
    fn an_engine_cancelled_challenge_closes_through_its_waiter() {
        let manager = watchdog_manager("dropped");
        let id = crate::browser::load_error::challenge_id("dropped");
        let (closed, answered) = std::sync::mpsc::channel();
        let ask = BrowserChallenge {
            browser_id: "dropped".into(),
            challenge_id: id.clone(),
            kind: BrowserChallengeKind::Certificate,
            host: "dropped.test".into(),
            realm: None,
            detail: None,
        };
        manager.wait_for_challenge_answer(&ask, move |answer| {
            let _ = closed.send(answer);
        });
        manager.cancel_challenge(&id);
        let answer = answered
            .recv_timeout(Duration::from_secs(5))
            .expect("the waiter closes the challenge");
        assert_eq!(answer, BrowserChallengeAnswer::Cancel);
        assert!(manager.take_challenge(&id).is_none());
    }

    fn certificate_ask(browser_id: &str, host: &str) -> BrowserChallenge {
        BrowserChallenge {
            browser_id: browser_id.into(),
            challenge_id: crate::browser::load_error::challenge_id(browser_id),
            kind: BrowserChallengeKind::Certificate,
            host: host.into(),
            realm: None,
            detail: None,
        }
    }

    /// D: proceeding past a certificate marks every tab of that engine store on the host, in
    /// any window, through the state the UI already receives; going back to safety marks none.
    #[test]
    fn a_proceed_past_a_certificate_marks_every_tab_on_the_host() {
        let manager = watchdog_manager("cert-asker");
        manager
            .register_session(create_request("cert-sibling"))
            .expect("register");
        manager
            .register_session(create_request("cert-elsewhere"))
            .expect("register");
        manager
            .update_url("cert-asker", "https://proceed.cert-manager.test/login")
            .expect("navigate");
        manager
            .update_url("cert-sibling", "https://proceed.cert-manager.test/other")
            .expect("navigate");
        manager
            .update_url("cert-elsewhere", "https://elsewhere.cert-manager.test/")
            .expect("navigate");
        let (sender, notified) = std::sync::mpsc::channel();
        let sender = Mutex::new(sender);
        manager.set_state_listener(Arc::new(move |state: &BrowserState| {
            let _ = sender.lock().send(state.clone());
        }));

        let refused = certificate_ask("cert-asker", "refused.cert-manager.test");
        manager.note_challenge_answer(&refused, &BrowserChallengeAnswer::Cancel);
        assert!(!crate::browser::certificate_overrides::covers(
            BrowserEngine::Chromium,
            &BrowserProfileId::Default,
            "https://refused.cert-manager.test/",
        ));
        assert!(notified.try_recv().is_err(), "a cancel changes no tab");

        let ask = certificate_ask("cert-asker", "Proceed.cert-manager.test");
        let (closed, answered) = std::sync::mpsc::channel();
        manager.wait_for_challenge_answer(&ask, move |answer| {
            let _ = closed.send(answer);
        });
        manager
            .take_challenge(&ask.challenge_id)
            .expect("registered")
            .send(BrowserChallengeAnswer::Proceed)
            .unwrap();
        assert_eq!(
            answered.recv_timeout(Duration::from_secs(5)),
            Ok(BrowserChallengeAnswer::Proceed)
        );

        let mut marked: Vec<String> = notified.try_iter().map(|state| state.browser_id).collect();
        marked.sort();
        assert_eq!(
            marked,
            vec!["cert-asker".to_string(), "cert-sibling".to_string()]
        );
        assert!(
            manager
                .get_state("cert-asker")
                .expect("state")
                .certificate_overridden
        );
        assert!(
            manager
                .get_state("cert-sibling")
                .expect("state")
                .certificate_overridden
        );
        assert!(
            !manager
                .get_state("cert-elsewhere")
                .expect("state")
                .certificate_overridden
        );
        let payload = serde_json::to_value(BrowserStateChangedPayload::from(
            &manager.get_state("cert-sibling").unwrap(),
        ))
        .unwrap();
        assert_eq!(payload["certificateOverridden"], true);

        // A tab that navigates onto the host later is marked too.
        manager
            .update_url("cert-elsewhere", "https://proceed.cert-manager.test/")
            .expect("navigate");
        assert!(
            manager
                .get_state("cert-elsewhere")
                .expect("state")
                .certificate_overridden
        );
        // Accepting it again reports nothing new.
        manager.accept_certificate("cert-asker", "proceed.cert-manager.test");
        assert!(notified.try_recv().is_err());
    }

    fn private_request(browser_id: &str) -> CreateBrowserRequest {
        CreateBrowserRequest {
            profile: Some(BrowserProfileId::Private),
            ..create_request(browser_id)
        }
    }

    /// A proceed in a private tab never lets a normal tab load the host silently, nor marks it,
    /// and a proceed in a normal tab never reaches a private one.
    #[test]
    fn a_private_proceed_stays_in_the_private_session() {
        let _private = crate::browser::certificate_overrides::PRIVATE_SCOPE_TESTS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let manager = watchdog_manager("cert-normal");
        manager
            .register_session(private_request("cert-private"))
            .expect("register");
        manager
            .update_url("cert-normal", "https://split.cert-manager.test/")
            .expect("navigate");
        manager
            .update_url("cert-private", "https://split.cert-manager.test/")
            .expect("navigate");

        let proceed = BrowserChallengeAnswer::Proceed;
        manager.note_challenge_answer(
            &certificate_ask("cert-private", "split.cert-manager.test"),
            &proceed,
        );
        assert!(manager.accepts_certificate("cert-private", "split.cert-manager.test"));
        assert!(
            manager
                .get_state("cert-private")
                .expect("state")
                .certificate_overridden
        );
        assert!(!manager.accepts_certificate("cert-normal", "split.cert-manager.test"));
        assert!(
            !manager
                .get_state("cert-normal")
                .expect("state")
                .certificate_overridden
        );

        manager
            .update_url("cert-normal", "https://normal-first.cert-manager.test/")
            .expect("navigate");
        manager
            .update_url("cert-private", "https://normal-first.cert-manager.test/")
            .expect("navigate");
        manager.note_challenge_answer(
            &certificate_ask("cert-normal", "normal-first.cert-manager.test"),
            &proceed,
        );
        assert!(
            manager
                .get_state("cert-normal")
                .expect("state")
                .certificate_overridden
        );
        assert!(!manager.accepts_certificate("cert-private", "normal-first.cert-manager.test"));
        assert!(
            !manager
                .get_state("cert-private")
                .expect("state")
                .certificate_overridden
        );
        assert!(
            !manager.accepts_certificate("cert-gone", "split.cert-manager.test"),
            "an unknown tab accepts nothing"
        );
    }

    /// The private session's bridge-held exceptions end with its last tab, not before.
    #[test]
    fn closing_the_last_private_tab_ends_its_exceptions_where_the_bridge_holds_them() {
        let _private = crate::browser::certificate_overrides::PRIVATE_SCOPE_TESTS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let manager = watchdog_manager("cert-ending-normal");
        manager
            .set_engine("cert-ending-normal", BrowserEngine::System)
            .expect("set system engine");
        manager
            .register_session(private_request("cert-ending-a"))
            .expect("register");
        manager
            .set_engine("cert-ending-a", BrowserEngine::System)
            .expect("set system engine");
        manager
            .register_session(private_request("cert-ending-b"))
            .expect("register");
        manager
            .set_engine("cert-ending-b", BrowserEngine::System)
            .expect("set system engine");
        manager.accept_certificate("cert-ending-a", "ending.cert-manager.test");
        manager.accept_certificate("cert-ending-normal", "ending.cert-manager.test");

        manager.remove_session("cert-ending-a");
        assert!(
            manager.accepts_certificate("cert-ending-b", "ending.cert-manager.test"),
            "a private tab is still open"
        );

        manager.remove_session("cert-ending-b");
        manager
            .register_session(private_request("cert-ending-c"))
            .expect("register");
        manager
            .set_engine("cert-ending-c", BrowserEngine::System)
            .expect("set system engine");
        // Only the macOS bridge answers from this record; other engines keep theirs.
        assert_eq!(
            manager.accepts_certificate("cert-ending-c", "ending.cert-manager.test"),
            !cfg!(target_os = "macos"),
        );
        assert!(manager.accepts_certificate("cert-ending-normal", "ending.cert-manager.test"));
    }

    #[test]
    fn page_focus_emits_on_change_clears_on_dom_focus_and_blocks_programmatic_bounce() {
        let manager = watchdog_manager("page-a");
        manager
            .register_session(create_request("page-b"))
            .expect("register b");
        let start = Instant::now();

        // First user focus emits once; repeated focus on the same page is deduplicated.
        assert!(manager.record_user_page_focus_at(Some("main"), "page-a", start));
        assert!(!manager.record_user_page_focus_at(
            Some("main"),
            "page-a",
            start + Duration::from_millis(10)
        ));

        // Switching to pane B emits for B; a late blur from A must not erase B.
        assert!(manager.record_user_page_focus_at(
            Some("main"),
            "page-b",
            start + Duration::from_millis(20)
        ));
        manager.clear_user_page_focus_if(Some("main"), "page-a");
        assert!(!manager.record_user_page_focus_at(
            Some("main"),
            "page-b",
            start + Duration::from_millis(30)
        ));

        // Moving focus to the app DOM clears the tracked page so clicking B again emits.
        manager.clear_user_page_focus(Some("main"));
        assert!(manager.record_user_page_focus_at(
            Some("main"),
            "page-b",
            start + Duration::from_millis(40)
        ));

        // Programmatic focus on A suppresses its own OS focus echo, then allows A->B afterwards.
        manager.begin_programmatic_page_focus_at(
            Some("main"),
            "page-a",
            start + Duration::from_millis(340),
            true,
        );
        assert!(!manager.record_user_page_focus_at(
            Some("main"),
            "page-a",
            start + Duration::from_millis(100)
        ));
        // A mouse press inside a page that was just shown is the user's and is not swallowed.
        manager.begin_programmatic_page_focus_at(
            Some("main"),
            "page-b",
            start + Duration::from_millis(340),
            false,
        );
        manager.expect_user_page_focus(Some("main"), "page-b");
        assert!(manager.record_user_page_focus_at(
            Some("main"),
            "page-b",
            start + Duration::from_millis(100)
        ));
        // Code may have focused another page unreported since, so a press always reports.
        manager.expect_user_page_focus(Some("main"), "page-b");
        assert!(manager.record_user_page_focus_at(
            Some("main"),
            "page-b",
            start + Duration::from_millis(110)
        ));
        // Secondary window state stays isolated from main.
        assert!(manager.record_user_page_focus_at(
            Some("ws-2"),
            "page-a",
            start + Duration::from_millis(100)
        ));
        // The echo of a page shown without taking the record is dropped, a click back into the
        // earlier page still counts, and the shown page reports again once its window is over.
        manager.begin_programmatic_page_focus_at(
            Some("main"),
            "page-c",
            start + Duration::from_millis(340),
            false,
        );
        assert!(!manager.record_user_page_focus_at(
            Some("main"),
            "page-c",
            start + Duration::from_millis(200)
        ));
        assert!(manager.record_user_page_focus_at(
            Some("main"),
            "page-b",
            start + Duration::from_millis(210)
        ));
        assert!(manager.record_user_page_focus_at(
            Some("main"),
            "page-c",
            start + Duration::from_millis(350)
        ));
        // Removing the session clears its focus record in main.
        manager.remove_session("page-a");
        manager.clear_user_page_focus(Some("main"));
        assert!(manager.record_user_page_focus_at(
            Some("main"),
            "page-b",
            start + Duration::from_millis(400)
        ));
    }
}
