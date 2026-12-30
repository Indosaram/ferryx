//! Now Playing: the media state a tab's page publishes (media-session metadata plus its dominant
//! `<audio>`/`<video>`), and the commands that drive it.
//!
//! Both engines feed the same type. The system webview pushes reports from the page-world
//! reporter inside its guest bridge: page -> `ferryx-intent` -> isolated-world broker -> the
//! `media` trusted-bridge envelope. The Chromium (CEF) engine has no page-world initialization
//! hook on Ferryx's side of the engine protocol (and the engine binary must not change), so the
//! same reporter source is evaluated there with `post = null` through the existing
//! `Runtime.evaluate` page-script path by [`install_engine_media_poller`].
//!
//! Every field comes from the page and is therefore untrusted: lengths are clamped, control
//! characters are stripped, and only http(s) artwork URLs are accepted. Nothing here evaluates
//! a page-provided string.

use std::collections::HashMap;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

/// Tauri event carrying a [`BrowserMediaState`].
pub const BROWSER_MEDIA_STATE_EVENT: &str = "browser_media_state";

/// Envelope kind the reporter's push path posts.
const MEDIA_ENVELOPE_KIND: &str = "media";
const MAX_ENVELOPE_BYTES: usize = 16 * 1024;
/// Rate limit per tab: the reporter is throttled in the page too, but a page can forge the
/// intent, so the host enforces the same ceiling on its own.
pub const MAX_MEDIA_EVENTS_PER_SECOND: usize = 2;

pub const MAX_TITLE_CHARS: usize = 300;
pub const MAX_ARTIST_CHARS: usize = 200;
pub const MAX_ALBUM_CHARS: usize = 200;
pub const MAX_ARTWORK_CHARS: usize = 2048;

/// What a tab currently plays. Serialized camelCase for the UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserMediaState {
    pub browser_id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub artwork_url: String,
    pub playing: bool,
    pub muted: bool,
    pub has_media: bool,
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub position_ms: u64,
    #[serde(default)]
    pub duration_ms: u64,
    #[serde(default)]
    pub can_seek: bool,
    #[serde(default)]
    pub can_previous: bool,
    #[serde(default)]
    pub can_next: bool,
}

impl BrowserMediaState {
    /// A tab with nothing to show. Emitted once when a page that had media loses it.
    pub fn empty(browser_id: &str) -> Self {
        Self {
            browser_id: browser_id.to_string(),
            title: String::new(),
            artist: String::new(),
            album: String::new(),
            artwork_url: String::new(),
            playing: false,
            muted: false,
            has_media: false,
            session_id: String::new(),
            position_ms: 0,
            duration_ms: 0,
            can_seek: false,
            can_previous: false,
            can_next: false,
        }
    }
}

/// The report as the page sends it. Every field is optional on the wire so a partial report is
/// still usable, and unknown fields are refused.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MediaReport {
    #[serde(default)]
    title: String,
    #[serde(default)]
    artist: String,
    #[serde(default)]
    album: String,
    #[serde(default)]
    artwork_url: String,
    #[serde(default)]
    playing: bool,
    #[serde(default)]
    muted: bool,
    #[serde(default)]
    has_media: bool,
    #[serde(default)]
    session_id: String,
    #[serde(default)]
    position_ms: u64,
    #[serde(default)]
    duration_ms: u64,
    #[serde(default)]
    can_seek: bool,
    #[serde(default)]
    can_previous: bool,
    #[serde(default)]
    can_next: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MediaEnvelope {
    v: u32,
    kind: String,
    report: MediaReport,
}

/// Whether `ch` is an invisible direction/zero-width formatting character a page can use to
/// make a title read one way in the Now Playing card and another way in the tab strip.
fn is_invisible_format(ch: char) -> bool {
    matches!(
        ch,
        '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2060}'
    )
}

/// Strips control and invisible formatting characters, collapses runs of whitespace, trims and
/// clamps to `limit` chars.
pub fn clamp_text(raw: &str, limit: usize) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|ch| !is_invisible_format(*ch))
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(limit).collect()
}

/// Only http(s) artwork survives: a `data:` URL from a page is unbounded in a way a URL is not,
/// and the UI only ever renders a remote image.
pub fn clamp_artwork_url(raw: &str) -> String {
    let text = clamp_text(raw, MAX_ARTWORK_CHARS);
    let lower = text.to_ascii_lowercase();
    if !(lower.starts_with("https://") || lower.starts_with("http://")) {
        return String::new();
    }
    text
}

impl MediaReport {
    /// Applies the host's clamps and binds the report to its tab.
    fn sanitize(self, browser_id: &str) -> BrowserMediaState {
        let has_media = self.has_media;
        BrowserMediaState {
            browser_id: browser_id.to_string(),
            title: clamp_text(&self.title, MAX_TITLE_CHARS),
            artist: clamp_text(&self.artist, MAX_ARTIST_CHARS),
            album: clamp_text(&self.album, MAX_ALBUM_CHARS),
            artwork_url: clamp_artwork_url(&self.artwork_url),
            // Nothing is "playing" without media, whatever the report claims.
            playing: has_media && self.playing,
            muted: has_media && self.muted,
            has_media,
            session_id: clamp_text(&self.session_id, 128),
            duration_ms: self.duration_ms.min(604_800_000),
            position_ms: self.position_ms.min(self.duration_ms).min(604_800_000),
            can_seek: has_media && self.can_seek && self.duration_ms > 0,
            can_previous: has_media && self.can_previous,
            can_next: has_media && self.can_next,
        }
    }
}

/// Whether `raw` is a media envelope at all (cheap pre-check before the full parse).
pub fn is_media_envelope(raw: &str) -> bool {
    raw.len() <= MAX_ENVELOPE_BYTES && raw.contains("\"media\"")
}

/// Parses a media envelope and clamps it. `None` for anything malformed.
pub fn parse_media_envelope(raw: &str, browser_id: &str) -> Option<BrowserMediaState> {
    if raw.len() > MAX_ENVELOPE_BYTES {
        return None;
    }
    let envelope: MediaEnvelope = serde_json::from_str(raw).ok()?;
    if envelope.v != 1 || envelope.kind != MEDIA_ENVELOPE_KIND {
        return None;
    }
    Some(envelope.report.sanitize(browser_id))
}

/// The key two reports are compared by: the same key means nothing changed.
pub fn media_state_key(state: &BrowserMediaState) -> String {
    serde_json::to_string(state).expect("media state is serializable")
}

/// Per-tab rate limit plus change detection: at most [`MAX_MEDIA_EVENTS_PER_SECOND`] events in
/// any one-second window, and never twice for the same state.
#[derive(Debug, Default)]
pub struct MediaEventThrottle {
    window_start: Option<Instant>,
    window_count: usize,
    last_key: Option<String>,
}

impl MediaEventThrottle {
    /// Whether this state should become an event at `now`. A suppressed state is not remembered
    /// as sent, so the next tick inside the limit still delivers it.
    pub fn decide(&mut self, state: &BrowserMediaState, now: Instant) -> bool {
        let key = media_state_key(state);
        if self.last_key.as_deref() == Some(key.as_str()) {
            return false;
        }
        let window_expired = self
            .window_start
            .is_none_or(|start| now.saturating_duration_since(start) >= Duration::from_secs(1));
        if window_expired {
            self.window_start = Some(now);
            self.window_count = 0;
        }
        if self.window_count >= MAX_MEDIA_EVENTS_PER_SECOND {
            return false;
        }
        self.window_count += 1;
        self.last_key = Some(key);
        true
    }

    /// The tab went away: the next report from it is a change again.
    pub fn forget(&mut self) {
        self.window_start = None;
        self.window_count = 0;
        self.last_key = None;
    }
}

static THROTTLES: LazyLock<Mutex<HashMap<String, MediaEventThrottle>>> =
    LazyLock::new(Default::default);

/// Emits `browser_media_state` for `state` when it is a change and within the rate limit.
/// Returns whether it was emitted.
pub fn publish<R: tauri::Runtime>(app: &tauri::AppHandle<R>, state: BrowserMediaState) -> bool {
    let now = Instant::now();
    let emit = {
        let mut throttles = THROTTLES.lock();
        throttles
            .entry(state.browser_id.clone())
            .or_default()
            .decide(&state, now)
    };
    if !emit {
        return false;
    }
    use tauri::Emitter;
    let _ = app.emit(BROWSER_MEDIA_STATE_EVENT, &state);
    true
}

/// Drops a closed tab's throttle state.
pub fn forget_browser(browser_id: &str) {
    THROTTLES.lock().remove(browser_id);
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    POLL_SCHEDULER.lock().forget(browser_id);
}

/// Handles the `media` envelope the trusted bridge delivered for `browser_id`.
pub fn handle_media_envelope<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    browser_id: &str,
    raw: &str,
) {
    let Some(state) = parse_media_envelope(raw, browser_id) else {
        tracing::debug!(browser_id = %browser_id, "dropped a malformed media report");
        return;
    };
    publish(app, state);
}

/// One media control the Now Playing card can send. A closed set: the page receives only one of
/// these tokens, never a caller-provided string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaControlAction {
    Play,
    Pause,
    Toggle,
    Mute,
    Unmute,
    Seek,
    Previous,
    Next,
}

impl MediaControlAction {
    pub const ALL: [Self; 8] = [
        Self::Play,
        Self::Pause,
        Self::Toggle,
        Self::Mute,
        Self::Unmute,
        Self::Seek,
        Self::Previous,
        Self::Next,
    ];

    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|action| action.as_str() == raw.trim())
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Play => "play",
            Self::Pause => "pause",
            Self::Toggle => "toggle",
            Self::Mute => "mute",
            Self::Unmute => "unmute",
            Self::Seek => "seek",
            Self::Previous => "previous",
            Self::Next => "next",
        }
    }
}

/// Outcome of one media control, as the page reports it back. Fields the page omits are
/// defaulted, so an engine that answers with a narrower object still parses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserMediaControlResult {
    pub action: String,
    pub applied: bool,
    #[serde(default)]
    pub playing: bool,
    #[serde(default)]
    pub muted: bool,
    #[serde(default)]
    pub has_media: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// The page script that drives the dominant media element. The action is a literal from a closed
/// set, so no page- or caller-provided string is ever spliced into the script body.
pub fn browser_media_control_script(action: MediaControlAction) -> String {
    browser_media_control_script_at(action, 0)
}

/// Upper bound for a seek target: a page cannot be asked to jump further than a week of media.
pub const MAX_SEEK_POSITION_MS: u64 = 604_800_000;

/// Clamps a caller-supplied seek target. Only the number reaches the script, and only after
/// this clamp, so an absurd value cannot become part of the page source.
pub fn clamp_seek_position(position_ms: u64) -> u64 {
    position_ms.min(MAX_SEEK_POSITION_MS)
}

pub fn browser_media_control_script_at(action: MediaControlAction, position_ms: u64) -> String {
    let position_ms = clamp_seek_position(position_ms);
    if matches!(
        action,
        MediaControlAction::Seek | MediaControlAction::Previous | MediaControlAction::Next
    ) {
        let action_name = action.as_str();
        let session_action = match action {
            MediaControlAction::Seek => "seekto",
            MediaControlAction::Previous => "previoustrack",
            _ => "nexttrack",
        };
        // The bridge owns the dispatch: a page's own media-session handler wins, and only a seek
        // falls back to the dominant element's currentTime. Capabilities come from the same
        // bridge, so a button is only ever drawn for an action the page can actually take.
        return format!(
            r#"(() => {{
          const bridge = window.__ferryxMediaSessionBridge;
          try {{
            const applied = typeof bridge?.dispatch === 'function'
              ? bridge.dispatch('{session_action}', {position_ms} / 1000)
              : false;
            if (!applied) return JSON.stringify({{ action: '{action_name}', applied: false, reason: 'unsupported-action' }});
            return JSON.stringify({{ action: '{action_name}', applied: true }});
          }} catch (_) {{ return JSON.stringify({{ action: '{action_name}', applied: false, reason: 'media-action-failed' }}); }}
        }})()"#
        );
    }
    // Only this action's branch is emitted: the script never carries the other controls.
    let branch = match action {
        MediaControlAction::Play => "{\n        const started = target.play();\n        if (started && typeof started.catch === 'function') started.catch(() => {});\n        break;\n      }",
        MediaControlAction::Pause => "target.pause(); break;",
        MediaControlAction::Toggle => {
            "{\n        if (playing(target)) target.pause();\n        else {\n          const started = target.play();\n          if (started && typeof started.catch === 'function') started.catch(() => {});\n        }\n        break;\n      }"
        }
        MediaControlAction::Mute => "target.muted = true; break;",
        MediaControlAction::Unmute => "target.muted = false; break;",
        MediaControlAction::Seek | MediaControlAction::Previous | MediaControlAction::Next => unreachable!(),
    };
    format!(
        r#"(() => {{
  const action = '{action}';
  // The dominant element is chosen exactly like the reporter chooses it: the largest playing
  // one, else the largest one in document order.
  const elements = Array.from(document.querySelectorAll('audio,video'))
    .filter((node) => node.tagName === 'AUDIO' || node.tagName === 'VIDEO');
  if (elements.length === 0) {{
    return JSON.stringify({{ action, applied: false, playing: false, muted: false, hasMedia: false, reason: 'no-media' }});
  }}
  const area = (element) => {{
    const rect = typeof element.getBoundingClientRect === 'function' ? element.getBoundingClientRect() : null;
    if (!rect) return 0;
    return Math.max(0, rect.width) * Math.max(0, rect.height);
  }};
  const playing = (element) => !element.paused && !element.ended && element.readyState > 0;
  const active = elements.filter(playing);
  const target = active.length > 0
    ? active.reduce((best, element) => (area(element) > area(best) ? element : best))
    : elements.reduce((best, element) => (area(element) > area(best) ? element : best));
  try {{
    {branch}
  }} catch (error) {{
    return JSON.stringify({{ action, applied: false, playing: playing(target), muted: target.muted === true, hasMedia: true, reason: String(error) }});
  }}
  return JSON.stringify({{ action, applied: true, playing: playing(target), muted: target.muted === true, hasMedia: true }});
}})()"#,
        action = action.as_str(),
        branch = branch
    )
}

/// The pull form of the shared reporter: one JSON snapshot, used for Chromium engine tabs.
pub fn browser_media_snapshot_script() -> String {
    media_reporter_script("null")
}

pub fn media_reporter_script(post: &str) -> String {
    let reporter = ferryx_browser_engine_protocol::media_reporter_script("null");
    let function = reporter
        .strip_suffix("(null)")
        .or_else(|| reporter.strip_suffix("(null);"))
        .unwrap_or(&reporter);
    format!(
        "({})({}, {})",
        include_str!("media_session_bridge.js"),
        post,
        function
    )
}

/// How often a Chromium engine tab is polled for its media state.
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
const ENGINE_POLL_INTERVAL: Duration = Duration::from_millis(1000);

/// Maximum concurrent CDP `Runtime.evaluate` probes during one media poll tick, so a single
/// hung or slow tab cannot stall healthy tabs.
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
const ENGINE_POLL_CONCURRENCY: usize = 8;

/// Idle hidden tabs (neither visible nor playing/recently playing media) are probed once every
/// `HIDDEN_TAB_BACKOFF_TICKS` ticks (10s at the 1s base interval) instead of every second.
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
const HIDDEN_TAB_BACKOFF_TICKS: u64 = 10;

/// After a tab stops playing or loses media, keep polling it on the 1s cadence for a short grace
/// window so rapid play/pause transitions remain responsive before backing off.
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
const RECENT_MEDIA_GRACE_TICKS: u64 = 5;

#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
#[derive(Debug, Clone)]
struct PollCandidate {
    browser_id: String,
    visible: bool,
    suspended: bool,
}

#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
#[derive(Debug, Default, Clone, Copy)]
struct TabPollMeta {
    last_polled_tick: u64,
    has_media_or_playing: bool,
    last_active_media_tick: Option<u64>,
}

/// Decides which open Chromium engine tabs are due for a media snapshot on each 1s tick:
/// - Suspended tabs are skipped.
/// - Visible tabs, tabs currently playing/holding media, tabs in their recent-media grace window,
///   and newly opened tabs (never probed yet) are polled on the 1s cadence.
/// - Idle hidden tabs back off to once every [`HIDDEN_TAB_BACKOFF_TICKS`] ticks.
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
#[derive(Debug, Default)]
struct EnginePollScheduler {
    tick: u64,
    tabs: HashMap<String, TabPollMeta>,
}

#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
impl EnginePollScheduler {
    fn select_due_tabs(&mut self, candidates: &[PollCandidate]) -> Vec<String> {
        self.tick = self.tick.saturating_add(1);
        let live: std::collections::HashSet<&str> = candidates
            .iter()
            .filter(|c| !c.suspended)
            .map(|c| c.browser_id.as_str())
            .collect();
        self.tabs.retain(|id, _| live.contains(id.as_str()));

        let mut prioritized: Vec<(u8, String)> = Vec::new();
        for candidate in candidates {
            if candidate.suspended {
                continue;
            }
            let tier = match self.tabs.get(&candidate.browser_id) {
                None => Some(if candidate.visible { 0 } else { 1 }),
                Some(meta) => {
                    let in_grace = meta.last_active_media_tick.is_some_and(|last| {
                        self.tick.saturating_sub(last) <= RECENT_MEDIA_GRACE_TICKS
                    });
                    if candidate.visible || meta.has_media_or_playing || in_grace {
                        Some(0)
                    } else if self.tick.saturating_sub(meta.last_polled_tick)
                        >= HIDDEN_TAB_BACKOFF_TICKS
                    {
                        Some(2)
                    } else {
                        None
                    }
                }
            };
            if let Some(priority) = tier {
                let entry = self.tabs.entry(candidate.browser_id.clone()).or_default();
                entry.last_polled_tick = self.tick;
                prioritized.push((priority, candidate.browser_id.clone()));
            }
        }
        prioritized.sort_by_key(|(priority, _)| *priority);
        prioritized.into_iter().map(|(_, id)| id).collect()
    }

    fn record_snapshot(&mut self, browser_id: &str, state: &BrowserMediaState) {
        let entry = self.tabs.entry(browser_id.to_string()).or_default();
        let active = state.playing || state.has_media;
        let was_active = entry.has_media_or_playing;
        entry.has_media_or_playing = active;
        if active || was_active {
            entry.last_active_media_tick = Some(self.tick);
        }
    }

    fn forget(&mut self, browser_id: &str) {
        self.tabs.remove(browser_id);
    }
}

#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
static POLL_SCHEDULER: LazyLock<Mutex<EnginePollScheduler>> = LazyLock::new(Default::default);

/// Runs media probes across `due_tabs` with bounded concurrency, delivering each result to
/// `on_result` as soon as its future resolves so one hung tab never blocks healthy tabs.
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
async fn poll_due_tabs_concurrently<F, Fut, H>(
    due_tabs: Vec<String>,
    concurrency: usize,
    probe: F,
    mut on_result: H,
) where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = Result<BrowserMediaState, crate::browser::BrowserError>>,
    H: FnMut(String, Result<BrowserMediaState, crate::browser::BrowserError>),
{
    use futures_util::stream::{self, StreamExt};

    let limit = concurrency.max(1);
    let mut stream = stream::iter(due_tabs)
        .map(move |browser_id| {
            let fut = probe(browser_id.clone());
            async move { (browser_id, fut.await) }
        })
        .buffer_unordered(limit);

    while let Some((browser_id, result)) = stream.next().await {
        on_result(browser_id, result);
    }
}

/// Keeps `browser_media_state` flowing for Chromium engine tabs, which have no page-world push
/// channel: every second each open engine tab is asked for one snapshot through the existing
/// page-script evaluation path, and the answers go through the same throttle as the webview
/// push. Engine tabs only: a system webview tab pushes its own reports. The poll starts with the
/// first engine tab and parks after the last one closes, so a session without engine tabs never
/// wakes for it. On a build with no engine (a test or headless target) this does nothing.
pub fn install_engine_media_poller<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    manager: std::sync::Arc<crate::browser::manager::BrowserManager>,
) {
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    tauri::async_runtime::spawn(ferryx_foundation::task::boxed(run_engine_poll(
        ENGINE_POLL_INTERVAL,
        crate::browser::cef_engine::wait_for_tabs,
        move || {
            let app = app.clone();
            let manager = std::sync::Arc::clone(&manager);
            async move { poll_engine_tabs(&app, &manager).await }
        },
    )));
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    let _ = (app, manager);
}

/// The poll loop: parks in `wait_for_tabs` whenever no engine tab is open (before every round,
/// so it parks again once the last tab closes), else runs `poll_open_tabs` once per `interval`.
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
async fn run_engine_poll<W, WaitFut, P, PollFut>(
    interval: Duration,
    mut wait_for_tabs: W,
    mut poll_open_tabs: P,
) where
    W: FnMut() -> WaitFut,
    WaitFut: std::future::Future<Output = ()>,
    P: FnMut() -> PollFut,
    PollFut: std::future::Future<Output = ()>,
{
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        wait_for_tabs().await;
        ticker.tick().await;
        poll_open_tabs().await;
    }
}

/// One poll round: selects due engine tabs (visible + active/recent media on the 1s cadence,
/// idle hidden tabs backed off, suspended tabs skipped) and probes them with bounded concurrency.
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
async fn poll_engine_tabs<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    manager: &crate::browser::manager::BrowserManager,
) {
    let candidates: Vec<PollCandidate> = crate::browser::cef_engine::tab_ids()
        .into_iter()
        .filter_map(|browser_id| {
            if manager.suspended_tab(&browser_id).is_some() {
                return Some(PollCandidate {
                    browser_id,
                    visible: false,
                    suspended: true,
                });
            }
            // A tab the manager already dropped needs no snapshot.
            let state = manager.get_state(&browser_id).ok()?;
            Some(PollCandidate {
                browser_id,
                visible: state.visible,
                suspended: false,
            })
        })
        .collect();

    let due_tabs = POLL_SCHEDULER.lock().select_due_tabs(&candidates);
    if due_tabs.is_empty() {
        return;
    }

    poll_due_tabs_concurrently(
        due_tabs,
        ENGINE_POLL_CONCURRENCY,
        |browser_id| async move { engine_media_snapshot(&browser_id).await },
        |browser_id, result| match result {
            Ok(snapshot) => {
                POLL_SCHEDULER
                    .lock()
                    .record_snapshot(&browser_id, &snapshot);
                publish(app, snapshot);
            }
            Err(error) => {
                tracing::trace!(browser_id = %browser_id, %error, "media snapshot unavailable");
            }
        },
    )
    .await;
}

/// One Chromium engine tab's media snapshot. Deliberately NOT the agent's `Runtime.evaluate`
/// params: those claim a user gesture, and a once-a-second poll must never hand the page a
/// fresh transient activation it could spend on autoplay or a popup.
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
async fn engine_media_snapshot(
    browser_id: &str,
) -> Result<BrowserMediaState, crate::browser::BrowserError> {
    let result = crate::browser::cef_engine::devtools(
        browser_id,
        "Runtime.evaluate",
        serde_json::json!({ "expression": browser_media_snapshot_script(), "returnByValue": true }),
        Duration::from_secs(5),
    )
    .await?;
    let raw = crate::browser::agent::cdp::evaluate_result(&result)?;
    let payload = crate::browser::picker::unwrap_eval_json(&raw);
    let report: MediaReport = serde_json::from_str(&payload).map_err(|error| {
        crate::browser::BrowserError::AutomationFailed(format!("invalid media snapshot: {error}"))
    })?;
    Ok(report.sanitize(browser_id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn report(overrides: serde_json::Value) -> String {
        let mut base = json!({
            "title": "Song",
            "artist": "Artist",
            "album": "Album",
            "artworkUrl": "https://cdn.example.com/a.jpg",
            "playing": true,
            "muted": false,
            "hasMedia": true,
        });
        for (key, value) in overrides.as_object().expect("object") {
            base[key] = value.clone();
        }
        json!({ "v": 1, "kind": "media", "report": base }).to_string()
    }

    fn state(playing: bool, title: &str) -> BrowserMediaState {
        BrowserMediaState {
            browser_id: "b1".into(),
            title: title.into(),
            artist: String::new(),
            album: String::new(),
            artwork_url: String::new(),
            playing,
            muted: false,
            has_media: !title.is_empty(),
            session_id: String::new(),
            position_ms: 0,
            duration_ms: 0,
            can_seek: false,
            can_previous: false,
            can_next: false,
        }
    }

    #[test]
    fn state_serializes_with_camel_case_fields() {
        let value = serde_json::to_value(BrowserMediaState {
            browser_id: "b1".into(),
            title: "Song".into(),
            artist: "Artist".into(),
            album: "Album".into(),
            artwork_url: "https://cdn.example.com/a.jpg".into(),
            playing: true,
            muted: false,
            has_media: true,
            session_id: String::new(),
            position_ms: 0,
            duration_ms: 0,
            can_seek: false,
            can_previous: false,
            can_next: false,
        })
        .expect("serialize");
        assert_eq!(
            value,
            json!({
                "browserId": "b1",
                "title": "Song",
                "artist": "Artist",
                "album": "Album",
                "artworkUrl": "https://cdn.example.com/a.jpg",
                "playing": true,
                "muted": false,
                "hasMedia": true,
                "sessionId": "", "positionMs": 0, "durationMs": 0,
                "canSeek": false, "canPrevious": false, "canNext": false,
            })
        );
    }

    #[test]
    fn parses_a_well_formed_media_envelope() {
        let parsed = parse_media_envelope(&report(json!({})), "b1").expect("parse");
        assert_eq!(parsed.browser_id, "b1");
        assert_eq!(parsed.title, "Song");
        assert_eq!(parsed.artist, "Artist");
        assert_eq!(parsed.artwork_url, "https://cdn.example.com/a.jpg");
        assert!(parsed.playing);
        assert!(parsed.has_media);
    }

    #[test]
    fn refuses_wrong_kind_version_and_oversized_bodies() {
        assert!(parse_media_envelope(r#"{"v":1,"kind":"link","report":{}}"#, "b1").is_none());
        assert!(parse_media_envelope(r#"{"v":2,"kind":"media","report":{}}"#, "b1").is_none());
        assert!(parse_media_envelope("not json", "b1").is_none());
        let huge = report(json!({ "title": "x".repeat(MAX_ENVELOPE_BYTES) }));
        assert!(!is_media_envelope(&huge));
        assert!(parse_media_envelope(&huge, "b1").is_none());
    }

    #[test]
    fn clamps_page_text_and_strips_control_characters() {
        let title = "a".repeat(MAX_TITLE_CHARS + 50);
        let parsed = parse_media_envelope(
            &report(json!({
                "title": format!("{title}\u{0}\u{7}b"),
                "artist": "b".repeat(MAX_ARTIST_CHARS + 10),
                "album": "c".repeat(MAX_ALBUM_CHARS + 10),
            })),
            "b1",
        )
        .expect("parse");
        assert!(parsed.title.len() <= MAX_TITLE_CHARS);
        assert!(!parsed.title.contains('\u{0}'));
        assert!(parsed.artist.chars().count() <= MAX_ARTIST_CHARS);
        assert!(parsed.album.chars().count() <= MAX_ALBUM_CHARS);
        // Nothing is playing without media, whatever the report claims.
        let idle =
            parse_media_envelope(&report(json!({ "playing": true, "hasMedia": false })), "b1")
                .expect("parse");
        assert!(!idle.playing);
        assert!(!idle.muted);
    }

    #[test]
    fn only_http_artwork_survives_clamping() {
        for (raw, kept) in [
            ("https://cdn.example.com/a.jpg", true),
            ("http://cdn.example.com/a.jpg", true),
            ("data:image/png;base64,AAAA", false),
            ("javascript:alert(1)", false),
            ("file:///etc/passwd", false),
            ("", false),
        ] {
            let parsed =
                parse_media_envelope(&report(json!({ "artworkUrl": raw })), "b1").expect("parse");
            assert_eq!(parsed.artwork_url.is_empty(), !kept, "{raw}");
        }
        let long = format!(
            "https://cdn.example.com/{}",
            "a".repeat(MAX_ARTWORK_CHARS * 2)
        );
        let parsed =
            parse_media_envelope(&report(json!({ "artworkUrl": long })), "b1").expect("parse");
        assert!(parsed.artwork_url.len() <= MAX_ARTWORK_CHARS);
    }

    #[test]
    fn text_clamping_collapses_whitespace() {
        assert_eq!(clamp_text("  a\n\t b  ", 100), "a b");
        assert_eq!(clamp_text("abc", 2), "ab");
    }

    #[test]
    fn text_clamping_strips_bidi_and_zero_width_characters() {
        // A page can flip the visual order of a title with RTL overrides, or hide a suffix in
        // zero-width characters; neither survives into the card.
        assert_eq!(clamp_text("\u{202e}evil\u{202c} text", 100), "evil text");
        assert_eq!(clamp_text("a\u{200b}b\u{200e}c\u{2060}d", 100), "abcd");
        assert_eq!(clamp_text("\u{2066}\u{2069}kept", 100), "kept");
        assert_eq!(clamp_text("\u{200f}", 100), "");
    }

    #[test]
    fn throttle_emits_only_on_change_and_at_most_twice_a_second() {
        let start = Instant::now();
        let mut throttle = MediaEventThrottle::default();
        assert!(throttle.decide(&state(true, "A"), start));
        // Same state: never repeated, whatever the rate allows.
        assert!(!throttle.decide(&state(true, "A"), start + Duration::from_millis(100)));
        // Second distinct state inside the window: allowed.
        assert!(throttle.decide(&state(false, "A"), start + Duration::from_millis(200)));
        // Third inside the same second: suppressed by the rate limit.
        assert!(!throttle.decide(&state(true, "B"), start + Duration::from_millis(300)));
        // The suppressed state is delivered once the window rolls over.
        assert!(throttle.decide(&state(true, "B"), start + Duration::from_secs(1)));
        assert!(!throttle.decide(&state(true, "B"), start + Duration::from_millis(1100)));
    }

    #[test]
    fn throttle_forgets_a_closed_tab() {
        let start = Instant::now();
        let mut throttle = MediaEventThrottle::default();
        assert!(throttle.decide(&state(true, "A"), start));
        throttle.forget();
        assert!(throttle.decide(&state(true, "A"), start));
    }

    #[test]
    fn control_actions_are_a_closed_set() {
        for action in MediaControlAction::ALL {
            assert_eq!(MediaControlAction::parse(action.as_str()), Some(action));
        }
        assert_eq!(
            MediaControlAction::parse("play"),
            Some(MediaControlAction::Play)
        );
        assert_eq!(
            MediaControlAction::parse("  mute "),
            Some(MediaControlAction::Mute)
        );
        for raw in ["", "eval", "play;alert(1)", "PLAY"] {
            assert_eq!(MediaControlAction::parse(raw), None, "{raw}");
        }
    }

    #[test]
    fn control_script_embeds_only_the_action_token() {
        let play = browser_media_control_script(MediaControlAction::Play);
        assert!(play.contains("const action = 'play';"));
        assert!(play.contains("querySelectorAll('audio,video')"));
        assert!(!play.contains("ACTION"));
        // The mute action never carries another action's body.
        let mute = browser_media_control_script(MediaControlAction::Mute);
        assert!(mute.contains("target.muted = true"));
        assert!(!mute.contains("target.pause()"));
        assert!(!mute.contains("const action = 'toggle';"));
        // Every script reports the same outcome shape, so the command always parses it.
        for action in MediaControlAction::ALL {
            let script = browser_media_control_script(action);
            assert!(script.contains("applied: true"));
            if matches!(
                action,
                MediaControlAction::Play
                    | MediaControlAction::Pause
                    | MediaControlAction::Toggle
                    | MediaControlAction::Mute
                    | MediaControlAction::Unmute
            ) {
                assert!(script.contains("hasMedia: true"));
            }
        }
    }

    #[test]
    fn control_result_round_trips_the_page_report() {
        let parsed: BrowserMediaControlResult = serde_json::from_str(
            r#"{"action":"toggle","applied":true,"playing":false,"muted":true,"hasMedia":true}"#,
        )
        .expect("parse");
        assert_eq!(parsed.action, "toggle");
        assert!(parsed.applied);
        assert!(parsed.muted);
        assert!(parsed.has_media);
        assert_eq!(parsed.reason, None);
        let narrow: BrowserMediaControlResult =
            serde_json::from_str(r#"{"action":"play","applied":false}"#).expect("parse");
        assert!(!narrow.applied);
        assert!(!narrow.playing);
    }

    #[test]
    fn parses_position_duration_and_track_capabilities() {
        let parsed = parse_media_envelope(
            &report(json!({
                "sessionId": "sess-1",
                "positionMs": 42_000,
                "durationMs": 180_000,
                "canSeek": true,
                "canPrevious": true,
                "canNext": false,
            })),
            "b1",
        )
        .expect("parse");
        assert_eq!(parsed.session_id, "sess-1");
        assert_eq!(parsed.position_ms, 42_000);
        assert_eq!(parsed.duration_ms, 180_000);
        assert!(parsed.can_seek);
        assert!(parsed.can_previous);
        assert!(!parsed.can_next);
    }

    #[test]
    fn position_is_clamped_to_the_duration_and_seek_needs_one() {
        // A page can claim a position past its own duration; the card would then draw a bar
        // past its end, so the host clamps it.
        let past_end = parse_media_envelope(
            &report(json!({ "positionMs": 999_000, "durationMs": 60_000, "canSeek": true })),
            "b1",
        )
        .expect("parse");
        assert_eq!(past_end.position_ms, 60_000);
        assert_eq!(past_end.duration_ms, 60_000);
        assert!(past_end.can_seek);

        // No duration means nothing to seek within, whatever the report claims.
        let no_duration = parse_media_envelope(
            &report(json!({ "positionMs": 5_000, "durationMs": 0, "canSeek": true })),
            "b1",
        )
        .expect("parse");
        assert_eq!(no_duration.position_ms, 0);
        assert!(!no_duration.can_seek);

        // Capabilities are meaningless without media.
        let idle = parse_media_envelope(
            &report(json!({
                "hasMedia": false,
                "canPrevious": true,
                "canNext": true,
                "canSeek": true,
                "durationMs": 10_000,
            })),
            "b1",
        )
        .expect("parse");
        assert!(!idle.can_seek);
        assert!(!idle.can_previous);
        assert!(!idle.can_next);
    }

    #[test]
    fn seek_script_carries_only_a_clamped_position() {
        let script = browser_media_control_script_at(MediaControlAction::Seek, 30_000);
        assert!(script.contains("bridge.dispatch('seekto', 30000 / 1000)"));
        assert!(!script.contains("nexttrack"));
        assert!(!script.contains("previoustrack"));

        // An absurd target never reaches the page source at its full value.
        let clamped = browser_media_control_script_at(MediaControlAction::Seek, u64::MAX);
        assert!(clamped.contains(&format!("{} / 1000", MAX_SEEK_POSITION_MS)));
        assert_eq!(clamp_seek_position(u64::MAX), MAX_SEEK_POSITION_MS);
        assert_eq!(clamp_seek_position(1_500), 1_500);

        let next = browser_media_control_script(MediaControlAction::Next);
        assert!(next.contains("bridge.dispatch('nexttrack'"));
        assert!(!next.contains("seekto"));
    }

    /// A local tab set, so these tests never see the process-wide engine tabs of other tests.
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    type TestTabs = std::sync::Arc<(
        parking_lot::Mutex<std::collections::HashMap<String, ()>>,
        tokio::sync::Notify,
    )>;

    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    #[test]
    fn tab_wait_is_pending_while_empty_and_parks_again_after_the_last_tab_closes() {
        use crate::browser::cef_engine::{insert_and_wake, wait_until_any};
        use std::future::Future;
        use std::task::{Context, Poll, Waker};
        let tabs: TestTabs = Default::default();
        let (set, opened) = &*tabs;
        let mut cx = Context::from_waker(Waker::noop());

        let mut first = Box::pin(wait_until_any(set, opened));
        assert!(
            first.as_mut().poll(&mut cx).is_pending(),
            "no tab: the wait parks"
        );
        insert_and_wake(set, opened, "tab-a", ());
        assert_eq!(
            first.as_mut().poll(&mut cx),
            Poll::Ready(()),
            "the first tab wakes it"
        );
        drop(first);

        // A second insert with no waiter leaves a stored permit behind.
        insert_and_wake(set, opened, "tab-b", ());
        assert_eq!(
            Box::pin(wait_until_any(set, opened)).as_mut().poll(&mut cx),
            Poll::Ready(())
        );
        set.lock().clear();
        let mut again = Box::pin(wait_until_any(set, opened));
        assert!(
            again.as_mut().poll(&mut cx).is_pending(),
            "the last tab closed: the wait parks again, stored permit or not"
        );
        insert_and_wake(set, opened, "tab-c", ());
        assert_eq!(again.as_mut().poll(&mut cx), Poll::Ready(()));
    }

    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    #[tokio::test(start_paused = true)]
    async fn engine_poll_runs_only_while_an_engine_tab_is_open() {
        use crate::browser::cef_engine::{insert_and_wake, wait_until_any};
        let tabs: TestTabs = Default::default();
        let (polled_tx, mut polled) = tokio::sync::mpsc::unbounded_channel();
        let waiter = std::sync::Arc::clone(&tabs);
        let poller = tokio::spawn(run_engine_poll(
            ENGINE_POLL_INTERVAL,
            move || {
                let tabs = std::sync::Arc::clone(&waiter);
                async move { wait_until_any(&tabs.0, &tabs.1).await }
            },
            move || {
                let _ = polled_tx.send(());
                async {}
            },
        ));
        // Paused clock: time only jumps once every task is idle, so an elapsed timeout means
        // the loop was parked for that whole virtual minute.
        let idle = Duration::from_secs(60);
        assert!(
            tokio::time::timeout(idle, polled.recv()).await.is_err(),
            "no tab: no poll"
        );

        insert_and_wake(&tabs.0, &tabs.1, "tab", ());
        for _ in 0..3 {
            tokio::time::timeout(ENGINE_POLL_INTERVAL * 2, polled.recv())
                .await
                .expect("an open tab is polled every interval")
                .unwrap();
        }

        tabs.0.lock().clear();
        // At most the round already past its tab check finishes.
        let _ = tokio::time::timeout(ENGINE_POLL_INTERVAL * 2, polled.recv()).await;
        assert!(
            tokio::time::timeout(idle, polled.recv()).await.is_err(),
            "the last tab closed: the poll parks again"
        );
        poller.abort();
    }

    #[test]
    fn snapshot_script_is_the_pull_form_of_the_shared_reporter() {
        let script = browser_media_snapshot_script();
        assert!(script.contains("null"));
        assert!(script.contains("navigator.mediaSession"));
    }

    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    #[test]
    fn scheduler_polls_visible_and_playing_tabs_every_tick_and_backs_off_idle_hidden_tabs() {
        let mut scheduler = EnginePollScheduler::default();
        let mut candidates = Vec::new();
        candidates.push(PollCandidate {
            browser_id: "visible-0".into(),
            visible: true,
            suspended: false,
        });
        candidates.push(PollCandidate {
            browser_id: "playing-0".into(),
            visible: false,
            suspended: false,
        });
        for i in 0..98 {
            candidates.push(PollCandidate {
                browser_id: format!("hidden-{i}"),
                visible: false,
                suspended: false,
            });
        }
        for i in 0..2 {
            candidates.push(PollCandidate {
                browser_id: format!("suspended-{i}"),
                visible: false,
                suspended: true,
            });
        }

        // Tick 1: all 100 live tabs are probed once (visible first); suspended tabs are skipped.
        let tick1 = scheduler.select_due_tabs(&candidates);
        assert_eq!(tick1.len(), 100);
        assert_eq!(tick1[0], "visible-0");
        assert!(!tick1.iter().any(|id| id.starts_with("suspended-")));

        // Record snapshots: only playing-0 has active media.
        scheduler.record_snapshot("visible-0", &BrowserMediaState::empty("visible-0"));
        scheduler.record_snapshot("playing-0", &state(true, "Track"));
        for i in 0..98 {
            let id = format!("hidden-{i}");
            scheduler.record_snapshot(&id, &BrowserMediaState::empty(&id));
        }

        // Ticks 2..=10: only visible-0 and playing-0 are polled; all 98 idle hidden tabs back off.
        for _ in 2..=HIDDEN_TAB_BACKOFF_TICKS {
            let due = scheduler.select_due_tabs(&candidates);
            assert_eq!(due.len(), 2);
            assert!(due.contains(&"visible-0".to_string()));
            assert!(due.contains(&"playing-0".to_string()));
            scheduler.record_snapshot("playing-0", &state(true, "Track"));
        }

        // Tick 11: idle hidden tabs become due again after HIDDEN_TAB_BACKOFF_TICKS ticks.
        let tick11 = scheduler.select_due_tabs(&candidates);
        assert_eq!(tick11.len(), 100);

        // When playing-0 stops, it stays on the 1s cadence during RECENT_MEDIA_GRACE_TICKS,
        // then backs off like any other idle hidden tab.
        scheduler.record_snapshot("playing-0", &BrowserMediaState::empty("playing-0"));
        for _ in 0..RECENT_MEDIA_GRACE_TICKS {
            let due = scheduler.select_due_tabs(&candidates);
            assert!(
                due.contains(&"playing-0".to_string()),
                "recently playing tab stays responsive during grace window"
            );
        }
        let after_grace = scheduler.select_due_tabs(&candidates);
        assert_eq!(after_grace, vec!["visible-0".to_string()]);
    }

    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn bounded_concurrency_prevents_one_hung_tab_from_stalling_healthy_tabs() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let due: Vec<String> = std::iter::once("hung-tab".to_string())
            .chain((0..24).map(|i| format!("healthy-{i}")))
            .collect();
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let started = Instant::now();
        let mut healthy_done_elapsed = Duration::ZERO;
        let mut healthy_count = 0usize;
        let mut hung_failed = false;

        poll_due_tabs_concurrently(
            due,
            ENGINE_POLL_CONCURRENCY,
            |browser_id| {
                let active = Arc::clone(&active);
                let peak = Arc::clone(&peak);
                async move {
                    let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(cur, Ordering::SeqCst);
                    let res = if browser_id == "hung-tab" {
                        tokio::time::sleep(Duration::from_millis(300)).await;
                        Err(crate::browser::BrowserError::AutomationFailed(
                            "timed out".into(),
                        ))
                    } else {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                        Ok(BrowserMediaState::empty(&browser_id))
                    };
                    active.fetch_sub(1, Ordering::SeqCst);
                    res
                }
            },
            |browser_id, result| {
                if browser_id == "hung-tab" {
                    assert!(result.is_err());
                    hung_failed = true;
                } else {
                    assert!(result.is_ok());
                    healthy_count += 1;
                    if healthy_count == 24 {
                        healthy_done_elapsed = started.elapsed();
                    }
                }
            },
        )
        .await;

        assert_eq!(healthy_count, 24);
        assert!(hung_failed);
        assert!(
            peak.load(Ordering::SeqCst) <= ENGINE_POLL_CONCURRENCY,
            "concurrency must stay bounded by ENGINE_POLL_CONCURRENCY"
        );
        assert!(
            healthy_done_elapsed < Duration::from_millis(250),
            "24 healthy tabs must finish before the 300ms hung tab (took {healthy_done_elapsed:?})"
        );
    }

    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    #[ignore = "10WH benchmark"]
    #[tokio::test]
    async fn bench_10wh_poll_engine_tabs_backoff_and_concurrency() {
        let candidates: Vec<PollCandidate> = std::iter::once(PollCandidate {
            browser_id: "visible-0".into(),
            visible: true,
            suspended: false,
        })
        .chain(std::iter::once(PollCandidate {
            browser_id: "playing-0".into(),
            visible: false,
            suspended: false,
        }))
        .chain((0..98).map(|i| PollCandidate {
            browser_id: format!("hidden-{i}"),
            visible: false,
            suspended: false,
        }))
        .collect();

        // Warm scheduler on tick 1 so steady-state tick 2 measures the 1s cadence.
        let mut scheduler = EnginePollScheduler::default();
        let _ = scheduler.select_due_tabs(&candidates);
        scheduler.record_snapshot("visible-0", &BrowserMediaState::empty("visible-0"));
        scheduler.record_snapshot("playing-0", &state(true, "Song"));
        for i in 0..98 {
            let id = format!("hidden-{i}");
            scheduler.record_snapshot(&id, &BrowserMediaState::empty(&id));
        }

        // BEFORE: serial probe of all 100 tabs at 2ms simulated IPC RTT.
        let before_start = Instant::now();
        let mut before_calls = 0usize;
        for c in &candidates {
            tokio::time::sleep(Duration::from_millis(2)).await;
            before_calls += 1;
            let _ = BrowserMediaState::empty(&c.browser_id);
        }
        let before_ms = before_start.elapsed().as_secs_f64() * 1000.0;

        // AFTER: scheduled due tabs + bounded concurrency.
        let after_start = Instant::now();
        let due = scheduler.select_due_tabs(&candidates);
        let mut after_calls = 0usize;
        poll_due_tabs_concurrently(
            due,
            ENGINE_POLL_CONCURRENCY,
            |browser_id| async move {
                tokio::time::sleep(Duration::from_millis(2)).await;
                Ok(BrowserMediaState::empty(&browser_id))
            },
            |_id, _res| {
                after_calls += 1;
            },
        )
        .await;
        let after_ms = after_start.elapsed().as_secs_f64() * 1000.0;
        let speedup = before_ms / after_ms.max(0.001);
        println!(
            "10WH_BENCH media_poll_engine_tabs before_ms={before_ms:.2} after_ms={after_ms:.2} speedup={speedup:.1}x before_calls={before_calls} after_calls={after_calls}"
        );
        assert_eq!(after_calls, 2);
    }
}
