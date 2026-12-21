use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use tauri::{Manager, PhysicalSize, Runtime, Window};

use crate::window_registry::{emit_to_session_owner, window_for_session};

use super::composition::{
    CellMetrics, LogicalBounds, PhysicalBounds, PlatformCompositorDescriptor,
    SurfaceCompositionLayout, SurfacePresentationGeometry,
};
use super::compression::{CompressionScheduler, CompressionStep};
use super::engine::TerminalEngine;
use super::error::NativeTerminalError;
use super::input::{cursor_style_for_focus, NativeTerminalInput};
use super::platform::PlatformCompositorTarget;
use super::renderer::font_manager;
use super::renderer::{NativeTerminalRenderer, RendererConfig, RendererTheme, SelectionSnapshot};
use super::scroll::ScrollbarOverlayState;
use super::snapshot::{CellSnapshot, CellWide, RenderSnapshot};
use super::snapshot_slot::SnapshotSlot;
use super::surface_error::{classify_surface_error, SurfaceFrameAction};
pub use super::surface_snapshot::snapshot_for_layout;
use super::terminal::NativeTerminal;
use super::thread_ownership::{GpuThread, GpuWorker, LentSlot};
use crate::daemon::{DaemonAttachment, DaemonStreamMessage};
use crate::terminal::output_hub::HistorySegment;
use crate::terminal::preferences::cached_terminal_preferences;

pub const NATIVE_TERMINAL_TITLE_EVENT: &str = "native_terminal_title";
pub const NATIVE_TERMINAL_BELL_EVENT: &str = "native_terminal_bell";
pub const NATIVE_TERMINAL_AGENT_STATE_EVENT: &str = "native_terminal_agent_state";
pub const NATIVE_TERMINAL_HIBERNATED_EVENT: &str = "native_terminal_hibernated";

/// Marks a state the agent reported about itself through the Ferryx extension. Such a report is
/// authoritative: screen rules only infer, so once a session speaks for itself the inferred
/// source must never overwrite it.
pub const AGENT_EXTENSION_MANIFEST_ID: &str = "ferryx-extension";

/// Rows of slack below which the viewport counts as bottom-locked: trackpad inertia
/// routinely parks the viewport 1-2 rows short of `.active`, and a resize there must
/// re-lock to the bottom rather than pin the near-bottom row.
const BOTTOM_LOCK_TOLERANCE_ROWS: u64 = 2;
/// A remote session refills its local output hub *after* attach, so its retained scrollback
/// arrives as a burst of streamed frames instead of the single history blob a local attach feeds
/// through `feed_attachment_history`. Painting each frame makes the pane visibly scroll from the
/// top of the scrollback down to the end, so the burst is absorbed instead: frames are fed to the
/// grid without scheduling a paint, and one bottom-locked paint follows once the burst drains.
const REPLAY_ABSORB_IDLE: std::time::Duration = std::time::Duration::from_millis(120);
/// Upper bound on absorbing, so a session that keeps producing output cannot stay unpainted.
const REPLAY_ABSORB_MAX: std::time::Duration = std::time::Duration::from_secs(3);
/// A PTY resize sends SIGWINCH, and full-screen TUIs that render inline (Claude Code, ink, ...)
/// answer it by clearing the screen and reprinting their whole transcript. Painting that reprint
/// chunk by chunk shows the pane scrolling from the top again on every window or pane resize, so
/// output arriving shortly after a resize is absorbed like an attach replay burst.
const RESIZE_REDRAW_ARM_WINDOW: std::time::Duration = std::time::Duration::from_secs(1);
/// Upper bound on absorbing a post-resize redraw; shorter than an attach replay because the
/// pane already shows content and a live stream must not look frozen after a resize.
const RESIZE_REDRAW_ABSORB_MAX: std::time::Duration = std::time::Duration::from_secs(1);
const OUTPUT_BATCH_MAX: usize = 64;
/// How long a pane stays hidden (detached from every window: another tab or workspace) before its
/// session drops the caches that exist only for rendering and compresses its scrollback without
/// waiting for output to go idle. Its GPU host already went with the detach; a quick tab switch
/// back within this window finds everything warm.
const HIDDEN_PANE_RELEASE_DELAY: std::time::Duration = std::time::Duration::from_secs(60);

/// How long a hidden local pane waits before Tier-2 hibernation detaches its GUI daemon stream and
/// drops its GUI-side `NativeTerminal` (`libghostty-vt`) and `SnapshotSlot`.
/// Overridable via `FERRYX_HIDDEN_HIBERNATE_DELAY_SECS` (`"0"` disables hibernation for rollback).
pub const HIDDEN_PANE_HIBERNATE_DELAY: std::time::Duration = std::time::Duration::from_secs(120);

/// Maximum number of hidden local panes kept warm before the oldest eligible hidden panes are
/// hibernated LRU. Overridable via `FERRYX_HIDDEN_WARM_CAP`.
pub const HIDDEN_PANE_WARM_CAP: usize = 6;

const ENV_HIDDEN_HIBERNATE_DELAY_SECS: &str = "FERRYX_HIDDEN_HIBERNATE_DELAY_SECS";
const ENV_HIDDEN_WARM_CAP: &str = "FERRYX_HIDDEN_WARM_CAP";

fn hidden_pane_hibernate_delay_from(value: Option<&str>) -> Option<std::time::Duration> {
    match value.map(str::trim) {
        Some("0") => None,
        Some(raw) if !raw.is_empty() => match raw.parse::<u64>() {
            Ok(0) => None,
            Ok(secs) => Some(std::time::Duration::from_secs(secs)),
            Err(_) => Some(HIDDEN_PANE_HIBERNATE_DELAY),
        },
        _ => Some(HIDDEN_PANE_HIBERNATE_DELAY),
    }
}

fn hidden_pane_hibernate_delay_from_env() -> Option<std::time::Duration> {
    let raw = std::env::var(ENV_HIDDEN_HIBERNATE_DELAY_SECS).ok();
    hidden_pane_hibernate_delay_from(raw.as_deref())
}

fn hidden_pane_warm_cap_from(value: Option<&str>) -> usize {
    match value.map(str::trim) {
        Some(raw) if !raw.is_empty() => raw.parse::<usize>().unwrap_or(HIDDEN_PANE_WARM_CAP),
        _ => HIDDEN_PANE_WARM_CAP,
    }
}

fn hidden_pane_warm_cap_from_env() -> usize {
    let raw = std::env::var(ENV_HIDDEN_WARM_CAP).ok();
    hidden_pane_warm_cap_from(raw.as_deref())
}

/// The pump wakes on an idle stream only for timed work: the end of an armed replay/redraw absorb
/// window or a due scrollback-compression step. It waits for the soonest of them; with none armed
/// it blocks on the stream. Agent state arms nothing here: the daemon reads the screen and sends
/// its verdict on the stream (`AgentScreen`).
fn pump_idle_wakeup(
    absorb_ends_in: Option<std::time::Duration>,
    compression_due: Option<std::time::Duration>,
) -> Option<std::time::Duration> {
    match (absorb_ends_in, compression_due) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// Output restarts the idle compression delay of a visible pane. A pane released while hidden
/// keeps the pass it is in: a pane that keeps printing would otherwise push its deadline back on
/// every batch and never compress. Showing the pane again ends the released state.
fn note_output_activity(
    compression: &mut CompressionScheduler,
    hidden_released: &mut bool,
    surface_attached: impl FnOnce() -> bool,
) {
    let now = std::time::Instant::now();
    if *hidden_released && !surface_attached() {
        compression.mark_background_activity(now);
    } else {
        *hidden_released = false;
        compression.mark_activity(now);
    }
}

/// Whether an output burst is still being absorbed. The window closes on the first gap longer
/// than [`REPLAY_ABSORB_IDLE`], or at `max` for a stream that never goes idle.
fn replay_absorb_continues(
    since_start: std::time::Duration,
    since_last_output: std::time::Duration,
    max: std::time::Duration,
) -> bool {
    since_start < max && since_last_output < REPLAY_ABSORB_IDLE
}

/// How long until [`replay_absorb_continues`] turns false if no more output arrives.
fn replay_absorb_remaining(
    since_start: std::time::Duration,
    since_last_output: std::time::Duration,
    max: std::time::Duration,
) -> std::time::Duration {
    max.saturating_sub(since_start)
        .min(REPLAY_ABSORB_IDLE.saturating_sub(since_last_output))
}

/// Whether a session's Kitty animations may run: only for a pane that owns a surface the last
/// frame did not find occluded. Detached and occluded panes neither tick nor wake the pump.
fn kitty_animation_active(surface_attached: bool, render_suspended: bool) -> bool {
    surface_attached && !render_suspended
}

/// The Kitty animation deadline the pump waits on, or `None` when the pane cannot show it.
fn animation_pump_deadline(
    surface_attached: bool,
    render_suspended: bool,
    deadline: Option<tokio::time::Instant>,
) -> Option<tokio::time::Instant> {
    deadline.filter(|_| kitty_animation_active(surface_attached, render_suspended))
}

pub const NATIVE_TERMINAL_SCROLLBAR_EVENT: &str = "native_terminal_scrollbar";
pub const NATIVE_TERMINAL_FOCUS_EVENT: &str = "native_terminal_focus";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeTerminalFocusPayload {
    pub session_id: String,
}

/// Why a native terminal's output stream ended, so the pane can tell a shell that exited from a
/// daemon that went away. A daemon killed outright sends no frame at all: its end of the attach
/// stream just closes, and that is the only evidence a client gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum NativeTerminalStreamEndCause {
    /// The daemon reported the session's exit.
    Exited,
    /// The stream closed with no exit report: the daemon died or dropped the connection.
    DaemonDisconnected,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeTerminalStreamEndedPayload {
    pub session_id: String,
    pub cause: NativeTerminalStreamEndCause,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeTerminalTitlePayload {
    pub session_id: String,
    pub title: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeTerminalBellPayload {
    pub session_id: String,
    pub count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeTerminalAgentStatePayload {
    pub session_id: String,
    pub state: String,
    pub rule_id: String,
    pub manifest_id: String,
    /// The resolved agent identity on this report. It rides beside `state` because the identity
    /// can change while the activity stands still (a reloaded `omo` pane correcting to `maho`),
    /// and a reducer that only saw activity would swallow that change.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_session: Option<crate::daemon::protocol::AgentProviderSession>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_snapshot: bool,
    /// `protocol` when the pane program reported this state over OSC 7501.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_source: Option<crate::daemon::protocol::AgentStateWireSource>,
    /// How the turn behind an `idle` ended, when the producer said so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<crate::daemon::protocol::AgentOutcome>,
    /// What a `blocked` session needs from the user, when the producer said so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<crate::daemon::protocol::AgentBlockedKind>,
    /// `agent` is the daemon's settled identity for the pane (see
    /// [`agent_identity_is_authoritative`]). The pane identity follows it: a pane is not bound to
    /// the first agent it ran (`claude`, then `codex`), and a frontend that kept its first guess
    /// showed and resumed the wrong agent. Screen guesses never carry this flag.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub authoritative_identity: bool,
}

/// Whether a daemon frame's `agent` is the pane's settled identity rather than a carried-over or
/// partial name.
///
/// The daemon's process walk is proof of which program runs in the pane (a sighting, a release
/// that keeps the agent that just exited, a provider session read from the agent's own process).
/// An agent's own report is proof too. An engine name (`omo`, `pi`) says nothing about the agent
/// running on top of it, so it settles the identity only from a fresh sighting of that process. An OSC 7501 report's `app` is whatever
/// string the program chose, so it never settles the identity.
pub(crate) fn agent_identity_is_authoritative(
    origin: crate::daemon::protocol::AgentStateOrigin,
    agent: Option<&str>,
) -> bool {
    use crate::daemon::protocol::AgentStateOrigin;
    let Some(agent) = agent.map(str::trim).filter(|agent| !agent.is_empty()) else {
        return false;
    };
    // An engine name is the hosted agent's container; only a fresh sighting of the engine
    // process itself (a different program took the pane) may put it in place of another name.
    if crate::agent_detect::is_engine_owned_identity(agent) {
        return origin == AgentStateOrigin::ProcessObserved;
    }
    match origin {
        AgentStateOrigin::ProcessObserved
        | AgentStateOrigin::ProcessReleased
        | AgentStateOrigin::ProcessDiscovered
        | AgentStateOrigin::Agent => true,
        AgentStateOrigin::Protocol | AgentStateOrigin::ManualReset => false,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeTerminalScrollbarPayload {
    pub session_id: String,
    pub total: u64,
    pub offset: u64,
    pub len: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeTerminalHibernatedPayload {
    pub session_id: String,
    pub backend_session_id: String,
}

/// Lightweight metadata retained after Tier-2 hibernation drops a hidden local pane's GUI
/// `NativeTerminal` (`libghostty-vt`), `SnapshotSlot`, and daemon stream/pump tasks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HibernatedSessionRecord {
    pub session_id: String,
    pub backend_session_id: String,
    pub daemon_epoch: u64,
    pub last_sequence: Option<u64>,
    pub hibernated_at: std::time::Instant,
    /// The dropped terminal's screen and scrollback as of `last_sequence`, so a cold reattach
    /// rebuilds the pane the user left and asks the daemon only for what came after. `None` (an
    /// alternate screen, Kitty images, or a reattach that won the race) falls back to the daemon's
    /// full replay, which keeps only its own shorter retained history.
    pub scrollback: Option<Arc<HibernatedScrollback>>,
}

/// A hibernated terminal's reconstruction bytes ([`NativeTerminal::reconstruction_bytes`]),
/// LZ4-compressed, with the size they rebuild at.
#[derive(Debug, PartialEq, Eq)]
pub struct HibernatedScrollback {
    cols: u16,
    rows: u16,
    compressed: Vec<u8>,
}

impl HibernatedScrollback {
    /// `None` when the formatter cannot carry the terminal: an alternate screen (its primary
    /// scrollback is not what the formatter emits) or Kitty images (text only). The daemon's
    /// replay rebuilds those.
    pub(crate) fn capture(terminal: &NativeTerminal) -> Option<Self> {
        if terminal.is_alternate_screen().ok()? {
            return None;
        }
        let usage = terminal.memory_usage().ok()?;
        if usage.primary_image_bytes > 0 || usage.alternate_image_bytes > 0 {
            return None;
        }
        let (cols, rows) = terminal.dimensions().ok()?;
        let bytes = match terminal.reconstruction_bytes() {
            Ok(bytes) => bytes,
            Err(error) => {
                tracing::warn!(
                    %error,
                    "hibernation scrollback capture failed; reattach replays from the daemon"
                );
                return None;
            }
        };
        Some(Self {
            cols,
            rows,
            compressed: lz4_flex::compress_prepend_size(&bytes),
        })
    }

    /// Bytes the record holds in the GUI.
    pub fn compressed_bytes(&self) -> usize {
        self.compressed.len()
    }

    /// A terminal holding the captured screen and scrollback, with the preferences' scrollback
    /// limit set before anything is fed. PTY writes stay suppressed and buffered ones are dropped:
    /// the program already saw this output, so a query in it must not be answered again.
    pub(crate) fn terminal(&self) -> Result<NativeTerminal, NativeTerminalError> {
        let bytes = lz4_flex::decompress_size_prepended(&self.compressed).map_err(|error| {
            NativeTerminalError::InvalidValue(format!("hibernated scrollback: {error}"))
        })?;
        let mut terminal = NativeTerminal::new(self.cols, self.rows)?;
        let _ = terminal.set_scrollback_limit_lines(Some(cached_terminal_preferences().scrollback));
        terminal.set_pty_writes_suppressed(true);
        terminal.feed(&bytes)?;
        terminal.discard_buffered_pty_writes();
        Ok(terminal)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeTerminalEvent {
    Title(NativeTerminalTitlePayload),
    Bell(NativeTerminalBellPayload),
    AgentState(NativeTerminalAgentStatePayload),
    Scrollbar(NativeTerminalScrollbarPayload),
    Hibernated(NativeTerminalHibernatedPayload),
}

pub type NativeTerminalEventSink = Arc<dyn Fn(NativeTerminalEvent) + Send + Sync>;
pub type NativeTerminalPtyResizeSink = Arc<dyn Fn(&str, u16, u16) + Send + Sync>;
/// Asks the PTY owner to make the program repaint at the given size without changing it.
pub type NativeTerminalPtyRedrawSink = Arc<dyn Fn(&str, u16, u16) + Send + Sync>;

fn validate_session_id(session_id: &str) -> Result<(), NativeTerminalError> {
    if session_id.trim().is_empty() {
        return Err(NativeTerminalError::InvalidValue(
            "Native terminal session ID must not be empty".into(),
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq)]
pub struct NativeTerminalBoundsRequest {
    pub session_id: String,
    pub bounds: LogicalBounds,
}

impl NativeTerminalBoundsRequest {
    pub fn layout(
        &self,
        cell_metrics: CellMetrics,
    ) -> Result<SurfaceCompositionLayout, NativeTerminalError> {
        validate_session_id(&self.session_id)?;
        panic_free_layout(&self.bounds, &cell_metrics)
    }
}

fn panic_free_layout(
    bounds: &LogicalBounds,
    cell_metrics: &CellMetrics,
) -> Result<SurfaceCompositionLayout, NativeTerminalError> {
    SurfaceCompositionLayout::compute(bounds, cell_metrics)
}

/// Line `bench/throughput/run.mjs --gui-exe` waits for on stderr to time GUI cold start.
const BENCH_FIRST_FRAME_MARKER: &str = "FERRYX_BENCH_FIRST_FRAME";
static BENCH_FIRST_FRAME_EMITTED: AtomicBool = AtomicBool::new(false);

fn bench_markers_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| bench_markers_enabled_from(std::env::var_os("FERRYX_BENCH_MARKERS")))
}

fn bench_markers_enabled_from(value: Option<std::ffi::OsString>) -> bool {
    value.is_some_and(|v| v == "1")
}

/// The marker owed for this receipt: only with the benchmark variable set, only for a presented
/// frame, and only the first time per process (`emitted` latches).
fn bench_first_frame_marker(
    enabled: bool,
    emitted: &AtomicBool,
    receipt: &NativeTerminalSurfaceReceipt,
) -> Option<&'static str> {
    if !enabled || !receipt.presented || emitted.swap(true, Ordering::SeqCst) {
        return None;
    }
    Some(BENCH_FIRST_FRAME_MARKER)
}

fn emit_bench_first_frame_marker(receipt: &NativeTerminalSurfaceReceipt) {
    if let Some(marker) =
        bench_first_frame_marker(bench_markers_enabled(), &BENCH_FIRST_FRAME_EMITTED, receipt)
    {
        eprintln!("{marker}");
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NativeTerminalSurfaceReceipt {
    pub presented: bool,
    pub render_deferred: bool,
    /// The surface is not visible; no retry may be armed until visibility returns.
    pub render_suspended: bool,
    /// The GPU renderer (pipelines, glyph atlas, image textures) was dropped because the surface
    /// is suspended; it is rebuilt lazily on the next frame.
    pub renderer_released: bool,
    pub cols: u16,
    pub rows: u16,
    pub rebuilt_rows: u16,
    pub reused_rows: u16,
    pub cursor_col: u16,
    pub cursor_row: u16,
    pub cell_width_px: u32,
    pub cell_height_px: u32,
    pub effective_scale_factor: Option<f64>,
}

impl NativeTerminalSurfaceReceipt {
    fn from_snapshot(
        layout: SurfaceCompositionLayout,
        snapshot: &RenderSnapshot,
        rebuilt_rows: u16,
        reused_rows: u16,
        cell_metrics: CellMetrics,
        logical_bounds: Option<LogicalBounds>,
    ) -> Self {
        Self {
            presented: false,
            render_deferred: false,
            render_suspended: false,
            renderer_released: false,
            cols: layout.cols,
            rows: layout.rows,
            rebuilt_rows,
            reused_rows,
            cursor_col: snapshot.cursor.x,
            cursor_row: snapshot.cursor.y,
            cell_width_px: cell_metrics.width_px,
            cell_height_px: cell_metrics.height_px,
            effective_scale_factor: logical_bounds.map(|bounds| bounds.scale_factor),
        }
    }
}

#[cfg(test)]
mod bench_first_frame_marker_tests {
    use super::{
        bench_first_frame_marker, bench_markers_enabled_from, NativeTerminalSurfaceReceipt,
        BENCH_FIRST_FRAME_MARKER,
    };
    use std::sync::atomic::AtomicBool;

    fn receipt(presented: bool) -> NativeTerminalSurfaceReceipt {
        NativeTerminalSurfaceReceipt {
            presented,
            render_deferred: false,
            render_suspended: false,
            renderer_released: false,
            cols: 80,
            rows: 24,
            rebuilt_rows: 24,
            reused_rows: 0,
            cursor_col: 0,
            cursor_row: 0,
            cell_width_px: 8,
            cell_height_px: 16,
            effective_scale_factor: None,
        }
    }

    #[test]
    fn marker_prints_once_for_the_first_presented_frame_with_the_variable_set() {
        let emitted = AtomicBool::new(false);
        assert_eq!(
            bench_first_frame_marker(true, &emitted, &receipt(false)),
            None
        );
        assert_eq!(
            bench_first_frame_marker(true, &emitted, &receipt(true)),
            Some(BENCH_FIRST_FRAME_MARKER)
        );
        assert_eq!(
            bench_first_frame_marker(true, &emitted, &receipt(true)),
            None
        );
    }

    #[test]
    fn marker_never_prints_without_the_variable() {
        let emitted = AtomicBool::new(false);
        assert_eq!(
            bench_first_frame_marker(false, &emitted, &receipt(true)),
            None
        );
        assert_eq!(
            bench_first_frame_marker(false, &emitted, &receipt(true)),
            None
        );
        assert!(!bench_markers_enabled_from(None));
        assert!(!bench_markers_enabled_from(Some("0".into())));
        assert!(!bench_markers_enabled_from(Some("".into())));
        assert!(bench_markers_enabled_from(Some("1".into())));
    }
}

/// Coordinates render scheduling to coalesce rapid bursts of terminal updates
/// into at most one pending main-thread render pass.
const RENDER_IDLE: u8 = 0;
const RENDER_SCHEDULED: u8 = 1;
const RENDERING: u8 = 2;
const RENDER_FOLLOW_UP: u8 = 3;

#[derive(Debug, Default)]
pub struct RenderScheduleCoordinator {
    state: AtomicU8,
    frame_clock: FrameClock,
    ownership: Mutex<u64>,
    #[cfg(feature = "local-split-qa")]
    presentation_claim: Mutex<Option<(String, String)>>,
}

impl RenderScheduleCoordinator {
    pub fn new() -> Self {
        Self {
            state: AtomicU8::new(RENDER_IDLE),
            frame_clock: FrameClock::default(),
            ownership: Mutex::new(0),
            #[cfg(feature = "local-split-qa")]
            presentation_claim: Mutex::new(None),
        }
    }

    /// How long the caller must wait before re-dispatching a frame that failed to present.
    pub fn delay_before_retry(&self) -> std::time::Duration {
        self.frame_clock
            .delay_before_retry(std::time::Instant::now())
    }

    /// Attempts to schedule a render pass.
    ///
    /// Returns `true` if this transition successfully scheduled the render (transitioning
    /// from idle to pending). Output arriving during an active frame marks one coalesced follow-up.
    pub fn schedule_render(&self) -> bool {
        loop {
            let state = self.state.load(Ordering::SeqCst);
            match state {
                RENDER_IDLE => {
                    let mut ownership = self.ownership.lock();
                    if self
                        .state
                        .compare_exchange(
                            RENDER_IDLE,
                            RENDER_SCHEDULED,
                            Ordering::SeqCst,
                            Ordering::SeqCst,
                        )
                        .is_ok()
                    {
                        *ownership = ownership.wrapping_add(1);
                        return true;
                    }
                }
                RENDERING => {
                    if self
                        .state
                        .compare_exchange(
                            RENDERING,
                            RENDER_FOLLOW_UP,
                            Ordering::SeqCst,
                            Ordering::SeqCst,
                        )
                        .is_ok()
                    {
                        return false;
                    }
                }
                RENDER_SCHEDULED | RENDER_FOLLOW_UP => return false,
                _ => unreachable!("invalid render coordinator state"),
            }
        }
    }

    /// Marks a scheduled frame as actively rendering without clearing its pending state.
    pub fn begin_render(&self) -> bool {
        let began = self
            .state
            .compare_exchange(
                RENDER_SCHEDULED,
                RENDERING,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_ok();
        if began {
            self.frame_clock
                .mark_frame_started(std::time::Instant::now());
        }
        began
    }

    /// Completes the active frame.
    ///
    /// Returns `true` when output arrived during rendering and one follow-up frame must run.
    pub fn finish_render(&self) -> bool {
        loop {
            let state = self.state.load(Ordering::SeqCst);
            let (next, follow_up) = match state {
                RENDERING => (RENDER_IDLE, false),
                RENDER_FOLLOW_UP => (RENDER_SCHEDULED, true),
                _ => return false,
            };
            if self
                .state
                .compare_exchange(state, next, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                return follow_up;
            }
        }
    }

    /// Cancels all scheduled or active render work, transitioning back to idle.
    ///
    /// Returns `true` if work was cancelled, or `false` if the coordinator was already idle.
    pub fn consume_render(&self) -> bool {
        let mut ownership = self.ownership.lock();
        *ownership = ownership.wrapping_add(1);
        self.state.swap(RENDER_IDLE, Ordering::SeqCst) != RENDER_IDLE
    }

    #[cfg(any(test, feature = "local-split-qa"))]
    fn begin_owned_render(&self) -> Option<u64> {
        let ownership = self.ownership.lock();
        self.begin_render().then_some(*ownership)
    }

    // Lifecycle cancellation and late GPU callbacks share this lock so an old frame cannot
    // release, finish, or retry a newer attachment's work, including an already active frame.
    fn abandon_render(&self, owner: u64) -> bool {
        let ownership = self.ownership.lock();
        if *ownership != owner {
            return false;
        }
        self.state.swap(RENDER_IDLE, Ordering::SeqCst) != RENDER_IDLE
    }

    fn finish_owned_render(&self, owner: u64, retry: bool) -> bool {
        let mut ownership = self.ownership.lock();
        if *ownership != owner {
            return false;
        }
        loop {
            let state = self.state.load(Ordering::SeqCst);
            let (next, follow_up) = match state {
                RENDERING if retry => (RENDER_SCHEDULED, true),
                RENDERING => (RENDER_IDLE, false),
                RENDER_FOLLOW_UP => (RENDER_SCHEDULED, true),
                _ => return false,
            };
            if self
                .state
                .compare_exchange(state, next, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                if follow_up {
                    *ownership = ownership.wrapping_add(1);
                }
                return follow_up;
            }
        }
    }

    /// Returns `true` if a render pass is scheduled, active, or awaiting a follow-up.
    pub fn is_render_pending(&self) -> bool {
        self.state.load(Ordering::SeqCst) != RENDER_IDLE
    }
}

#[cfg(test)]
mod render_schedule_coordinator_tests {
    use super::RenderScheduleCoordinator;

    #[test]
    fn dropped_frame_retries_without_new_output() {
        let coordinator = RenderScheduleCoordinator::new();
        assert!(coordinator.schedule_render());
        let owner = coordinator.begin_owned_render().unwrap();

        assert!(coordinator.finish_owned_render(owner, true));

        assert!(coordinator.begin_owned_render().is_some());
    }

    #[test]
    fn cancelled_geometry_frame_preserves_requested_follow_up() {
        let coordinator = RenderScheduleCoordinator::new();
        assert!(coordinator.schedule_render());
        let owner = coordinator.begin_owned_render().unwrap();
        assert!(!coordinator.schedule_render());

        assert!(coordinator.finish_owned_render(owner, false));

        assert!(coordinator.begin_owned_render().is_some());
    }

    #[test]
    fn retired_completion_cannot_finish_or_retry_the_live_frame() {
        let coordinator = RenderScheduleCoordinator::new();
        assert!(coordinator.schedule_render());
        let retired = coordinator.begin_owned_render().unwrap();
        coordinator.consume_render();
        assert!(coordinator.schedule_render());
        let current = coordinator.begin_owned_render().unwrap();

        assert!(!coordinator.finish_owned_render(retired, true));

        assert!(coordinator.is_render_pending());
        assert!(!coordinator.finish_owned_render(current, false));
        assert!(!coordinator.is_render_pending());
    }

    #[test]
    fn retired_frame_does_not_cancel_a_new_attachment_already_rendering() {
        // Given an old GPU frame still outstanding across detach and reattach.
        let coordinator = RenderScheduleCoordinator::new();
        assert!(coordinator.schedule_render());
        let retired = coordinator.begin_owned_render().unwrap();
        coordinator.consume_render();
        assert!(coordinator.schedule_render());
        assert!(coordinator.begin_render());
        assert!(!coordinator.schedule_render());

        // When the old frame discovers that its attachment was retired.
        coordinator.abandon_render(retired);

        // Then the live frame still owns its requested follow-up.
        assert!(coordinator.finish_render());
        assert!(coordinator.begin_render());
    }

    #[test]
    fn a_retired_frame_must_not_cancel_the_next_attachments_scheduled_render() {
        // The corruption after a worktree switch away and back. The coordinator is owned by the
        // session, not by the surface, so it is the same object across both attachments.
        let coordinator = RenderScheduleCoordinator::new();

        // Attachment 1 has a frame in flight on the GPU worker.
        assert!(coordinator.schedule_render());
        let retired = coordinator.begin_owned_render().unwrap();

        // Switching away detaches the pane: the lifecycle event cancels attachment 1's work.
        assert!(coordinator.consume_render());

        // Switching back re-attaches and schedules the new attachment's first frame.
        assert!(
            coordinator.schedule_render(),
            "the reattached pane must be able to schedule its first frame"
        );

        // Only now does the GPU worker notice the frame it still holds belongs to the attachment
        // that is gone, and abandons it.
        assert!(
            !coordinator.abandon_render(retired),
            "a frame the coordinator no longer owns must release nothing"
        );

        // The new attachment's frame must survive that, or nothing ever paints it.
        assert!(
            coordinator.begin_render(),
            "a retired frame must not erase the schedule a live attachment is waiting on"
        );
    }

    #[test]
    fn abandoning_a_frame_returns_the_coordinator_to_idle() {
        let coordinator = RenderScheduleCoordinator::new();
        assert!(coordinator.schedule_render());
        let owner = coordinator.begin_owned_render().unwrap();
        assert!(coordinator.abandon_render(owner));
        assert!(
            !coordinator.is_render_pending(),
            "an abandoned frame must not leave the coordinator stuck mid-render"
        );
        assert!(
            coordinator.schedule_render(),
            "a released coordinator must accept the next frame"
        );
    }

    #[test]
    fn abandoning_a_frame_drops_its_own_pending_follow_up() {
        // Output that arrived during the abandoned frame belongs to it, not to a later
        // generation, so it is released with the frame rather than left dangling as a
        // RENDER_SCHEDULED that no dispatch is waiting to pick up.
        let coordinator = RenderScheduleCoordinator::new();
        assert!(coordinator.schedule_render());
        let owner = coordinator.begin_owned_render().unwrap();
        assert!(
            !coordinator.schedule_render(),
            "marks a coalesced follow-up"
        );
        assert!(coordinator.abandon_render(owner));
        assert!(!coordinator.is_render_pending());
    }

    #[test]
    fn superseded_frame_finished_with_retry_keeps_one_renderable_follow_up() {
        // A GPU completion that finds a newer active generation must not leave that
        // generation unrendered: ending the frame with a retry yields exactly one
        // follow-up whether or not output coalesced during the frame.
        let coordinator = RenderScheduleCoordinator::new();
        assert!(coordinator.schedule_render());
        let owner = coordinator.begin_owned_render().unwrap();
        assert!(coordinator.finish_owned_render(owner, true));
        let follow_up = coordinator.begin_owned_render();
        assert!(
            follow_up.is_some(),
            "the newest generation must get a frame"
        );
        assert!(!coordinator.finish_owned_render(follow_up.unwrap(), false));
        assert!(
            !coordinator.is_render_pending(),
            "only one follow-up is scheduled"
        );

        let coalesced = RenderScheduleCoordinator::new();
        assert!(coalesced.schedule_render());
        let owner = coalesced.begin_owned_render().unwrap();
        assert!(
            !coalesced.schedule_render(),
            "newer publish coalesces into the frame"
        );
        assert!(coalesced.finish_owned_render(owner, true));
        assert!(coalesced.begin_owned_render().is_some());
    }
}

pub struct NativeTerminalSession {
    pub terminal: NativeTerminal,
    pub focused: bool,
    pub preedit: Option<String>,
    pub layout: Option<SurfaceCompositionLayout>,
    pub logical_bounds: Option<LogicalBounds>,
    pub cell_metrics: Option<CellMetrics>,
    pub stream_task: Option<tokio::task::JoinHandle<()>>,
    pub pump_task: Option<tokio::task::JoinHandle<()>>,
    pub pty_write_task: Option<tokio::task::JoinHandle<()>>,
    pub is_remote: bool,
    pub remote_generation: Option<u64>,
    pub last_sequence: Option<u64>,
    /// Daemon epoch the applied sequences belong to. Sequence numbers are only comparable within
    /// one epoch, so a changed epoch invalidates `last_sequence` entirely rather than lowering it.
    pub daemon_epoch: u64,
    /// Incremented by every attach. The pump captures its value at spawn and stops applying output
    /// once it no longer matches, so a pump aborted mid-message cannot advance `last_sequence`
    /// past the replay cursor the new attach just established.
    pub pump_generation: u64,
    /// Active 7-field attach tuple binding frontend/pane/binding/attempt to authoritative backend/incarnation/epoch.
    pub active_attach_tuple: Option<crate::daemon::protocol::PaneAttachTuple>,
    /// Attempt generation of the active attachment. Monotonically checked so older completions cannot overwrite newer streams.
    pub attempt_generation: u64,
    /// Incarnation identifier transferred unchanged across handovers.
    pub incarnation: Option<String>,
    pub update_sender: tokio::sync::watch::Sender<()>,
    detach_sender: tokio::sync::watch::Sender<()>,
    pub render_coordinator: Arc<RenderScheduleCoordinator>,
    pub last_agent_activity: Option<crate::agent_detect::AgentActivity>,
    /// Last provider session reported by the agent extension. An agent rotates its conversation
    /// id in place (`/new`) without changing its activity state, so the rotation has to be part
    /// of the change test; otherwise the report is swallowed here and the pane keeps resuming
    /// the conversation it was opened with.
    pub last_provider_session: Option<crate::daemon::protocol::AgentProviderSession>,
    /// Last agent identity this pane forwarded to the reducer. A correction moves the identity
    /// without moving the activity (`omo` -> `maho` at the same idle state), so the repeat test
    /// below has to see it; otherwise the corrected identity is swallowed here and the pane keeps
    /// the stale one for the rest of its life.
    pub last_agent_identity: Option<String>,
    /// The agent the daemon last read on this session's screen (`AgentScreen`). A report that
    /// names only the engine hosting the extension (`omo`, `pi`) or nobody resolves to it.
    pub screen_agent: Option<String>,
    pub last_scrollbar: Option<NativeTerminalScrollbarPayload>,
    pub scrollbar_overlay: ScrollbarOverlayState,
    pub attention_frame: bool,
    /// Set while screen inference is suppressed for this session because a more authoritative
    /// producer owns its state: the agent's own extension reports or a daemon process release
    /// whose leftover screen would otherwise resurrect the activity that just ended. A new
    /// agent process or an explicit manual reset re-enables screen inference.
    pub agent_reports_own_state: bool,
    /// Whether bracketed paste mode (DEC mode 2004) has ever been enabled on this session,
    /// preserved across terminal resets and history re-feeds.
    pub bracketed_paste_seen: bool,
    /// Whether a frontend pane currently owns a compositor surface for this session.
    ///
    /// A session outlives its surface: [`NativeTerminalSurfaceHostState::detach_session`] keeps the
    /// daemon pump running for a backgrounded agent while releasing the GPU host. Geometry updates
    /// that were already in flight when that happened must not resurrect a surface for a pane that
    /// is no longer on screen, so they are rejected with
    /// [`NativeTerminalError::SessionDetached`] instead.
    pub surface_attached: bool,
    pub output_stream_ended: bool,
    pub snapshot_slot: Arc<SnapshotSlot>,
    /// When the grid was last resized for a PTY resize; the pump absorbs the redraw burst that
    /// the resulting SIGWINCH provokes instead of painting it frame by frame.
    pub pty_resized_at: Option<std::time::Instant>,
    /// True when the PTY-owning host owns both history and live VT query replies for this session,
    /// so this native surface must keep PTY writes suppressed.
    pub host_answers_vt_queries: bool,
    /// Monotonic detach sequence for LRU warm-cap eviction (`Some` only while hidden).
    pub hidden_seq: Option<u64>,
    /// When this session became hidden (`!surface_attached`), on the Tokio clock.
    pub hidden_since: Option<tokio::time::Instant>,
    /// Wakes this session's pump to evaluate Tier-2 hibernation (warm-cap LRU or lock release).
    hibernate_notify: Arc<tokio::sync::Notify>,
}

/// Returns `true` only for local daemon PTY sessions. Active SSH, paired-host, and remote
/// sessions are exempt from Tier-2 hibernation so `terminal_remote_status` and paired generation
/// handshakes are never disrupted.
fn is_local_daemon_session(session_id: &str, session: &NativeTerminalSession) -> bool {
    !session.is_remote
        && session.remote_generation.is_none()
        && !crate::terminal::paired_runtime::Runtime::owns(session_id)
        && !session_id.starts_with("ssh:")
}

impl NativeTerminalSession {
    fn owns_replay_request(&self, token: &ReplayRequestToken) -> bool {
        self.pump_generation == token.generation
            && self.active_attach_tuple.as_ref() == token.attach_tuple.as_ref()
            && token
                .attempt_generation
                .is_none_or(|generation| self.attempt_generation == generation)
    }

    pub fn publish_frame(&self) {
        let (Some(layout), Some(logical_bounds)) = (self.layout, self.logical_bounds) else {
            return;
        };
        let Ok(input) = session_render_snapshot(self) else {
            return;
        };
        // The frame covers exactly the output this session had already
        // applied; that is the coverage the private QA frame evidence
        // reports, so it is published with the frame.
        self.snapshot_slot.publish(
            layout,
            logical_bounds,
            input,
            self.active_attach_tuple.clone(),
            self.last_sequence,
        );
    }
}

/// Per-window viewers of one session.
///
/// A backend session keeps exactly ONE daemon attach, pump, VT terminal and attach tuple in this
/// process. Every app window that shows the session owns its own surface host here (frame target,
/// bounds, layout), keyed by window label, and every published frame is presented in each of them.
/// Registering or dropping a viewer never touches the attach tuple, the attempt generation or the
/// pump, so one window can never take a session over from another.
#[derive(Default)]
struct SessionViewers {
    hosts: HashMap<String, NativeTerminalSurfaceHost>,
    /// PTY size policy (tmux "latest"): one PTY has one size, driven by the most recently focused
    /// viewer window. Other viewers render the shared grid at their own bounds (padded or
    /// clipped) and never resize the PTY, so two windows of different sizes cannot ping-pong.
    size_driver: Option<String>,
}

type HostMap = HashMap<String, SessionViewers>;
type SharedHosts = Arc<Mutex<HostMap>>;

fn viewer_host<'a>(
    hosts: &'a HostMap,
    session_id: &str,
    label: &str,
) -> Option<&'a NativeTerminalSurfaceHost> {
    hosts.get(session_id)?.hosts.get(label)
}

fn viewer_host_mut<'a>(
    hosts: &'a mut HostMap,
    session_id: &str,
    label: &str,
) -> Option<&'a mut NativeTerminalSurfaceHost> {
    hosts.get_mut(session_id)?.hosts.get_mut(label)
}

fn session_has_any_host(hosts: &HostMap, session_id: &str) -> bool {
    hosts
        .get(session_id)
        .is_some_and(|viewers| !viewers.hosts.is_empty())
}

/// Installs `host` as the viewer of `session_id` in window `label`. The first viewer of a session
/// drives its PTY size until another viewer is focused.
fn insert_viewer_host<'a>(
    hosts: &'a mut HostMap,
    session_id: &str,
    label: &str,
    host: NativeTerminalSurfaceHost,
) -> &'a mut NativeTerminalSurfaceHost {
    let viewers = hosts.entry(session_id.to_string()).or_default();
    if viewers.size_driver.is_none() {
        viewers.size_driver = Some(label.to_string());
    }
    match viewers.hosts.entry(label.to_string()) {
        std::collections::hash_map::Entry::Occupied(mut entry) => {
            entry.insert(host);
            entry.into_mut()
        }
        std::collections::hash_map::Entry::Vacant(entry) => entry.insert(host),
    }
}

/// Drops one viewer. The size driver moves to a remaining viewer; the session entry goes away
/// with its last viewer. Returns whether a host was removed.
fn remove_viewer_host(hosts: &mut HostMap, session_id: &str, label: &str) -> bool {
    let Some(viewers) = hosts.get_mut(session_id) else {
        return false;
    };
    let removed = viewers.hosts.remove(label).is_some();
    if viewers.size_driver.as_deref() == Some(label) {
        let mut remaining: Vec<&String> = viewers.hosts.keys().collect();
        remaining.sort();
        viewers.size_driver = remaining.first().map(|label| (*label).clone());
    }
    if viewers.hosts.is_empty() {
        hosts.remove(session_id);
    }
    removed
}

/// Window labels presenting `session_id`, sorted for a stable dispatch order.
fn viewer_labels(hosts: &HostMap, session_id: &str) -> Vec<String> {
    let mut labels: Vec<String> = hosts
        .get(session_id)
        .map(|viewers| viewers.hosts.keys().cloned().collect())
        .unwrap_or_default();
    labels.sort();
    labels
}

/// True when the viewer in `label` drives the session's PTY size (or is its only viewer).
fn is_size_driver(hosts: &HostMap, session_id: &str, label: &str) -> bool {
    hosts.get(session_id).is_none_or(|viewers| {
        viewers.hosts.len() <= 1
            || viewers
                .size_driver
                .as_deref()
                .is_none_or(|driver| driver == label)
    })
}

/// The viewer whose GPU leg drives the session's render coordinator for one frame: the requested
/// window when it presents the session (or when the session has no viewer yet, so the first frame
/// lazily creates the surface there as before), else the size driver, else the first viewer.
fn coordinator_leg_label(hosts: &HostMap, session_id: &str, requested: &str) -> String {
    let Some(viewers) = hosts
        .get(session_id)
        .filter(|viewers| !viewers.hosts.is_empty())
    else {
        return requested.to_string();
    };
    if viewers.hosts.contains_key(requested) {
        return requested.to_string();
    }
    if let Some(driver) = viewers
        .size_driver
        .as_ref()
        .filter(|driver| viewers.hosts.contains_key(*driver))
    {
        return driver.clone();
    }
    viewer_labels(hosts, session_id)
        .into_iter()
        .next()
        .unwrap_or_else(|| requested.to_string())
}

/// Geometry a non-driving viewer presents a shared frame at: the session's grid (cols/rows) inside
/// the viewer's own surface size and viewport, padded or clipped instead of resizing the PTY.
fn viewer_frame_geometry(
    host: &NativeTerminalSurfaceHost,
    frame_layout: SurfaceCompositionLayout,
    frame_bounds: LogicalBounds,
) -> (SurfaceCompositionLayout, LogicalBounds) {
    match (host.layout, host.logical_bounds) {
        (Some(own), Some(bounds)) => (
            SurfaceCompositionLayout {
                physical_bounds: own.physical_bounds,
                cols: frame_layout.cols,
                rows: frame_layout.rows,
            },
            bounds,
        ),
        _ => (
            frame_layout,
            host.active_presentation_geometry()
                .resolve(frame_bounds)
                .unwrap_or(frame_bounds),
        ),
    }
}

pub struct NativeTerminalSurfaceHostState {
    // Lock order: hosts, then one session. The sessions map is a leaf lock held only to look up,
    // insert or remove a handle; never wait on a session lock while holding it.
    hosts: SharedHosts,
    sessions: Arc<Mutex<HashMap<String, SessionHandle>>>,
    event_sink: Arc<RwLock<Option<NativeTerminalEventSink>>>,
    pty_resize_sink: Arc<RwLock<Option<NativeTerminalPtyResizeSink>>>,
    pty_redraw_sink: Arc<RwLock<Option<NativeTerminalPtyRedrawSink>>>,
    pending_startups: Arc<Mutex<HashSet<String>>>,
    gpu_worker: Arc<GpuWorker>,
    /// True while a DOM overlay (dialog or search surface) owns input over the
    /// terminal area. macOS keeps surfaces attached underneath such overlays, so
    /// the native scroll-wheel monitor must let the event reach WebKit then.
    dom_overlay_owns_input: Arc<AtomicBool>,
    /// Capability flag gating Tier-2 hibernation. Defaults to `false` (N-1 daemon fallback stays
    /// on Tier-1) until the daemon-wide bell event bridge proves `sessionBellEventsV1`.
    daemon_supports_session_bell_events: Arc<AtomicBool>,
    /// Lightweight records for local sessions hibernated under Tier-2.
    hibernated_sessions: Arc<Mutex<HashMap<String, HibernatedSessionRecord>>>,
    /// Per-session replay-settlement barrier (`false` while cold-reattaching / absorbing replay,
    /// `true` once initial replay completes).
    replay_settlement: Arc<Mutex<HashMap<String, tokio::sync::watch::Sender<bool>>>>,
    /// Per-session active modal/copy/search locks blocking Tier-2 hibernation.
    hibernation_locks: Arc<Mutex<HashMap<String, usize>>>,
    /// Monotonic counter ordering hidden detaches for deterministic LRU warm-cap eviction.
    hidden_seq_counter: Arc<AtomicU64>,
    /// Tier-2 hibernation delay (`None` when disabled via `FERRYX_HIDDEN_HIBERNATE_DELAY_SECS=0`).
    hidden_hibernate_delay: Option<std::time::Duration>,
    /// Maximum number of hidden local panes kept warm before LRU eviction.
    hidden_warm_cap: usize,
}

/// RAII guard preventing a specific session from entering Tier-2 hibernation while an interactive
/// modal, copy, or search operation is active on it.
pub struct HibernationLockGuard {
    state: NativeTerminalSurfaceHostState,
    session_id: String,
}

impl Drop for HibernationLockGuard {
    fn drop(&mut self) {
        let unlocked = {
            let mut locks = self.state.hibernation_locks.lock();
            match locks.get_mut(&self.session_id) {
                Some(count) if *count > 1 => {
                    *count -= 1;
                    false
                }
                Some(_) => {
                    locks.remove(&self.session_id);
                    true
                }
                None => false,
            }
        };
        if unlocked {
            self.state.notify_eligible_hibernation_candidates();
        }
    }
}

fn reset_replay_settled_in(
    replay_settlement: &Mutex<HashMap<String, tokio::sync::watch::Sender<bool>>>,
    session_id: &str,
) {
    let mut guard = replay_settlement.lock();
    guard
        .entry(session_id.to_string())
        .and_modify(|tx| {
            tx.send_replace(false);
        })
        .or_insert_with(|| tokio::sync::watch::channel(false).0);
}

fn mark_replay_settled_in(
    replay_settlement: &Mutex<HashMap<String, tokio::sync::watch::Sender<bool>>>,
    session_id: &str,
) {
    let mut guard = replay_settlement.lock();
    guard
        .entry(session_id.to_string())
        .and_modify(|tx| {
            tx.send_replace(true);
        })
        .or_insert_with(|| tokio::sync::watch::channel(true).0);
}

fn is_session_hibernation_locked(
    hibernation_locks: &Mutex<HashMap<String, usize>>,
    session_id: &str,
) -> bool {
    hibernation_locks
        .lock()
        .get(session_id)
        .copied()
        .unwrap_or(0)
        > 0
}

fn eligible_hidden_local_sessions_locked(
    hosts: &HostMap,
    sessions: &Mutex<HashMap<String, SessionHandle>>,
    hibernation_locks: &Mutex<HashMap<String, usize>>,
) -> Vec<(
    u64,
    Option<tokio::time::Instant>,
    String,
    Arc<tokio::sync::Notify>,
)> {
    let snapshot: Vec<(String, SessionHandle)> = sessions
        .lock()
        .iter()
        .map(|(id, handle)| (id.clone(), Arc::clone(handle)))
        .collect();
    let locked_ids: HashSet<String> = hibernation_locks
        .lock()
        .iter()
        .filter_map(|(id, &count)| (count > 0).then(|| id.clone()))
        .collect();

    let mut eligible = Vec::new();
    for (id, handle) in snapshot {
        if session_has_any_host(hosts, &id) || locked_ids.contains(&id) {
            continue;
        }
        let session = handle.lock();
        if session.surface_attached || !is_local_daemon_session(&id, &session) {
            continue;
        }
        let Some(hidden_seq) = session.hidden_seq else {
            continue;
        };
        eligible.push((
            hidden_seq,
            session.hidden_since,
            id,
            Arc::clone(&session.hibernate_notify),
        ));
    }
    eligible.sort_by_key(|(seq, _, _, _)| *seq);
    eligible
}

#[allow(clippy::too_many_arguments)]
fn try_hibernate_session(
    hosts: &SharedHosts,
    sessions: &Mutex<HashMap<String, SessionHandle>>,
    hibernated_sessions: &Mutex<HashMap<String, HibernatedSessionRecord>>,
    replay_settlement: &Mutex<HashMap<String, tokio::sync::watch::Sender<bool>>>,
    hibernation_locks: &Mutex<HashMap<String, usize>>,
    daemon_supports_session_bell_events: &AtomicBool,
    dom_overlay_owns_input: &AtomicBool,
    hidden_hibernate_delay: Option<std::time::Duration>,
    hidden_warm_cap: usize,
    session_id: &str,
    owner: (u64, &Arc<SnapshotSlot>),
) -> Option<NativeTerminalHibernatedPayload> {
    let delay = hidden_hibernate_delay?;
    if !daemon_supports_session_bell_events.load(Ordering::Acquire) {
        return None;
    }
    if dom_overlay_owns_input.load(Ordering::Relaxed) {
        return None;
    }

    let hosts_guard = hosts.lock();
    if session_has_any_host(&hosts_guard, session_id) {
        return None;
    }
    if is_session_hibernation_locked(hibernation_locks, session_id) {
        return None;
    }

    // Evaluate warm-cap LRU eligibility before locking this session so we never hold two session
    // locks simultaneously (preserving the `hosts -> one session` lock order).
    let eligible = eligible_hidden_local_sessions_locked(&hosts_guard, sessions, hibernation_locks);
    let excess = eligible.len().saturating_sub(hidden_warm_cap);
    let exceeds_warm_cap = eligible
        .iter()
        .take(excess)
        .any(|(_, _, id, _)| id == session_id);

    let handle = sessions.lock().get(session_id).cloned()?;
    let mut session = handle.lock();
    if session.pump_generation != owner.0 || !Arc::ptr_eq(&session.snapshot_slot, owner.1) {
        return None;
    }
    if !sessions
        .lock()
        .get(session_id)
        .is_some_and(|current| Arc::ptr_eq(current, &handle))
    {
        return None;
    }
    if session.surface_attached || !is_local_daemon_session(session_id, &session) {
        return None;
    }
    let now = tokio::time::Instant::now();
    let ttl_expired = session
        .hidden_since
        .is_some_and(|since| now.saturating_duration_since(since) >= delay);
    if !ttl_expired && !exceeds_warm_cap {
        return None;
    }

    let backend_session_id = session
        .active_attach_tuple
        .as_ref()
        .map(|tuple| tuple.backend_session_id.clone())
        .unwrap_or_else(|| session_id.to_string());
    let record = HibernatedSessionRecord {
        session_id: session_id.to_string(),
        backend_session_id: backend_session_id.clone(),
        daemon_epoch: session.daemon_epoch,
        last_sequence: session.last_sequence,
        hibernated_at: std::time::Instant::now(),
        scrollback: None,
    };
    let hibernated_at = record.hibernated_at;

    {
        let mut map = sessions.lock();
        if map
            .get(session_id)
            .is_some_and(|current| Arc::ptr_eq(current, &handle))
        {
            map.remove(session_id);
        }
    }
    session.snapshot_slot.set_attached(false);
    session.render_coordinator.consume_render();
    if let Some(task) = session.stream_task.take() {
        task.abort();
    }
    if let Some(task) = session.pty_write_task.take() {
        task.abort();
    }
    // Detach self handle without aborting: the caller breaks out of the pump loop immediately and
    // drops its SnapshotSlot + stream channel before emitting `native_terminal_hibernated`.
    let _ = session.pump_task.take();

    hibernated_sessions
        .lock()
        .insert(session_id.to_string(), record);
    reset_replay_settled_in(replay_settlement, session_id);

    // The formatter pass and the VT teardown both run after the hosts lock is released: the
    // main-thread render path takes it. The session is out of the map and its tasks are gone, so
    // nothing else changes the terminal meanwhile.
    drop(hosts_guard);
    if let Some(scrollback) = HibernatedScrollback::capture(&session.terminal) {
        // A cold reattach that took the record in between already replayed from the daemon.
        if let Some(record) = hibernated_sessions
            .lock()
            .get_mut(session_id)
            .filter(|record| record.hibernated_at == hibernated_at)
        {
            record.scrollback = Some(Arc::new(scrollback));
        }
    }
    drop(session);
    // `handle` is the last reference to the session, so dropping it tears down the whole VT and its
    // scrollback.
    drop(handle);

    Some(NativeTerminalHibernatedPayload {
        session_id: session_id.to_string(),
        backend_session_id,
    })
}

impl NativeTerminalSurfaceHostState {
    pub fn gpu_worker(&self) -> &Arc<GpuWorker> {
        &self.gpu_worker
    }

    /// Records whether the connected daemon supports daemon-wide session bell events
    /// (`sessionBellEventsV1`). Tier-2 hibernation stays fail-closed on Tier-1 while `false`.
    pub fn set_daemon_supports_session_bell_events(&self, supported: bool) {
        self.daemon_supports_session_bell_events
            .store(supported, Ordering::Release);
        if supported {
            self.notify_eligible_hibernation_candidates();
        }
    }

    pub fn daemon_supports_session_bell_events(&self) -> bool {
        self.daemon_supports_session_bell_events
            .load(Ordering::Acquire)
    }

    pub fn hidden_hibernate_delay(&self) -> Option<std::time::Duration> {
        self.hidden_hibernate_delay
    }

    pub fn hidden_warm_cap(&self) -> usize {
        self.hidden_warm_cap
    }

    pub fn is_hibernated(&self, session_id: &str) -> bool {
        self.hibernated_sessions.lock().contains_key(session_id)
    }

    pub fn hibernated_session_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.hibernated_sessions.lock().keys().cloned().collect();
        ids.sort();
        ids
    }

    pub fn hibernated_count(&self) -> usize {
        self.hibernated_sessions.lock().len()
    }

    pub fn hibernated_record(&self, session_id: &str) -> Option<HibernatedSessionRecord> {
        self.hibernated_sessions.lock().get(session_id).cloned()
    }

    pub fn clear_hibernated_session(&self, session_id: &str) -> Option<HibernatedSessionRecord> {
        self.hibernated_sessions.lock().remove(session_id)
    }

    /// Puts back the record a cold reattach took with [`Self::clear_hibernated_session`] when that
    /// attach failed, so the pane stays hibernated (daemon bell relay, memory receipt, search
    /// fallback) instead of being neither attached nor hibernated. A session that is live again
    /// (a concurrent attach won) keeps its terminal and the record is dropped. Returns whether the
    /// record was restored.
    pub fn restore_hibernated_session(&self, record: HibernatedSessionRecord) -> bool {
        // Checked and inserted under the sessions map lock, so an attach that registers the
        // session cannot slip in between and end up live and hibernated at once.
        let sessions = self.sessions.lock();
        if sessions.contains_key(&record.session_id) {
            return false;
        }
        self.hibernated_sessions
            .lock()
            .insert(record.session_id.clone(), record);
        true
    }

    /// Relays a daemon-wide `SubscribeSessionBells` BEL to the pane of a hibernated session, the
    /// only pane whose own stream no longer carries it. An attached or warm hidden pane already
    /// rang through its pump, so relaying there would ring twice. `session_id` is the daemon's
    /// (backend) id. Returns whether an event was emitted.
    pub fn relay_daemon_bell<R: Runtime>(
        &self,
        app: Option<&tauri::AppHandle<R>>,
        session_id: &str,
        count: u64,
    ) -> bool {
        if count == 0 {
            return false;
        }
        let pane_session = {
            let hibernated = self.hibernated_sessions.lock();
            if hibernated.contains_key(session_id) {
                Some(session_id.to_string())
            } else {
                hibernated
                    .values()
                    .find(|record| record.backend_session_id == session_id)
                    .map(|record| record.session_id.clone())
            }
        };
        let Some(pane_session) = pane_session else {
            return false;
        };
        emit_native_terminal_event(
            app,
            &self.event_sink,
            NativeTerminalEvent::Bell(NativeTerminalBellPayload {
                session_id: pane_session,
                count,
            }),
        );
        true
    }

    #[cfg(test)]
    pub(crate) fn insert_hibernated_session_for_test(&self, record: HibernatedSessionRecord) {
        self.hibernated_sessions
            .lock()
            .insert(record.session_id.clone(), record);
    }

    /// Acquires a per-session lock blocking Tier-2 hibernation (for modal/copy/search flows).
    pub fn acquire_hibernation_lock(&self, session_id: &str) -> HibernationLockGuard {
        {
            let mut locks = self.hibernation_locks.lock();
            *locks.entry(session_id.to_string()).or_insert(0) += 1;
        }
        HibernationLockGuard {
            state: self.clone(),
            session_id: session_id.to_string(),
        }
    }

    pub fn has_hibernation_lock(&self, session_id: &str) -> bool {
        is_session_hibernation_locked(&self.hibernation_locks, session_id)
    }

    /// Clears the replay-settlement barrier for `session_id` (used when cold-reattaching or
    /// starting a fresh attach replay).
    pub fn reset_replay_settled(&self, session_id: &str) {
        reset_replay_settled_in(&self.replay_settlement, session_id);
    }

    /// Signals that initial attach replay absorption has completed for `session_id`.
    pub fn mark_replay_settled(&self, session_id: &str) {
        mark_replay_settled_in(&self.replay_settlement, session_id);
    }

    /// Synchronous pollable check for `qa_barrier.rs`'s `std::thread` polling loop.
    pub fn is_replay_settled(&self, session_id: &str) -> bool {
        self.replay_settlement
            .lock()
            .get(session_id)
            .is_some_and(|tx| *tx.borrow())
    }

    /// Asynchronously waits until initial attach replay completes for `session_id`, or `timeout`
    /// elapses (returns `true` if settled, `false` on timeout or session teardown).
    pub async fn wait_replay_settled(
        &self,
        session_id: &str,
        timeout: std::time::Duration,
    ) -> bool {
        let mut rx = {
            let mut guard = self.replay_settlement.lock();
            let tx = guard
                .entry(session_id.to_string())
                .or_insert_with(|| tokio::sync::watch::channel(false).0);
            if *tx.borrow() {
                return true;
            }
            tx.subscribe()
        };
        tokio::time::timeout(timeout, async move {
            loop {
                if *rx.borrow_and_update() {
                    return true;
                }
                if rx.changed().await.is_err() {
                    return false;
                }
            }
        })
        .await
        .unwrap_or(false)
    }

    fn next_hidden_seq(&self) -> u64 {
        self.hidden_seq_counter.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn notify_eligible_hibernation_candidates(&self) {
        let hosts = self.hosts.lock();
        self.notify_eligible_hibernation_candidates_locked(&hosts);
    }

    fn notify_eligible_hibernation_candidates_locked(&self, hosts: &HostMap) {
        let Some(delay) = self.hidden_hibernate_delay else {
            return;
        };
        if !self.daemon_supports_session_bell_events() || self.dom_overlay_owns_input() {
            return;
        }
        let eligible =
            eligible_hidden_local_sessions_locked(hosts, &self.sessions, &self.hibernation_locks);
        let excess = eligible.len().saturating_sub(self.hidden_warm_cap);
        let now = tokio::time::Instant::now();
        for (idx, (_, hidden_since, _, notify)) in eligible.iter().enumerate() {
            let ttl_expired =
                hidden_since.is_some_and(|since| now.saturating_duration_since(since) >= delay);
            if idx < excess || ttl_expired {
                notify.notify_one();
            }
        }
    }

    /// Records whether a DOM overlay currently owns input over the terminal area.
    ///
    /// The flag is shared by every clone of this state so the AppKit wheel monitor
    /// observes the frontend's current owner instead of its own copy.
    pub fn set_dom_overlay_owns_input(&self, owns_input: bool) {
        self.dom_overlay_owns_input
            .store(owns_input, Ordering::Relaxed);
        if !owns_input {
            self.notify_eligible_hibernation_candidates();
        }
    }

    pub fn dom_overlay_owns_input(&self) -> bool {
        self.dom_overlay_owns_input.load(Ordering::Relaxed)
    }

    pub fn session_snapshot_slot(&self, session_id: &str) -> Option<Arc<SnapshotSlot>> {
        read_session(&self.sessions, session_id, |s| Arc::clone(&s.snapshot_slot))
    }

    fn session(&self, session_id: &str) -> Option<SessionHandle> {
        session_handle(&self.sessions, session_id)
    }

    fn attached_render_target(
        &self,
        session_id: &str,
    ) -> Option<(Arc<RenderScheduleCoordinator>, Arc<SnapshotSlot>)> {
        let handle = self.session(session_id)?;
        let session = handle.lock();
        session.surface_attached.then(|| {
            (
                Arc::clone(&session.render_coordinator),
                Arc::clone(&session.snapshot_slot),
            )
        })
    }

    fn session_handles(&self) -> Vec<(String, SessionHandle)> {
        self.sessions
            .lock()
            .iter()
            .map(|(id, session)| (id.clone(), Arc::clone(session)))
            .collect()
    }

    /// Marks a session as freshly spawned so its initial startup VT queries (e.g. CPR) are preserved.
    pub fn mark_pending_startup(&self, session_id: &str) {
        self.pending_startups.lock().insert(session_id.to_string());
    }

    /// Checks if a session has an unconsumed pending startup marker.
    pub fn is_pending_startup(&self, session_id: &str) -> bool {
        self.pending_startups.lock().contains(session_id)
    }

    /// Consumes the pending startup marker if present.
    pub fn consume_pending_startup(&self, session_id: &str) -> bool {
        self.pending_startups.lock().remove(session_id)
    }

    /// Clears any pending startup markers for a session.
    pub fn clear_pending_session(&self, session_id: &str) {
        self.pending_startups.lock().remove(session_id);
    }
}

/// Cross-lane frame-submission evidence. The terminal layer owns the
/// `marker-output` receipt and reads this sidecar (its own `FRAME_SUBMITTED_FILE`
/// in `terminal/qa_liveness.rs`); the native lane is its only writer.
#[cfg(feature = "local-split-qa")]
const QA_FRAME_SUBMITTED_FILE: &str = "frame-submitted.jsonl";

/// Receipt name the runner awaits when an older attempt is fenced off.
#[cfg(feature = "local-split-qa")]
pub const STALE_RECEIPT_REJECTED_BARRIER: &str = "stale-receipt-rejected";

/// Receipt name the runner awaits when a legitimate reattach reuses the backend.
#[cfg(feature = "local-split-qa")]
pub const REATTACH_MARKER_BARRIER: &str = "reattach-marker";

/// Runner->product control that asks for a stale attempt against the live binding
/// (`barrierHub.command('trigger-stale-binding', ...)` in
/// `scripts/lib/qa-scenarios/lifecycle-scenarios.mjs`). The command names the
/// identity field the stale attempt must differ in.
#[cfg(feature = "local-split-qa")]
const TRIGGER_STALE_BINDING: &str = "trigger-stale-binding";

/// Identity fields a stale attempt can really be rejected on by the REGISTRATION
/// fence, i.e. exactly the fields `pane_liveness_registration_matches` compares.
/// `incarnation`/`backendSessionId` are refused earlier by the detach guard (which
/// settles nothing) and `daemonEpoch` is not compared by that fence at all, so a
/// command naming one of those is reported instead of being simulated.
#[cfg(feature = "local-split-qa")]
const STALE_BINDING_MUTABLE_FIELDS: [&str; 4] = [
    "attemptGeneration",
    "frontendSessionId",
    "paneIdentity",
    "bindingKey",
];

/// Bounded wait for the released frame's real presentation. The settlement
/// subscribes to the slot's presentation channel BEFORE the release-driven
/// dispatch and then awaits that signal, so the receipt reports a presentation
/// that really happened instead of racing one.
#[cfg(feature = "local-split-qa")]
const PRESENTATION_SETTLE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(2_000);

/// Missing-field list for an honestly partial liveness snapshot. Mirrors
/// `QaBarrierChannel`'s own `evidence_missing_fields` (private to
/// `ipc/qa_barrier.rs`): an `Unknown` verdict is reported with the exact fields
/// this layer could not observe instead of a forced verdict.
#[cfg(feature = "local-split-qa")]
fn qa_missing_liveness_fields(
    snapshot: &crate::ipc::debug::PaneLivenessSnapshot,
) -> Vec<&'static str> {
    let mut missing = Vec::new();
    if snapshot.daemon_epoch.is_none() {
        missing.push("daemonEpoch");
    }
    if snapshot.reader_paused.is_none() {
        missing.push("readerPaused");
    }
    if snapshot.kernel_stopped.is_none() {
        missing.push("kernelStopped");
    }
    if snapshot.suspended.is_none() {
        missing.push("suspended");
    }
    if snapshot.presentation_receipt_received.is_none() {
        missing.push("presentationReceiptReceived");
    }
    missing
}

/// The liveness snapshot the render coordinator can honestly attest: session
/// identity plus the REAL pending state of its own coordinator. The daemon-owned
/// suspension/reader observations are not reachable from here and stay `None`,
/// which the classifier reports as `Unknown` with `evidenceMissing` instead of
/// as a positive recovery.
#[cfg(feature = "local-split-qa")]
fn qa_coordinator_snapshot(
    session_id: &str,
    render_pending: bool,
) -> crate::ipc::debug::PaneLivenessSnapshot {
    crate::ipc::debug::PaneLivenessSnapshot {
        telemetry_available: true,
        session_id: Some(session_id.to_string()),
        vt_session_id: Some(session_id.to_string()),
        has_unpresented_frames: Some(render_pending),
        ..Default::default()
    }
}

/// Which field of the seven-field identity really diverged, so a rejection
/// reason names the field that failed instead of a generic message.
#[cfg(feature = "local-split-qa")]
fn qa_tuple_mismatch_field(
    stale: Option<&crate::daemon::protocol::PaneAttachTuple>,
    active: Option<&crate::daemon::protocol::PaneAttachTuple>,
) -> &'static str {
    let (Some(stale), Some(active)) = (stale, active) else {
        return "attachTuple";
    };
    if stale.backend_session_id != active.backend_session_id {
        return "backendSessionId";
    }
    if stale.incarnation != active.incarnation {
        return "incarnation";
    }
    if stale.daemon_epoch != active.daemon_epoch {
        return "daemonEpoch";
    }
    if stale.frontend_session_id != active.frontend_session_id {
        return "frontendSessionId";
    }
    if stale.pane_identity != active.pane_identity {
        return "paneIdentity";
    }
    if stale.binding_key != active.binding_key {
        return "bindingKey";
    }
    if stale.attempt_generation != active.attempt_generation {
        return "attemptGeneration";
    }
    "attachTuple"
}

/// The fields `pane_liveness_registration_matches` actually fences, so a
/// registration rejection names the field that really failed it.
#[cfg(feature = "local-split-qa")]
fn qa_registration_mismatch_field(
    active: &crate::daemon::protocol::PaneAttachTuple,
    incoming: &crate::daemon::protocol::PaneAttachTuple,
) -> &'static str {
    if active.backend_session_id != incoming.backend_session_id {
        return "backendSessionId";
    }
    if active.incarnation != incoming.incarnation {
        return "incarnation";
    }
    if active.frontend_session_id != incoming.frontend_session_id {
        return "frontendSessionId";
    }
    if active.pane_identity != incoming.pane_identity {
        return "paneIdentity";
    }
    if active.binding_key != incoming.binding_key {
        return "bindingKey";
    }
    "attemptGeneration"
}

/// `presentation` barrier, positive branch: the product's OWN
/// `PanePresentationReceipt` is emitted verbatim.
///
/// The runner's `requireSevenTupleReceipt` reads the authoritative seven-field
/// identity off `attachTuple`, so the real value the product already sends to
/// the frontend is the only payload that can satisfy it; nothing here is
/// synthesized, and a frame without an attach tuple emits nothing at all.
#[cfg(feature = "local-split-qa")]
fn emit_native_presentation_receipt_qa(
    channel: &std::sync::Arc<crate::ipc::qa_barrier::QaBarrierChannel>,
    session_id: &str,
    frame_generation: u64,
    frame_epoch: u64,
    receipt: &NativeTerminalSurfaceReceipt,
    presentation_receipt: &crate::daemon::protocol::PanePresentationReceipt,
) {
    // No correlation identity means no correlatable line: refuse to write one
    // rather than invent an operation nonce the runner would reject.
    let Some(operation_id) = channel
        .spec(crate::ipc::qa_barrier::PRESENTATION_BARRIER)
        .map(|s| s.operation_id)
        .or_else(|| channel.operation_id())
    else {
        return;
    };
    let mut payload = serde_json::to_value(presentation_receipt).unwrap_or_default();
    let Some(fields) = payload.as_object_mut() else {
        return;
    };
    // `attachTuple` and `presented` are the real receipt's own values; the rest
    // is the render observation that accompanied the accepted presentation.
    fields.insert("sessionId".into(), serde_json::json!(session_id));
    fields.insert(
        "stage".into(),
        serde_json::json!("native_presentation_settled"),
    );
    fields.insert(
        "frameGeneration".into(),
        serde_json::json!(frame_generation),
    );
    fields.insert("frameEpoch".into(), serde_json::json!(frame_epoch));
    fields.insert("frameSubmitted".into(), serde_json::json!(true));
    fields.insert("cols".into(), serde_json::json!(receipt.cols));
    fields.insert("rows".into(), serde_json::json!(receipt.rows));
    fields.insert(
        "rebuiltRows".into(),
        serde_json::json!(receipt.rebuilt_rows),
    );
    fields.insert("reusedRows".into(), serde_json::json!(receipt.reused_rows));
    fields.insert("cursorCol".into(), serde_json::json!(receipt.cursor_col));
    fields.insert("cursorRow".into(), serde_json::json!(receipt.cursor_row));
    fields.insert(
        "cellWidthPx".into(),
        serde_json::json!(receipt.cell_width_px),
    );
    fields.insert(
        "cellHeightPx".into(),
        serde_json::json!(receipt.cell_height_px),
    );
    fields.insert(
        "effectiveScaleFactor".into(),
        serde_json::json!(receipt.effective_scale_factor),
    );
    fields.insert(
        "presentationEvidence".into(),
        serde_json::json!("native-presented"),
    );
    fields.insert(
        "producerComponent".into(),
        serde_json::json!("surface-host-gpu-render"),
    );
    schedule_native_qa_receipt(
        channel,
        crate::ipc::qa_barrier::PRESENTATION_BARRIER,
        &operation_id,
        payload,
    );
}

/// The stale attempt the runner asked for: the live binding with exactly the
/// named identity field changed. `None` for a field the registration fence does
/// not compare, or for a generation that cannot be made strictly older.
#[cfg(feature = "local-split-qa")]
fn mutate_attach_tuple_field(
    active: &crate::daemon::protocol::PaneAttachTuple,
    field: &str,
) -> Option<crate::daemon::protocol::PaneAttachTuple> {
    let mut stale = active.clone();
    match field {
        // The fence requires the incoming generation to continue the live one; an
        // older generation is exactly the stale attempt the scenario means.
        "attemptGeneration" => {
            stale.attempt_generation = active.attempt_generation.checked_sub(1)?;
        }
        "frontendSessionId" => {
            stale.frontend_session_id = format!("{}-stale", active.frontend_session_id);
        }
        "paneIdentity" => {
            stale.pane_identity = format!("{}-stale", active.pane_identity);
        }
        "bindingKey" => {
            stale.binding_key = format!("{}-stale", active.binding_key);
        }
        _ => return None,
    }
    Some(stale)
}

/// `presentation` barrier, released branch: the SAME owned frame was handed to
/// the real coordinator path. Written only after that frame's real presentation
/// was observed (the watch is subscribed before the dispatch), and it reports
/// the coordinator's measured pending state, the frame's own presentation receipt
/// and the daemon's reader/kernel facts that were really observed. Those daemon
/// facts are what a positive recovery verdict rests on: a fact the daemon did not
/// report stays unobserved, which keeps the verdict `Unknown` with
/// `evidenceMissing` instead of turning a missing observation into a pass.
#[cfg(feature = "local-split-qa")]
fn emit_presentation_released_settlement_qa(
    channel: &Arc<crate::ipc::qa_barrier::QaBarrierChannel>,
    session_id: &str,
    operation_id: &str,
    coordinator: &RenderScheduleCoordinator,
    frame_presented: bool,
    daemon_facts: Option<&crate::ipc::qa_barrier::QaDaemonLiveness>,
) {
    use crate::ipc::debug::{classify_pane_liveness, PaneLivenessVerdict};
    use crate::ipc::qa_barrier::verdict_str;
    let render_pending_after = coordinator.is_render_pending();
    let mut snapshot = qa_coordinator_snapshot(session_id, render_pending_after);
    // The presentation watch was subscribed BEFORE the release-driven dispatch, so
    // whether THIS frame's own receipt arrived is a real observation too.
    snapshot.presentation_receipt_received = Some(frame_presented);
    if let Some(facts) = daemon_facts {
        facts.apply(&mut snapshot);
    }
    let verdict = classify_pane_liveness(&snapshot);
    let missing = qa_missing_liveness_fields(&snapshot);
    channel.append_receipt(
        crate::ipc::qa_barrier::PRESENTATION_BARRIER,
        operation_id,
        serde_json::json!({
            "sessionId": session_id,
            "stage": "presentation_frame_settled",
            "classifierVerdict": verdict_str(verdict),
            "evidenceMissing": verdict == PaneLivenessVerdict::Unknown,
            "evidenceMissingFields": missing,
            "stageProgress": {
                "frameConsumed": !render_pending_after,
                "renderPendingAfter": render_pending_after,
                "releaseOutcome": "released",
            },
            "framePresented": frame_presented,
            "daemonFacts": daemon_facts
                .map(|facts| serde_json::to_value(facts).unwrap_or(serde_json::Value::Null)),
            "snapshot": serde_json::to_value(&snapshot).unwrap_or(serde_json::Value::Null),
            "coordinatorEvidence": "coordinator-consumed",
            "presentationEvidence": "coordinator-consumed",
            "producerComponent": NativeTerminalSurfaceHostState::PRESENTATION_PRODUCER_ID,
        }),
    );
}

/// `stale-receipt-rejected`: an older attempt's completion or install was
/// refused by the binding fence. The reason names the real divergence.
#[cfg(feature = "local-split-qa")]
fn emit_stale_receipt_rejected_qa(
    channel: &Arc<crate::ipc::qa_barrier::QaBarrierChannel>,
    session_id: &str,
    reason: String,
    mismatched_field: &'static str,
    stale_tuple: Option<&crate::daemon::protocol::PaneAttachTuple>,
    active_tuple: Option<&crate::daemon::protocol::PaneAttachTuple>,
) {
    // A scenario that pre-arms no barrier still settles a correlatable line, so
    // the operation nonce comes from the private env here; without one no line
    // is written at all.
    let Some(operation_id) = channel.operation_id() else {
        return;
    };
    schedule_native_qa_receipt(
        channel,
        STALE_RECEIPT_REJECTED_BARRIER,
        &operation_id,
        serde_json::json!({
            "sessionId": session_id,
            "backendSessionId": stale_tuple
                .or(active_tuple)
                .map(|tuple| tuple.backend_session_id.clone()),
            "stage": "stale_receipt_rejected",
            "rejected": true,
            "reason": reason,
            "mismatchedField": mismatched_field,
            "attemptGeneration": stale_tuple.map(|tuple| tuple.attempt_generation),
            "staleAttachTuple": stale_tuple,
            "activeAttachTuple": active_tuple,
            "producerComponent": "surface-host-render-coordinator",
        }),
    );
}

/// `stale-receipt-rejected` for a delayed POSITIVE completion whose frame is no
/// longer the current submission: the render-path half of the fence.
#[cfg(feature = "local-split-qa")]
fn emit_stale_completion_rejected_qa(
    channel: &Arc<crate::ipc::qa_barrier::QaBarrierChannel>,
    session_id: &str,
    current_generation: Option<u64>,
    current_tuple: Option<&crate::daemon::protocol::PaneAttachTuple>,
    frame_generation: u64,
    stale_tuple: Option<&crate::daemon::protocol::PaneAttachTuple>,
) {
    let (reason, field) = match current_generation {
        None => (
            "delayed positive receipt rejected: no live submission remains for the session"
                .to_string(),
            "frameGeneration",
        ),
        Some(generation) if generation != frame_generation => (
            format!(
                "delayed positive receipt rejected: frame generation {frame_generation} superseded by live generation {generation}"
            ),
            "frameGeneration",
        ),
        Some(_) => {
            let field = qa_tuple_mismatch_field(stale_tuple, current_tuple);
            (
                format!("delayed positive receipt rejected by the binding fence: {field} mismatch"),
                field,
            )
        }
    };
    emit_stale_receipt_rejected_qa(
        channel,
        session_id,
        reason,
        field,
        stale_tuple,
        current_tuple,
    );
}

/// `stale-receipt-rejected` for an older ATTEMPT that cannot install itself over
/// the live binding: the registration-path half of the fence.
#[cfg(feature = "local-split-qa")]
fn emit_stale_registration_rejected_qa(
    session_id: &str,
    active: Option<&crate::daemon::protocol::PaneAttachTuple>,
    incoming: &crate::daemon::protocol::PaneAttachTuple,
) {
    let Some(channel) = crate::ipc::qa_barrier::active_channel() else {
        return;
    };
    let field = match active {
        Some(active) => qa_registration_mismatch_field(active, incoming),
        None => "attemptGeneration",
    };
    emit_stale_receipt_rejected_qa(
        &channel,
        session_id,
        format!(
            "registration rejected: attempt generation {} does not continue the live binding ({field} mismatch)",
            incoming.attempt_generation
        ),
        field,
        Some(incoming),
        active,
    );
}

/// `reattach-marker`: a legitimate reattach reinstalled the surface and stream
/// for the SAME backend, and the live binding is reported verbatim.
#[cfg(feature = "local-split-qa")]
fn emit_reattach_marker_qa(
    channel: &Arc<crate::ipc::qa_barrier::QaBarrierChannel>,
    session_id: &str,
    tuple: &crate::daemon::protocol::PaneAttachTuple,
    bounds_applied: bool,
) {
    let Some(operation_id) = channel.operation_id() else {
        return;
    };
    schedule_native_qa_receipt(
        channel,
        REATTACH_MARKER_BARRIER,
        &operation_id,
        serde_json::json!({
            "sessionId": session_id,
            "backendSessionId": tuple.backend_session_id,
            "incarnation": tuple.incarnation,
            "daemonEpoch": tuple.daemon_epoch,
            "frontendSessionId": tuple.frontend_session_id,
            "paneIdentity": tuple.pane_identity,
            "bindingKey": tuple.binding_key,
            "attemptGeneration": tuple.attempt_generation,
            "attachTuple": tuple,
            "reattached": true,
            // The native reattach reinstalls the surface and stream of an
            // existing backend; this layer owns no PTY, so it created none.
            "newPtyCreated": false,
            "boundsApplied": bounds_applied,
            "producerComponent": "surface-host-reattach",
        }),
    );
}

/// `marker-output`'s `frameSubmitted` half, in the cross-lane contract the
/// terminal layer owns: one correlated JSON object per REAL frame submission,
/// appended to `<barrier dir>/frame-submitted.jsonl`. Its observer only honors a
/// record whose run/operation/session match and whose `coveredSequence` reaches
/// the marker occurrence's own hub sequence, so this is evidence, never a flag.
/// The native lane never writes the `marker-output` receipt itself: the terminal
/// lane owns that file and its line indices.
#[cfg(feature = "local-split-qa")]
fn qa_frame_submission_record(
    run_id: &str,
    operation_id: &str,
    session_id: &str,
    covered_sequence: u64,
) -> serde_json::Value {
    serde_json::json!({
        "runId": run_id,
        "operationId": operation_id,
        "sessionId": session_id,
        "coveredSequence": covered_sequence,
        "producerComponent": "surface-host-gpu-render",
    })
}

#[cfg(feature = "local-split-qa")]
fn append_qa_frame_submission(dir: &std::path::Path, record: &serde_json::Value) -> bool {
    let mut line = record.to_string();
    line.push('\n');
    use std::io::Write as _;
    match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(QA_FRAME_SUBMITTED_FILE))
    {
        Ok(mut file) => file.write_all(line.as_bytes()).is_ok(),
        Err(_) => false,
    }
}

#[cfg(feature = "local-split-qa")]
#[derive(Default)]
struct GuiMutationState {
    next_seq: u64,
    requests: Vec<serde_json::Value>,
    deliveries: Vec<serde_json::Value>,
}

#[cfg(feature = "local-split-qa")]
static GUI_MUTATIONS: std::sync::OnceLock<std::sync::Mutex<GuiMutationState>> =
    std::sync::OnceLock::new();

#[cfg(feature = "local-split-qa")]
fn gui_mutations() -> &'static std::sync::Mutex<GuiMutationState> {
    GUI_MUTATIONS.get_or_init(|| std::sync::Mutex::new(GuiMutationState::default()))
}

#[cfg(feature = "local-split-qa")]
static GUI_CONTROL_STARTED: std::sync::OnceLock<()> = std::sync::OnceLock::new();

#[cfg(feature = "local-split-qa")]
pub fn ensure_gui_owner_control_started() {
    GUI_CONTROL_STARTED.get_or_init(|| {
        if let Some(channel) = crate::ipc::qa_barrier::active_channel() {
            std::thread::Builder::new()
                .name("ferryx-qa-gui-owner-control".into())
                .spawn(move || run_gui_owner_control(channel))
                .ok();
        }
    });
}

#[cfg(not(feature = "local-split-qa"))]
pub fn ensure_gui_owner_control_started() {}

#[cfg(feature = "local-split-qa")]
fn run_gui_owner_control(channel: Arc<crate::ipc::qa_barrier::QaBarrierChannel>) {
    let Ok(dir) = std::env::var("FERRYX_QA_BARRIER_DIR") else {
        return;
    };
    if dir.trim().is_empty() {
        return;
    }
    let dir = std::path::PathBuf::from(dir);
    let mut baseline_seq: u64 = 0;
    let mut last_command_seq: u64 = 0;

    loop {
        std::thread::sleep(std::time::Duration::from_millis(25));
        let Some(op_id) = channel.operation_id() else {
            continue;
        };

        // Process gui-owner-open command independently of frame arrival
        let open_path = dir.join("gui-owner-open.request.json");
        if let Ok(text) = std::fs::read_to_string(&open_path) {
            if let Ok(req) = serde_json::from_str::<serde_json::Value>(&text) {
                if req.get("runId").and_then(|v| v.as_str()) == Some(channel.run_id())
                    && req.get("operationId").and_then(|v| v.as_str()) == Some(op_id.as_str())
                {
                    let cmd_seq = req.get("commandSeq").and_then(|v| v.as_u64()).unwrap_or(1);
                    if cmd_seq > last_command_seq {
                        last_command_seq = cmd_seq;
                        baseline_seq = gui_mutations().lock().unwrap().next_seq;
                        let ack = serde_json::json!({
                            "commandId": format!("ack-gui-open-{cmd_seq}"),
                            "accepted": true,
                            "commandSeq": cmd_seq
                        });
                        let _ = crate::ipc::qa_barrier::write_json_atomic(
                            &dir,
                            &format!("gui-owner-open.ack.{cmd_seq}.json"),
                            &ack,
                        );
                    }
                }
            }
        }

        // Process gui-owner-read command independently of frame arrival
        let read_path = dir.join("gui-owner-read.request.json");
        if let Ok(text) = std::fs::read_to_string(&read_path) {
            if let Ok(req) = serde_json::from_str::<serde_json::Value>(&text) {
                if req.get("runId").and_then(|v| v.as_str()) == Some(channel.run_id())
                    && req.get("operationId").and_then(|v| v.as_str()) == Some(op_id.as_str())
                {
                    let cmd_seq = req.get("commandSeq").and_then(|v| v.as_u64()).unwrap_or(2);
                    if cmd_seq > last_command_seq {
                        last_command_seq = cmd_seq;
                        let audit_id = req
                            .get("auditId")
                            .and_then(|v| v.as_str())
                            .unwrap_or("audit-gui");
                        let (interval_requests, interval_deliveries) = {
                            let state = gui_mutations().lock().unwrap();
                            let reqs: Vec<serde_json::Value> = state
                                .requests
                                .iter()
                                .filter(|r| r["seq"].as_u64().unwrap_or(0) > baseline_seq)
                                .cloned()
                                .collect();
                            let dels: Vec<serde_json::Value> = state
                                .deliveries
                                .iter()
                                .filter(|d| d["seq"].as_u64().unwrap_or(0) > baseline_seq)
                                .cloned()
                                .collect();
                            (reqs, dels)
                        };
                        let _ = write_gui_presentation_audit_packet(
                            &channel,
                            audit_id,
                            &op_id,
                            baseline_seq,
                            interval_requests,
                            interval_deliveries,
                            false,
                        );
                        let ack = serde_json::json!({
                            "commandId": format!("ack-gui-read-{cmd_seq}"),
                            "accepted": true,
                            "commandSeq": cmd_seq
                        });
                        let _ = crate::ipc::qa_barrier::write_json_atomic(
                            &dir,
                            &format!("gui-owner-read.ack.{cmd_seq}.json"),
                            &ack,
                        );
                    }
                }
            }
        }

        // Process gui-owner-close command independently of frame arrival
        let close_path = dir.join("gui-owner-close.request.json");
        if let Ok(text) = std::fs::read_to_string(&close_path) {
            if let Ok(req) = serde_json::from_str::<serde_json::Value>(&text) {
                if req.get("runId").and_then(|v| v.as_str()) == Some(channel.run_id())
                    && req.get("operationId").and_then(|v| v.as_str()) == Some(op_id.as_str())
                {
                    let cmd_seq = req.get("commandSeq").and_then(|v| v.as_u64()).unwrap_or(3);
                    if cmd_seq > last_command_seq {
                        last_command_seq = cmd_seq;
                        let audit_id = req
                            .get("auditId")
                            .and_then(|v| v.as_str())
                            .unwrap_or("audit-gui");
                        let (interval_requests, interval_deliveries) = {
                            let state = gui_mutations().lock().unwrap();
                            let reqs: Vec<serde_json::Value> = state
                                .requests
                                .iter()
                                .filter(|r| r["seq"].as_u64().unwrap_or(0) > baseline_seq)
                                .cloned()
                                .collect();
                            let dels: Vec<serde_json::Value> = state
                                .deliveries
                                .iter()
                                .filter(|d| d["seq"].as_u64().unwrap_or(0) > baseline_seq)
                                .cloned()
                                .collect();
                            (reqs, dels)
                        };
                        let _ = write_gui_presentation_audit_packet(
                            &channel,
                            audit_id,
                            &op_id,
                            baseline_seq,
                            interval_requests,
                            interval_deliveries,
                            true,
                        );
                        let ack = serde_json::json!({
                            "commandId": format!("ack-gui-close-{cmd_seq}"),
                            "accepted": true,
                            "commandSeq": cmd_seq
                        });
                        let _ = crate::ipc::qa_barrier::write_json_atomic(
                            &dir,
                            &format!("gui-owner-close.ack.{cmd_seq}.json"),
                            &ack,
                        );
                    }
                }
            }
        }
    }
}

/// Ingress request producer for GUI terminal input.
#[cfg(feature = "local-split-qa")]
pub fn record_gui_terminal_input_request(session_id: &str, data: &str) -> String {
    ensure_gui_owner_control_started();
    let mut state = gui_mutations().lock().unwrap();
    state.next_seq += 1;
    let seq = state.next_seq;
    let mutation_id = format!("gui-req-{session_id}-{seq}");
    let row = serde_json::json!({
        "ownerId": format!("gui:{}", std::process::id()),
        "pid": std::process::id(),
        "executable": std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
        "processStart": "gui-start",
        "seq": seq,
        "kind": "request",
        "channel": "mutation",
        "sessionId": session_id,
        "mutationId": mutation_id,
        "payload": {
            "bytesLen": data.len()
        }
    });
    state.requests.push(row);
    mutation_id
}

/// Delivery producer for GUI terminal write acknowledging backend acceptance on the mutation channel.
#[cfg(feature = "local-split-qa")]
pub fn record_gui_terminal_write_delivery(session_id: &str, mutation_id: &str) {
    let mut state = gui_mutations().lock().unwrap();
    state.next_seq += 1;
    let seq = state.next_seq;
    let row = serde_json::json!({
        "ownerId": format!("gui:{}", std::process::id()),
        "pid": std::process::id(),
        "executable": std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
        "processStart": "gui-start",
        "seq": seq,
        "kind": "delivery",
        "channel": "mutation",
        "sessionId": session_id,
        "mutationId": mutation_id,
        "payload": {
            "accepted": true
        }
    });
    state.deliveries.push(row);
}

#[cfg(feature = "local-split-qa")]
fn schedule_native_frame_submitted_qa(
    channel: &Arc<crate::ipc::qa_barrier::QaBarrierChannel>,
    session_id: &str,
    covered_sequence: u64,
) {
    ensure_gui_owner_control_started();
    let Ok(dir) = std::env::var("FERRYX_QA_BARRIER_DIR") else {
        return;
    };
    if dir.trim().is_empty() {
        return;
    }
    let Some(operation_id) = channel.operation_id() else {
        return;
    };
    let record = qa_frame_submission_record(
        channel.run_id(),
        &operation_id,
        session_id,
        covered_sequence,
    );
    let dir = std::path::PathBuf::from(dir);
    let sess_id = session_id.to_string();
    tauri::async_runtime::spawn_blocking(move || {
        let _ = append_qa_frame_submission(&dir, &record);

        // Record physical frame presentation delivery on separate presentation channel (never marks mutation input delivered)
        let mut state = gui_mutations().lock().unwrap();
        state.next_seq += 1;
        let seq = state.next_seq;
        let delivery_val = serde_json::json!({
            "ownerId": format!("gui:{}", std::process::id()),
            "pid": std::process::id(),
            "executable": std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
            "processStart": "gui-start",
            "seq": seq,
            "kind": "delivery",
            "channel": "presentation",
            "sessionId": sess_id,
            "coveredSequence": covered_sequence,
            "mutationId": format!("gui-pres-{sess_id}-{covered_sequence}"),
            "payload": {
                "rendered": true
            }
        });
        state.deliveries.push(delivery_val);
    });
}

#[cfg(feature = "local-split-qa")]
fn schedule_native_qa_receipt(
    channel: &Arc<crate::ipc::qa_barrier::QaBarrierChannel>,
    name: &str,
    operation_id: &str,
    payload: serde_json::Value,
) {
    let channel = Arc::clone(channel);
    let name = name.to_string();
    let operation_id = operation_id.to_string();
    tauri::async_runtime::spawn_blocking(move || {
        channel.append_receipt(&name, &operation_id, payload);
    });
}

#[cfg(feature = "local-split-qa")]
pub fn write_gui_presentation_audit_packet(
    channel: &Arc<crate::ipc::qa_barrier::QaBarrierChannel>,
    audit_id: &str,
    operation_id: &str,
    baseline_seq: u64,
    requests: Vec<serde_json::Value>,
    deliveries: Vec<serde_json::Value>,
    complete: bool,
) -> Result<serde_json::Value, String> {
    let Ok(dir) = std::env::var("FERRYX_QA_BARRIER_DIR") else {
        return Err("Missing FERRYX_QA_BARRIER_DIR".into());
    };
    let dir = std::path::PathBuf::from(dir);
    let owner_id = format!("gui:{}:{}", channel.run_id(), std::process::id());
    let end_seq = baseline_seq + (requests.len() + deliveries.len()) as u64;
    let complete = complete
        && requests.iter().all(|req| {
            req.get("mutationId").is_some_and(|token| {
                deliveries.iter().any(|del| {
                    del.get("mutationId") == Some(token)
                        && (req.get("channel").is_none()
                            || del.get("channel") == req.get("channel"))
                })
            })
        });
    let packet = serde_json::json!({
        "auditId": audit_id,
        "owner": {
            "ownerId": owner_id,
            "pid": std::process::id(),
            "executable": std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
            "processStart": "gui-start".to_string(),
            "component": "gui"
        },
        "baselineSeq": baseline_seq,
        "endSeq": end_seq,
        "complete": complete,
        "runId": channel.run_id(),
        "operationId": operation_id,
        "requests": requests,
        "deliveries": deliveries
    });
    crate::ipc::qa_barrier::write_json_atomic(&dir, "gui-owner-audit.json", &packet)
        .map_err(|e| e.to_string())?;
    Ok(packet)
}

fn dispatch_scheduled_render<R: Runtime>(
    window: Window<R>,
    hosts: SharedHosts,
    slot: Arc<SnapshotSlot>,
    session_id: String,
    coordinator: Arc<RenderScheduleCoordinator>,
    gpu_worker: Arc<GpuWorker>,
) {
    let owner = *coordinator.ownership.lock();
    dispatch_owned_render(
        window,
        hosts,
        slot,
        session_id,
        coordinator,
        gpu_worker,
        owner,
    );
}

fn dispatch_owned_render<R: Runtime>(
    window: Window<R>,
    hosts: SharedHosts,
    slot: Arc<SnapshotSlot>,
    session_id: String,
    coordinator: Arc<RenderScheduleCoordinator>,
    gpu_worker: Arc<GpuWorker>,
    dispatch_owner: u64,
) {
    #[cfg(feature = "local-split-qa")]
    if let Some(channel) = crate::ipc::qa_barrier::active_channel() {
        if let Some(spec) = channel.spec(crate::ipc::qa_barrier::PRESENTATION_BARRIER) {
            // The runner's bind file is read and its bound ack written with
            // synchronous file I/O, so the armed path runs on its own task
            // instead of the runtime worker that drove this frame. The unarmed
            // path (production, and every launch without an armed presentation
            // barrier) still dispatches inline below; the deferral is one task
            // hop, on the QA-armed path only.
            tauri::async_runtime::spawn(dispatch_armed_presentation_barrier(
                window,
                hosts,
                slot,
                session_id,
                coordinator,
                gpu_worker,
                dispatch_owner,
                channel,
                spec,
            ));
            return;
        }
    }

    dispatch_owned_render_inner(
        window,
        hosts,
        slot,
        session_id,
        coordinator,
        gpu_worker,
        dispatch_owner,
    );
}

/// The QA-armed presentation hold, spawned by `dispatch_owned_render` when the
/// runner armed the `presentation` barrier. Adopting the runner's bind is
/// synchronous file I/O, so it must not run on the runtime worker that drove the
/// frame; the body below is the armed branch moved out verbatim.
#[cfg(feature = "local-split-qa")]
#[allow(clippy::too_many_arguments)]
async fn dispatch_armed_presentation_barrier<R: Runtime>(
    window: Window<R>,
    hosts: SharedHosts,
    slot: Arc<SnapshotSlot>,
    session_id: String,
    coordinator: Arc<RenderScheduleCoordinator>,
    gpu_worker: Arc<GpuWorker>,
    dispatch_owner: u64,
    channel: Arc<crate::ipc::qa_barrier::QaBarrierChannel>,
    spec: crate::ipc::qa_barrier::ArmSpec,
) {
    // The runner binds this barrier to the backend session it really
    // created (`bindBackendSession` -> `<name>.bind.json`); no product
    // observation can know that id in advance, so its bind file is the only
    // honest source for the target. A bind that cannot be correlated, or
    // that conflicts with a target the product already bound, is reported
    // instead of being overwritten.
    let mut target_backend_session_id = spec.target_backend_session_id.clone();
    if target_backend_session_id
        .as_deref()
        .map_or(true, str::is_empty)
    {
        match crate::ipc::qa_barrier::adopt_runner_bind_off_runtime(
            &channel,
            crate::ipc::qa_barrier::PRESENTATION_BARRIER,
        )
        .await
        {
            Ok(bound) => target_backend_session_id = Some(bound),
            Err(reason) => {
                schedule_native_qa_receipt(
                    &channel,
                    crate::ipc::qa_barrier::PRESENTATION_BARRIER,
                    &spec.operation_id,
                    serde_json::json!({
                        "sessionId": session_id,
                        "backendSessionId": session_id,
                        "stage": "presentation_binding_failed",
                        "status": "failed",
                        "error": format!("BINDING_FAILURE: missing required targetBackendSessionId on armed barrier ({reason})"),
                        "actionable": false,
                        "producerComponent": "surface-host-render-coordinator",
                    }),
                );
                // An armed-but-unbound barrier must not EAT the frame. The pane's
                // very first dispatch always takes this path - the runner can only
                // write `presentation.bind.json` after the pane step has settled the
                // session - and dropping that frame left `frame-submitted.jsonl`
                // ABSENT and the pane with no later dispatch to present or hold, so
                // the run died at `PANE_BINDING_UNBOUND` before the write stage was
                // ever reached. Widening the stage budget to 30 s changed nothing,
                // which is what proves the drop (not a timing) was the cause.
                // Falling through keeps the barrier's meaning - nothing is held until
                // it is bound - while never losing a frame the product would have
                // drawn. Once the pane step binds, the next dispatch adopts the bind
                // and holds for real.
                dispatch_owned_render_inner(
                    window,
                    hosts,
                    slot,
                    session_id,
                    coordinator,
                    gpu_worker,
                    dispatch_owner,
                );
                return;
            }
        }
    }
    // Target equality check: absent target must fail armed binding explicitly,
    // never matching all panes or silently being ignored.
    let target = match target_backend_session_id.as_deref() {
        Some(target) if !target.is_empty() => target,
        _ => {
            schedule_native_qa_receipt(
                &channel,
                crate::ipc::qa_barrier::PRESENTATION_BARRIER,
                &spec.operation_id,
                serde_json::json!({
                    "sessionId": session_id,
                    "backendSessionId": session_id,
                    "stage": "presentation_binding_failed",
                    "status": "failed",
                    "error": "BINDING_FAILURE: missing required targetBackendSessionId on armed barrier",
                    "actionable": false,
                    "producerComponent": "surface-host-render-coordinator",
                }),
            );
            return;
        }
    };
    if target != session_id {
        // An explicit target that does not match this session is not this
        // barrier's frame: dispatch it normally instead of dropping it.
        dispatch_owned_render_inner(
            window,
            hosts,
            slot,
            session_id,
            coordinator,
            gpu_worker,
            dispatch_owner,
        );
        return;
    }

    // One pending barrier hold per session coordinator; the channel has no claim API.
    let claim_key = (channel.run_id().to_string(), spec.operation_id.clone());
    {
        let mut claim = coordinator.presentation_claim.lock();
        if claim.is_some() {
            return;
        }
        *claim = Some(claim_key.clone());
    }

    let window_clone = window.clone();
    let hosts_clone = Arc::clone(&hosts);
    let slot_clone = Arc::clone(&slot);
    let session_id_clone = session_id.clone();
    let coordinator_clone = Arc::clone(&coordinator);
    let gpu_worker_clone = Arc::clone(&gpu_worker);
    let channel_clone = Arc::clone(&channel);
    // The released branch needs the same coordinator after the render
    // dispatch, and the presentation watch must be subscribed before
    // that dispatch to see THIS frame present.
    let slot_settle = Arc::clone(&slot);
    let coordinator_held = Arc::clone(&coordinator);

    tauri::async_runtime::spawn(async move {
        let channel_held = Arc::clone(&channel_clone);
        let spec_held = spec.clone();
        let session_held = session_id_clone.clone();
        let coordinator_for_held = Arc::clone(&coordinator_held);
        let held_res = tokio::task::spawn_blocking(move || {
            // The held verdict is the REAL classifier over the measured
            // coordinator state: a frame that is no longer pending is
            // reported as what it is instead of as a literal.
            let render_pending = coordinator_for_held.is_render_pending();
            let held_snapshot = qa_coordinator_snapshot(&session_held, render_pending);
            let held_verdict = crate::ipc::qa_barrier::verdict_str(
                crate::ipc::debug::classify_pane_liveness(&held_snapshot),
            );
            channel_held.write_held(
                &spec_held,
                &session_held,
                "presentation_frame_pending",
                serde_json::json!({
                    "sessionId": session_held,
                    "stage": "presentation_frame_pending",
                    "classifierVerdict": held_verdict,
                    "hasUnpresentedFrames": render_pending,
                    "producerComponent": "surface-host-render-coordinator",
                }),
            );
            channel_held.append_receipt(
                crate::ipc::qa_barrier::PRESENTATION_BARRIER,
                &spec_held.operation_id,
                serde_json::json!({
                    "sessionId": session_held,
                    "stage": "presentation_frame_pending",
                    "classifierVerdict": held_verdict,
                    "hasUnpresentedFrames": render_pending,
                    "producerComponent": "surface-host-render-coordinator",
                    "snapshot": serde_json::to_value(&held_snapshot)
                        .unwrap_or(serde_json::Value::Null),
                }),
            );
        })
        .await;
        if let Err(e) = held_res {
            tracing::error!("Error writing presentation held receipt: {e}");
        }

        let outcome = channel_clone.wait_for_release(&spec).await;
        {
            let mut claim = coordinator_clone.presentation_claim.lock();
            if claim.as_ref() == Some(&claim_key) {
                *claim = None;
            }
        }

        match outcome {
            crate::ipc::qa_barrier::ReleaseOutcome::Released => {
                // Subscribe BEFORE the release-driven dispatch so the
                // settlement reports the presentation of THIS frame
                // instead of racing it.
                let mut presentations = slot_settle.subscribe_presentations();
                presentations.borrow_and_update();
                dispatch_owned_render_inner(
                    window_clone,
                    hosts_clone,
                    slot_clone,
                    session_id_clone.clone(),
                    Arc::clone(&coordinator_clone),
                    gpu_worker_clone,
                    dispatch_owner,
                );
                let frame_presented = tokio::time::timeout(PRESENTATION_SETTLE_TIMEOUT, async {
                    loop {
                        if presentations.changed().await.is_err() {
                            return false;
                        }
                        if presentations
                            .borrow_and_update()
                            .as_ref()
                            .is_some_and(|frame| frame.receipt.presented)
                        {
                            return true;
                        }
                    }
                })
                .await
                .unwrap_or(false);
                let channel_settle = Arc::clone(&channel_clone);
                let session_settle = session_id_clone.clone();
                let op_id_settle = spec.operation_id.clone();
                let coordinator_settle = Arc::clone(&coordinator_clone);
                // The daemon's own reader/kernel facts are what let this
                // settlement report a POSITIVE recovery. They are observed
                // from the daemon that owns the session; without a client in
                // hand (headless lane) they stay unobserved and the receipt
                // keeps its honest non-pass.
                let daemon_facts = match crate::ipc::qa_barrier::qa_daemon_client() {
                    Some(client) => Some(
                        crate::ipc::qa_barrier::observe_daemon_liveness(&client, &session_settle)
                            .await,
                    ),
                    None => None,
                };
                let settle_res = tokio::task::spawn_blocking(move || {
                    emit_presentation_released_settlement_qa(
                        &channel_settle,
                        &session_settle,
                        &op_id_settle,
                        &coordinator_settle,
                        frame_presented,
                        daemon_facts.as_ref(),
                    );
                })
                .await;
                if let Err(e) = settle_res {
                    tracing::error!("Error writing presentation released settlement: {e}");
                }
            }
            crate::ipc::qa_barrier::ReleaseOutcome::DeadlineExceeded => {
                coordinator_clone.consume_render();
                let channel_deadline = Arc::clone(&channel_clone);
                let session_deadline = session_id_clone.clone();
                let op_id_deadline = spec.operation_id.clone();
                let dead_res = tokio::task::spawn_blocking(move || {
                    channel_deadline.append_receipt(
                        crate::ipc::qa_barrier::PRESENTATION_BARRIER,
                        &op_id_deadline,
                        serde_json::json!({
                            "sessionId": session_deadline,
                            "stage": "presentation_frame_settled",
                            "classifierVerdict": "BlockedInPresentation",
                            "releaseOutcome": "deadline-exceeded",
                            "frameConsumed": false,
                            "producerComponent": "surface-host-render-coordinator",
                        }),
                    );
                })
                .await;
                if let Err(e) = dead_res {
                    tracing::error!("Error writing presentation deadline receipt: {e}");
                }
            }
        }
    });
}

fn dispatch_owned_render_inner<R: Runtime>(
    window: Window<R>,
    hosts: SharedHosts,
    slot: Arc<SnapshotSlot>,
    session_id: String,
    coordinator: Arc<RenderScheduleCoordinator>,
    gpu_worker: Arc<GpuWorker>,
    dispatch_owner: u64,
) {
    let surface_window = window.clone();
    let follow_up_window = window.clone();
    let failure_coordinator = Arc::clone(&coordinator);
    let failure_session_id = session_id.clone();
    if let Err(err) = dispatch_render_on_main_thread(&window, move || {
        let mut hosts_guard = hosts.lock();
        let owner = {
            let ownership = coordinator.ownership.lock();
            if *ownership != dispatch_owner || !coordinator.begin_render() {
                return;
            }
            *ownership
        };
        // Output only marks the slot stale; the frame is built here, once the render has begun,
        // so output arriving after this build schedules a follow-up instead of being dropped.
        // The build never waits on the session: when it is busy, this render paints the ready
        // frame and a follow-up (scheduled now, while the frame is active) builds the current one.
        if !slot.build_stale_frame() {
            coordinator.schedule_render();
        }
        let Some(frame) = slot.consume() else {
            coordinator.abandon_render(owner);
            return;
        };
        let layout = frame.layout;
        let logical_bounds = frame.logical_bounds;
        let frame_epoch = frame.attachment_epoch;
        let frame_generation = frame.generation;
        let frame_attach_tuple = frame.attach_tuple.clone();
        // Shares the published frame instead of deep-copying its snapshot grid.
        let render_frame = Arc::clone(&frame);
        let render_input = &render_frame.input;

        // Blocker 1: Resurrection prevention TOCTOU check.
        // If the session was detached while waiting for hosts_guard, do NOT create or update any host!
        if !slot.is_attached_with_epoch(frame_epoch) {
            drop(hosts_guard);
            coordinator.abandon_render(owner);
            return;
        }
        // Exactly one viewer's GPU leg drives the coordinator for this frame; every other viewer
        // window presents the same published frame through `dispatch_viewer_frame`.
        let requested_label = surface_window.label().to_string();
        let leg_label = coordinator_leg_label(&hosts_guard, &session_id, &requested_label);
        let leg_window = if leg_label == requested_label {
            Some(surface_window.clone())
        } else {
            surface_window.app_handle().get_window(&leg_label)
        };
        let Some(surface_window) = leg_window else {
            drop(hosts_guard);
            coordinator.abandon_render(owner);
            return;
        };
        let other_viewers: Vec<String> = viewer_labels(&hosts_guard, &session_id)
            .into_iter()
            .filter(|label| label != &leg_label)
            .collect();
        let leg_drives_size = is_size_driver(&hosts_guard, &session_id, &leg_label);
        let host = if viewer_host(&hosts_guard, &session_id, &leg_label).is_some() {
            viewer_host_mut(&mut hosts_guard, &session_id, &leg_label)
        } else {
            {
                match NativeTerminalSurfaceHost::new(&surface_window, logical_bounds.scale_factor) {
                    Ok(new_host) => Some(insert_viewer_host(
                        &mut hosts_guard,
                        &session_id,
                        &leg_label,
                        new_host,
                    )),
                    Err(err) => {
                        tracing::warn!(
                            session_id = %session_id,
                            error = %err,
                            "Failed to lazily create native terminal surface host during scheduled render"
                        );
                        None
                    }
                }
            }
        };
        let Some(host) = host else {
            drop(hosts_guard);
            coordinator.abandon_render(owner);
            return;
        };

        let (layout, effective_bounds) = if leg_drives_size {
            let effective_bounds = host
                .active_presentation_geometry()
                .resolve(logical_bounds)
                .unwrap_or(logical_bounds);
            host.layout = Some(layout);
            host.logical_bounds = Some(effective_bounds);
            (layout, effective_bounds)
        } else {
            viewer_frame_geometry(host, layout, logical_bounds)
        };
        host.presentation_slot = Some(Arc::downgrade(&slot));
        host.update_viewport(Some(effective_bounds));

        if render_input.synchronized_output {
            drop(hosts_guard);
            coordinator.abandon_render(owner);
            return;
        }

        // Fan the frame out to every other viewer window. Spawned, never inline: Wry may run a
        // main-thread dispatch inline, and the hosts guard is still held here.
        for label in other_viewers {
            if let Some(viewer_window) = surface_window.app_handle().get_window(&label) {
                spawn_viewer_render(
                    viewer_window,
                    Arc::clone(&hosts),
                    Arc::clone(&slot),
                    session_id.clone(),
                    Arc::clone(&coordinator),
                    Arc::clone(&gpu_worker),
                    std::time::Duration::ZERO,
                );
            }
        }

        match &mut host.frame_target {
            HostFrameTarget::Native(target) => {
                let cell_metrics = target.cell_metrics;
                let completion_slot = target.leg.clone();
                let Some(loan) = target.leg.lend_loan() else {
                    #[cfg(feature = "local-split-qa")]
                    if crate::ipc::qa_barrier::active_channel().is_some() {
                        eprintln!(
                            "[native_qa_predicates] session={session_id} gen={frame_generation} epoch={frame_epoch} stage=dispatch loan=false"
                        );
                    }
                    drop(hosts_guard);
                    coordinator.abandon_render(owner);
                    return;
                };
                #[cfg(feature = "local-split-qa")]
                if crate::ipc::qa_barrier::active_channel().is_some() && frame_generation <= 5 {
                    eprintln!(
                        "[native_qa_predicates] session={session_id} gen={frame_generation} epoch={frame_epoch} stage=dispatch loan=true"
                    );
                }
                // CRITICAL: Drop hosts lock before passing execution to the GPU worker thread.
                // The global hosts mutex must not span GPU operations.
                drop(hosts_guard);

                let completion_window = surface_window.clone();
                let completion_host_window = surface_window.clone();
                let completion_hosts = Arc::clone(&hosts);
                let completion_snapshot_slot = Arc::clone(&slot);
                let completion_session_id = session_id.clone();
                let completion_coordinator = Arc::clone(&coordinator);
                let completion_gpu_worker = Arc::clone(&gpu_worker);

                // `marker-output`'s `frameSubmitted` half: the sequence this
                // frame really covers, written to the terminal layer's sidecar
                // once the submission actually happened.
                #[cfg(feature = "local-split-qa")]
                let qa_frame_submission =
                    crate::ipc::qa_barrier::active_channel().and_then(|channel| {
                        let covered_sequence = slot.consume()?.covered_sequence?;
                        Some((channel, session_id.clone(), covered_sequence))
                    });
                let submission_coordinator = Arc::clone(&coordinator);
                let worker_snapshot_slot = Arc::clone(&slot);
                if !gpu_worker.enqueue(move |gpu| {
                    let render_input = &render_frame.input;
                    let mut loan = loan;
                    let receipt_result = if worker_snapshot_slot.is_attached_with_epoch(frame_epoch) {
                        run_gpu_frame(|| loan.render_snapshot(
                            gpu,
                            Some(effective_bounds),
                            layout,
                            render_input,
                            &session_id,
                            frame_generation,
                        ))
                    } else {
                        // Bounds can advance the epoch without retiring the surface. Complete
                        // the cancelled frame normally so its queued geometry update still runs.
                        Ok(NativeTerminalSurfaceReceipt::from_snapshot(
                            layout,
                            &render_input.snapshot,
                            0,
                            0,
                            cell_metrics,
                            Some(effective_bounds),
                        ))
                    };
                    loan.return_to_slot();

                    let dispatch_failure_coordinator = Arc::clone(&completion_coordinator);
                    let completion_window_for_closure = completion_window.clone();
                    if let Err(err) = dispatch_render_on_main_thread(&completion_window, move || {
                        let render_input = &render_frame.input;
                        if discard_retired_completion(&completion_slot) {
                            #[cfg(feature = "local-split-qa")]
                            if crate::ipc::qa_barrier::active_channel().is_some() {
                                eprintln!(
                                    "[native_qa_predicates] session={completion_session_id} gen={frame_generation} epoch={frame_epoch} stage=completion retired=true"
                                );
                            }
                            return;
                        }
                        let current_owner = viewer_host(
                            &completion_hosts.lock(),
                            &completion_session_id,
                            completion_host_window.label(),
                        )
                            .is_some_and(|host| {
                                host.active_presentation_generation() == Some(frame_generation)
                                    && host.active_presentation_epoch() == Some(frame_epoch)
                            });
                        if !current_owner {
                            // A newer generation became active while this frame was on the GPU.
                            // Abandoning would reset the coordinator to idle and drop the follow-up
                            // the newer publish coalesced into this frame, leaving the newest
                            // generation unrendered until unrelated output arrives. While the host
                            // is still attached, end the superseded frame with exactly one
                            // follow-up dispatch instead.
                            let host_alive = session_has_any_host(
                                &completion_hosts.lock(),
                                &completion_session_id,
                            );
                            let followup_scheduled =
                                host_alive && completion_coordinator.finish_owned_render(owner, true);
                            #[cfg(feature = "local-split-qa")]
                            if crate::ipc::qa_barrier::active_channel().is_some() && frame_generation <= 5 {
                                let active_gen = viewer_host(&completion_hosts.lock(), &completion_session_id, completion_host_window.label()).and_then(|h| h.active_presentation_generation());
                                let active_epoch = viewer_host(&completion_hosts.lock(), &completion_session_id, completion_host_window.label()).and_then(|h| h.active_presentation_epoch());
                                eprintln!(
                                    "[native_qa_predicates] session={completion_session_id} gen={frame_generation} epoch={frame_epoch} stage=completion current_owner=false active_gen={active_gen:?} active_epoch={active_epoch:?} followup_scheduled={followup_scheduled}"
                                );
                            }
                            if !host_alive {
                                completion_coordinator.abandon_render(owner);
                                return;
                            }
                            if followup_scheduled {
                                let follow_up_delay = completion_coordinator.delay_before_retry();
                                tauri::async_runtime::spawn(async move {
                                    tokio::time::sleep(follow_up_delay).await;
                                    dispatch_owned_render(
                                        follow_up_window,
                                        completion_hosts,
                                        completion_snapshot_slot,
                                        completion_session_id,
                                        completion_coordinator,
                                        completion_gpu_worker,
                                        owner.wrapping_add(1),
                                    );
                                });
                            }
                            return;
                        }
                        let retry = gpu_completion_requires_retry(&receipt_result);
                        let receipt = match receipt_result {
                            Ok(r) => r,
                            Err(err) => {
                                tracing::warn!(
                                    session_id = %completion_session_id,
                                    error = %err,
                                    "Failed to render native terminal snapshot"
                                );
                                NativeTerminalSurfaceReceipt::from_snapshot(
                                    layout,
                                    &render_input.snapshot,
                                    0,
                                    0,
                                    cell_metrics,
                                    Some(effective_bounds),
                                )
                            }
                        };
                        completion_snapshot_slot.set_render_suspended(receipt.render_suspended);
                        let current_frame = completion_snapshot_slot.consume();
                        let tuple_is_current = current_frame.as_ref().is_some_and(|current| {
                            current.generation == frame_generation
                                && current.attach_tuple == frame_attach_tuple
                        });

                        // `stale-receipt-rejected`: a positive completion whose
                        // frame is no longer the current submission is fenced
                        // off here, and the reason names the real divergence.
                        #[cfg(feature = "local-split-qa")]
                        if receipt.presented && !tuple_is_current {
                            if let Some(channel) = crate::ipc::qa_barrier::active_channel() {
                                emit_stale_completion_rejected_qa(
                                    &channel,
                                    &completion_session_id,
                                    current_frame.as_ref().map(|frame| frame.generation),
                                    current_frame
                                        .as_ref()
                                        .and_then(|frame| frame.attach_tuple.as_ref()),
                                    frame_generation,
                                    frame_attach_tuple.as_ref(),
                                );
                            }
                        }

                        if receipt.presented && tuple_is_current {
                            #[cfg(feature = "local-split-qa")]
                            let mut finish_presentation_invoked = false;
                            let mut hosts_guard = completion_hosts.lock();
                            // The only place a caller can learn that this frame actually reached
                            // the screen: the direct render path always defers. Stale completions
                            // are rejected inside the slot by generation/epoch, so a detached or
                            // superseded attachment can never be marked presented.
                            let accepted = completion_snapshot_slot.publish_presentation(
                                frame_generation,
                                frame_epoch,
                                frame_attach_tuple.as_ref(),
                                receipt,
                            );
                            if accepted {
                                emit_bench_first_frame_marker(&receipt);
                                if let Some(host) = viewer_host_mut(
                                    &mut hosts_guard,
                                    &completion_session_id,
                                    completion_host_window.label(),
                                ) {
                                    host.finish_presentation(&completion_host_window);
                                    #[cfg(feature = "local-split-qa")]
                                    {
                                        finish_presentation_invoked = true;
                                    }
                                }
                                // The product's own receipt is the one value that
                                // carries the authoritative seven-field tuple; the
                                // frontend emit and the private QA settlement both
                                // consume it unchanged. The webview only gets it when a
                                // pane waits for one; every other frame of the same
                                // attachment would repeat what it already knows.
                                if let Some(presentation_receipt) =
                                    pane_liveness_presentation_receipt(frame_attach_tuple.clone(), true)
                                {
                                    if completion_snapshot_slot.take_presentation_receipt_request() {
                                        if let Err(error) = emit_to_session_owner(
                                            completion_window_for_closure.app_handle(),
                                            &completion_session_id,
                                            crate::ipc::native_terminal::NATIVE_TERMINAL_PRESENTATION_RECEIPT_EVENT,
                                            presentation_receipt.clone(),
                                        ) {
                                            tracing::debug!(%error, "Failed to emit pane presentation receipt");
                                        }
                                    }
                                    #[cfg(feature = "local-split-qa")]
                                    if let Some(channel) = crate::ipc::qa_barrier::active_channel() {
                                        emit_native_presentation_receipt_qa(
                                            &channel,
                                            &completion_session_id,
                                            frame_generation,
                                            frame_epoch,
                                            &receipt,
                                            &presentation_receipt,
                                        );
                                    }
                                }
                            }
                            #[cfg(feature = "local-split-qa")]
                            if crate::ipc::qa_barrier::active_channel().is_some() && frame_generation <= 5 {
                                eprintln!(
                                    "[native_qa_predicates] session={completion_session_id} gen={frame_generation} epoch={frame_epoch} stage=completion current_owner=true tuple_is_current=true presented={} suspended={} publish_accepted={accepted} finish_presentation={finish_presentation_invoked}",
                                    receipt.presented,
                                    receipt.render_suspended
                                );
                            }
                        } else {
                            #[cfg(feature = "local-split-qa")]
                            if crate::ipc::qa_barrier::active_channel().is_some() && frame_generation <= 5 {
                                eprintln!(
                                    "[native_qa_predicates] session={completion_session_id} gen={frame_generation} epoch={frame_epoch} stage=completion current_owner=true tuple_is_current={tuple_is_current} presented={} suspended={} publish_accepted=false finish_presentation=false",
                                    receipt.presented,
                                    receipt.render_suspended
                                );
                            }
                        }

                        if completion_coordinator.finish_owned_render(owner, retry) {
                            let follow_up_delay = completion_coordinator.delay_before_retry();
                            tauri::async_runtime::spawn(async move {
                                tokio::time::sleep(follow_up_delay).await;
                                dispatch_owned_render(
                                    follow_up_window,
                                    completion_hosts,
                                    completion_snapshot_slot,
                                    completion_session_id,
                                    completion_coordinator,
                                    completion_gpu_worker,
                                    owner.wrapping_add(1),
                                );
                            });
                        }
                    }) {
                        dispatch_failure_coordinator.abandon_render(owner);
                        tracing::warn!(error = %err, "Failed to dispatch GPU frame completion");
                    }
                }) {
                    submission_coordinator.abandon_render(owner);
                    tracing::warn!("Native terminal GPU worker rejected frame submission");
                } else {
                    #[cfg(feature = "local-split-qa")]
                    if let Some((channel, submission_session, covered_sequence)) = qa_frame_submission
                    {
                        schedule_native_frame_submitted_qa(
                            &channel,
                            &submission_session,
                            covered_sequence,
                        );
                    }
                }
            }
            #[cfg(test)]
            HostFrameTarget::Injected(target) => {
                let receipt = target.render_snapshot(layout, &render_input.snapshot);
                drop(hosts_guard);
                let retry = gpu_completion_requires_retry(&receipt);
                match receipt {
                    Ok(receipt) => {
                        // Mirrors the native GPU completion.
                        slot.set_render_suspended(receipt.render_suspended);
                        if receipt.presented
                            && slot.publish_presentation(
                                frame_generation,
                                frame_epoch,
                                frame_attach_tuple.as_ref(),
                                receipt,
                            )
                        {
                            if let Some(receipt) =
                                pane_liveness_presentation_receipt(frame_attach_tuple, true)
                                    .filter(|_| slot.take_presentation_receipt_request())
                            {
                                if let Err(error) = emit_to_session_owner(
                                    surface_window.app_handle(),
                                    &session_id,
                                    crate::ipc::native_terminal::NATIVE_TERMINAL_PRESENTATION_RECEIPT_EVENT,
                                    receipt,
                                ) {
                                    tracing::debug!(%error, "Failed to emit injected presentation receipt");
                                }
                            }
                        }
                    }
                    Err(err) => tracing::warn!(
                        session_id = %session_id,
                        error = %err,
                        "Failed to render native terminal snapshot"
                    ),
                }

                if coordinator.finish_owned_render(owner, retry) {
                    let follow_up_delay = coordinator.delay_before_retry();
                    tauri::async_runtime::spawn(async move {
                        tokio::time::sleep(follow_up_delay).await;
                        dispatch_owned_render(
                            follow_up_window,
                            hosts,
                            slot,
                            session_id,
                            coordinator,
                            gpu_worker,
                            owner.wrapping_add(1),
                        );
                    });
                }
            }
        }
    }) {
        failure_coordinator.abandon_render(dispatch_owner);
        tracing::warn!(
            session_id = %failure_session_id,
            error = %err,
            "Failed to dispatch native terminal render to main thread"
        );
    }
}

fn discard_retired_completion<T>(slot: &LentSlot<T>) -> bool {
    slot.is_retired()
}

fn gpu_completion_requires_retry(
    result: &Result<NativeTerminalSurfaceReceipt, NativeTerminalError>,
) -> bool {
    match result {
        Ok(receipt) => !receipt.presented && !receipt.render_deferred && !receipt.render_suspended,
        Err(_) => false,
    }
}

fn run_gpu_frame<T>(
    render: impl FnOnce() -> Result<T, NativeTerminalError>,
) -> Result<T, NativeTerminalError> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(render)).unwrap_or_else(|_| {
        Err(NativeTerminalError::GpuPipelineError(
            "Native terminal GPU frame panicked".into(),
        ))
    })
}

/// Lower bound between a dropped frame and its retry.
///
/// A surface that refuses a drawable (Metal `Timeout`, occluded window) used to re-dispatch
/// inline, so a compositor stall became an unbounded main-thread spin at display refresh.
/// Pacing the retry caps that cost regardless of how long the surface stays unavailable.
pub(crate) const RETRY_FRAME_INTERVAL: std::time::Duration = std::time::Duration::from_millis(8);

/// Paces frames against when the last one *started*, not when it finished.
///
/// Sleeping a fixed interval after every frame charges the full interval even when the frame
/// itself already spent it, so a slow frame paid twice and every coalesced follow-up inherited
/// up to a full interval of avoidable latency. Measuring from the frame start makes a burst
/// inside one interval collapse to a single pass while a frame that already overran dispatches
/// immediately.
#[derive(Debug)]
pub struct FrameClock {
    interval: std::time::Duration,
    last_frame_started: Mutex<Option<std::time::Instant>>,
}

impl FrameClock {
    pub const fn new(interval: std::time::Duration) -> Self {
        Self {
            interval,
            last_frame_started: Mutex::new(None),
        }
    }

    /// How long to wait before the next frame may start. `now` is a parameter so the policy is
    /// testable without sleeping.
    pub fn delay_before_next_frame(&self, now: std::time::Instant) -> std::time::Duration {
        let Some(started) = *self.last_frame_started.lock() else {
            // Nothing has rendered yet; the first frame must not be delayed.
            return std::time::Duration::ZERO;
        };
        self.interval
            .saturating_sub(now.saturating_duration_since(started))
    }

    /// Delay before RE-dispatching a frame that just failed to present.
    ///
    /// Distinct from `delay_before_next_frame` because a retry is by definition never the first
    /// frame: if no frame start was recorded, pacing conservatively by a full interval is right,
    /// while returning zero would silently restore the inline re-dispatch spin. Not every render
    /// path marks the clock, so this must not assume one did.
    pub fn delay_before_retry(&self, now: std::time::Instant) -> std::time::Duration {
        let Some(started) = *self.last_frame_started.lock() else {
            return self.interval;
        };
        self.interval
            .saturating_sub(now.saturating_duration_since(started))
    }

    pub fn mark_frame_started(&self, now: std::time::Instant) {
        *self.last_frame_started.lock() = Some(now);
    }
}

impl Default for FrameClock {
    fn default() -> Self {
        Self::new(RETRY_FRAME_INTERVAL)
    }
}

#[cfg(test)]
mod frame_clock_tests {
    use super::FrameClock;
    use std::time::{Duration, Instant};

    const INTERVAL: Duration = Duration::from_millis(8);

    #[test]
    fn the_first_frame_is_never_delayed() {
        let clock = FrameClock::new(INTERVAL);
        assert_eq!(
            clock.delay_before_next_frame(Instant::now()),
            Duration::ZERO,
            "nothing has rendered yet, so the first frame must go immediately"
        );
    }

    #[test]
    fn a_burst_inside_one_interval_waits_only_the_remainder() {
        // SC1: output arriving mid-frame must collapse into one pass, not render back to back.
        let clock = FrameClock::new(INTERVAL);
        let start = Instant::now();
        clock.mark_frame_started(start);
        assert_eq!(
            clock.delay_before_next_frame(start + Duration::from_millis(3)),
            Duration::from_millis(5),
            "3ms into an 8ms budget leaves 5ms, not another full interval"
        );
    }

    #[test]
    fn a_frame_that_already_overran_dispatches_immediately() {
        // The regression a fixed post-frame sleep caused: a 20ms frame still paid another 8ms,
        // so slow frames were charged twice and coalesced follow-ups inherited the latency.
        let clock = FrameClock::new(INTERVAL);
        let start = Instant::now();
        clock.mark_frame_started(start);
        assert_eq!(
            clock.delay_before_next_frame(start + Duration::from_millis(20)),
            Duration::ZERO,
            "a frame that outran its budget must not be delayed again"
        );
    }

    #[test]
    fn an_unrecorded_clock_still_paces_a_retry() {
        // The bug this pins, which I shipped and caught only because an existing test failed:
        // not every render path marks the clock. When nothing was recorded, returning ZERO here
        // silently removed the retry pacing entirely and restored the inline re-dispatch spin.
        // A retry is never the first frame, so an unrecorded clock must pace a full interval.
        let clock = FrameClock::new(INTERVAL);
        assert_eq!(
            clock.delay_before_retry(Instant::now()),
            INTERVAL,
            "an unmarked clock must pace a retry, never let it fire immediately"
        );
        assert_eq!(
            clock.delay_before_next_frame(Instant::now()),
            Duration::ZERO,
            "but a genuine first frame is still not delayed"
        );
    }

    #[test]
    fn marking_a_new_frame_restarts_the_budget() {
        let clock = FrameClock::new(INTERVAL);
        let start = Instant::now();
        clock.mark_frame_started(start);
        let later = start + Duration::from_millis(20);
        clock.mark_frame_started(later);
        assert_eq!(
            clock.delay_before_next_frame(later + Duration::from_millis(1)),
            Duration::from_millis(7),
            "the budget must be measured from the newest frame start"
        );
    }
}

/// Presents the session's latest published frame in one non-driving viewer window.
///
/// The session's render coordinator is owned by the leg chosen in `dispatch_owned_render_inner`;
/// viewer legs never touch it. A viewer whose GPU leg is still busy skips the frame; its completion
/// re-dispatches when a newer generation was published meanwhile, so the newest frame always lands.
fn spawn_viewer_render<R: Runtime>(
    window: Window<R>,
    hosts: SharedHosts,
    slot: Arc<SnapshotSlot>,
    session_id: String,
    coordinator: Arc<RenderScheduleCoordinator>,
    gpu_worker: Arc<GpuWorker>,
    delay: std::time::Duration,
) {
    #[cfg(test)]
    let test_window = window.clone();
    let _task = tauri::async_runtime::spawn(async move {
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        dispatch_viewer_frame(window, hosts, slot, session_id, coordinator, gpu_worker);
    });
    #[cfg(test)]
    if let Some(dispatch) = test_window.try_state::<tests::RenderDispatch>() {
        dispatch.submissions.lock().push(_task);
    }
}

fn dispatch_viewer_frame<R: Runtime>(
    window: Window<R>,
    hosts: SharedHosts,
    slot: Arc<SnapshotSlot>,
    session_id: String,
    coordinator: Arc<RenderScheduleCoordinator>,
    gpu_worker: Arc<GpuWorker>,
) {
    let surface_window = window.clone();
    let failure_session_id = session_id.clone();
    let rejected_session_id = session_id.clone();
    if let Err(err) = dispatch_render_on_main_thread(&window, move || {
        let label = surface_window.label().to_string();
        let mut hosts_guard = hosts.lock();
        // A busy session leaves the frame stale; the coordinating leg's follow-up rebuilds it and
        // this viewer's completion re-dispatches for the newer generation.
        slot.build_stale_frame();
        let Some(frame) = slot.consume() else {
            return;
        };
        if !slot.is_attached_with_epoch(frame.attachment_epoch) || frame.input.synchronized_output {
            return;
        }
        let Some(host) = viewer_host_mut(&mut hosts_guard, &session_id, &label) else {
            return;
        };
        let (layout, effective_bounds) =
            viewer_frame_geometry(host, frame.layout, frame.logical_bounds);
        host.presentation_slot = Some(Arc::downgrade(&slot));
        host.update_viewport(Some(effective_bounds));
        let frame_generation = frame.generation;
        let frame_epoch = frame.attachment_epoch;
        match &mut host.frame_target {
            HostFrameTarget::Native(target) => {
                let completion_slot = target.leg.clone();
                let Some(loan) = target.leg.lend_loan() else {
                    // This viewer's previous frame is still on the GPU; its completion
                    // re-dispatches if this generation is newer than what it painted.
                    return;
                };
                drop(hosts_guard);
                let completion_window = surface_window.clone();
                let worker_slot = Arc::clone(&slot);
                let render_frame = Arc::clone(&frame);
                if !gpu_worker.clone().enqueue(move |gpu| {
                    let mut loan = loan;
                    let receipt = if worker_slot.is_attached_with_epoch(frame_epoch) {
                        run_gpu_frame(|| {
                            loan.render_snapshot(
                                gpu,
                                Some(effective_bounds),
                                layout,
                                &render_frame.input,
                                &session_id,
                                frame_generation,
                            )
                        })
                    } else {
                        Err(NativeTerminalError::SessionDetached(session_id.clone()))
                    };
                    loan.return_to_slot();
                    let main_window = completion_window.clone();
                    let _ = dispatch_render_on_main_thread(&main_window, move || {
                        if discard_retired_completion(&completion_slot) {
                            return;
                        }
                        let label = completion_window.label().to_string();
                        let presented = matches!(&receipt, Ok(receipt) if receipt.presented);
                        if presented && worker_slot.is_attached_with_epoch(frame_epoch) {
                            if let Ok(receipt) = &receipt {
                                emit_bench_first_frame_marker(receipt);
                            }
                            if let Some(host) =
                                viewer_host_mut(&mut hosts.lock(), &session_id, &label)
                            {
                                host.finish_presentation(&completion_window);
                            }
                        }
                        let newer = worker_slot
                            .consume()
                            .is_some_and(|latest| latest.generation > frame_generation);
                        let still_viewing =
                            viewer_host(&hosts.lock(), &session_id, &label).is_some();
                        if still_viewing && (newer || gpu_completion_requires_retry(&receipt)) {
                            let delay = coordinator.delay_before_retry();
                            spawn_viewer_render(
                                completion_window,
                                hosts,
                                worker_slot,
                                session_id,
                                coordinator,
                                gpu_worker,
                                delay,
                            );
                        }
                    });
                }) {
                    tracing::warn!(session_id = %rejected_session_id, "GPU worker rejected viewer frame");
                }
            }
            #[cfg(test)]
            HostFrameTarget::Injected(target) => {
                let _ = target.render_snapshot(layout, &frame.input.snapshot);
            }
        }
    }) {
        tracing::warn!(
            session_id = %failure_session_id,
            error = %err,
            "Failed to dispatch viewer frame to main thread"
        );
    }
}

fn defer_scheduled_render<R: Runtime>(
    window: Window<R>,
    hosts: SharedHosts,
    slot: Arc<SnapshotSlot>,
    session_id: String,
    coordinator: Arc<RenderScheduleCoordinator>,
    gpu_worker: Arc<GpuWorker>,
) {
    #[cfg(test)]
    let test_window = window.clone();
    let retry_delay = coordinator.delay_before_retry();
    let owner = *coordinator.ownership.lock();
    // Wry runs main-thread dispatch inline; enqueue off-thread to avoid recursive retries.
    let _task = tauri::async_runtime::spawn(async move {
        tokio::time::sleep(retry_delay).await;
        dispatch_owned_render(
            window,
            hosts,
            slot,
            session_id,
            coordinator,
            gpu_worker,
            owner,
        );
    });
    #[cfg(test)]
    if let Some(dispatch) = test_window.try_state::<tests::RenderDispatch>() {
        dispatch.submissions.lock().push(_task);
    }
}

#[cfg(test)]
pub(crate) static RENDER_SNAPSHOT_CALL_COUNT: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
mod kitty_animation_pump_tests {
    use super::{animation_pump_deadline, kitty_animation_active};
    use crate::native_terminal::snapshot_slot::SnapshotSlot;

    #[test]
    fn kitty_animation_deadline_is_armed_only_for_a_visible_attached_pane() {
        let due = Some(tokio::time::Instant::now() + std::time::Duration::from_millis(100));
        assert_eq!(animation_pump_deadline(true, false, due), due);
        assert_eq!(
            animation_pump_deadline(true, true, due),
            None,
            "an occluded (render_suspended) pane must not arm an animation deadline"
        );
        assert_eq!(
            animation_pump_deadline(false, false, due),
            None,
            "a detached pane must not arm an animation deadline"
        );
        assert_eq!(animation_pump_deadline(true, false, None), None);
        assert!(!kitty_animation_active(true, true));
        assert!(!kitty_animation_active(false, false));
    }

    #[tokio::test]
    async fn uncovering_a_suspended_surface_wakes_the_animation_pump() {
        let slot = SnapshotSlot::new();
        slot.set_attached(true);
        slot.set_render_suspended(true);
        assert!(slot.render_suspended());
        // Subscribe before the transition so the wake cannot be missed.
        let woken = slot.animation_woken();
        slot.set_render_suspended(false);
        tokio::time::timeout(std::time::Duration::from_secs(5), woken)
            .await
            .expect("becoming visible must wake the pump to resume a paused animation");
        assert!(!slot.render_suspended());

        slot.set_render_suspended(true);
        slot.set_attached(false);
        assert!(
            !slot.render_suspended(),
            "a new attachment starts with unknown, not suspended, visibility"
        );
    }
}

pub fn dispatch_main_thread_receipt<R: Runtime>(
    window: &Window<R>,
    task: impl FnOnce() + Send + 'static,
) -> tauri::Result<()> {
    #[cfg(test)]
    if let Some(dispatch) = window.try_state::<tests::RenderDispatch>() {
        dispatch
            .dispatch_windows
            .lock()
            .push(window.label().to_string());
        dispatch.submit_receipt(Box::new(task));
        return Ok(());
    }
    window.run_on_main_thread(task)
}

fn dispatch_render_on_main_thread<R: Runtime>(
    window: &Window<R>,
    task: impl FnOnce() + Send + 'static,
) -> tauri::Result<()> {
    #[cfg(test)]
    if let Some(dispatch) = window.try_state::<tests::RenderDispatch>() {
        dispatch
            .dispatch_windows
            .lock()
            .push(window.label().to_string());
        dispatch.submit(Box::new(task));
        return Ok(());
    }
    window.run_on_main_thread(task)
}

impl Clone for NativeTerminalSurfaceHostState {
    fn clone(&self) -> Self {
        Self {
            hosts: Arc::clone(&self.hosts),
            sessions: Arc::clone(&self.sessions),
            event_sink: Arc::clone(&self.event_sink),
            pty_resize_sink: Arc::clone(&self.pty_resize_sink),
            pty_redraw_sink: Arc::clone(&self.pty_redraw_sink),
            pending_startups: Arc::clone(&self.pending_startups),
            gpu_worker: Arc::clone(&self.gpu_worker),
            dom_overlay_owns_input: Arc::clone(&self.dom_overlay_owns_input),
            daemon_supports_session_bell_events: Arc::clone(
                &self.daemon_supports_session_bell_events,
            ),
            hibernated_sessions: Arc::clone(&self.hibernated_sessions),
            replay_settlement: Arc::clone(&self.replay_settlement),
            hibernation_locks: Arc::clone(&self.hibernation_locks),
            hidden_seq_counter: Arc::clone(&self.hidden_seq_counter),
            hidden_hibernate_delay: self.hidden_hibernate_delay,
            hidden_warm_cap: self.hidden_warm_cap,
        }
    }
}

impl Default for NativeTerminalSurfaceHostState {
    fn default() -> Self {
        Self {
            hosts: Arc::new(Mutex::new(HashMap::new())),
            sessions: Arc::new(Mutex::new(HashMap::new())),
            event_sink: Arc::new(RwLock::new(None)),
            pty_resize_sink: Arc::new(RwLock::new(None)),
            pty_redraw_sink: Arc::new(RwLock::new(None)),
            pending_startups: Arc::new(Mutex::new(HashSet::new())),
            dom_overlay_owns_input: Arc::new(AtomicBool::new(false)),
            daemon_supports_session_bell_events: Arc::new(AtomicBool::new(false)),
            hibernated_sessions: Arc::new(Mutex::new(HashMap::new())),
            replay_settlement: Arc::new(Mutex::new(HashMap::new())),
            hibernation_locks: Arc::new(Mutex::new(HashMap::new())),
            hidden_seq_counter: Arc::new(AtomicU64::new(0)),
            hidden_hibernate_delay: hidden_pane_hibernate_delay_from_env(),
            hidden_warm_cap: hidden_pane_warm_cap_from_env(),
            gpu_worker: Arc::new(
                GpuWorker::new("ferryx-gpu-worker").expect("spawn native terminal gpu worker"),
            ),
        }
    }
}

fn take_native_terminal_events(
    session: &mut NativeTerminalSession,
    session_id: &str,
) -> Vec<NativeTerminalEvent> {
    let mut events = Vec::with_capacity(3);
    if session.terminal.take_title_changed() {
        match session.terminal.title() {
            Ok(title) => events.push(NativeTerminalEvent::Title(NativeTerminalTitlePayload {
                session_id: session_id.to_string(),
                title,
            })),
            Err(error) => tracing::warn!(
                session_id,
                %error,
                "Failed to query native terminal title after title-change callback"
            ),
        }
    }
    let count = session.terminal.take_bell_count();
    if count > 0 {
        events.push(NativeTerminalEvent::Bell(NativeTerminalBellPayload {
            session_id: session_id.to_string(),
            count,
        }));
    }
    if let Some(event) = take_native_terminal_scrollbar_event(session, session_id) {
        events.push(event);
    }

    events
}

fn take_native_terminal_scrollbar_event(
    session: &mut NativeTerminalSession,
    session_id: &str,
) -> Option<NativeTerminalEvent> {
    let scrollbar = session.terminal.scrollbar().ok()?;
    let payload = NativeTerminalScrollbarPayload {
        session_id: session_id.to_string(),
        total: scrollbar.total,
        offset: scrollbar.offset,
        len: scrollbar.len,
    };
    session.scrollbar_overlay.metrics = Some(scrollbar);
    if session.last_scrollbar.as_ref() == Some(&payload) {
        return None;
    }
    let was_visible = session
        .last_scrollbar
        .as_ref()
        .is_some_and(|previous| previous.total > previous.len);
    let is_visible = payload.total > payload.len;
    session.last_scrollbar = Some(payload.clone());
    (was_visible || is_visible).then_some(NativeTerminalEvent::Scrollbar(payload))
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SessionRenderInput {
    pub(crate) snapshot: Arc<RenderSnapshot>,
    pub(crate) selection: Option<SelectionSnapshot>,
    pub(crate) scrollbar_overlay: Option<ScrollbarOverlayState>,
    pub(crate) attention_frame: bool,
    pub(crate) synchronized_output: bool,
}

fn preedit_char_wide(c: char) -> bool {
    matches!(
        c,
        '\u{1100}'..='\u{11ff}'
            | '\u{3130}'..='\u{318f}'
            | '\u{3400}'..='\u{4dbf}'
            | '\u{4e00}'..='\u{9fff}'
            | '\u{a960}'..='\u{a97f}'
            | '\u{ac00}'..='\u{d7a3}'
            | '\u{d7b0}'..='\u{d7ff}'
            | '\u{ff01}'..='\u{ff60}'
            | '\u{ffe0}'..='\u{ffe6}'
    )
}

fn apply_preedit_to_snapshot(snapshot: &mut RenderSnapshot, preedit: &str) {
    if preedit.is_empty() || snapshot.cursor.y >= snapshot.rows {
        return;
    }

    let cols = snapshot.cols as usize;
    let Some(row) = snapshot.grid.get_mut(snapshot.cursor.y as usize) else {
        return;
    };
    let mut col = snapshot.cursor.x as usize;

    for c in preedit.chars() {
        let wide = preedit_char_wide(c);
        let width = if wide { 2 } else { 1 };
        if col + width > cols || col + width > row.len() {
            break;
        }

        row[col] = CellSnapshot {
            text: c.into(),
            wide: if wide {
                CellWide::Wide
            } else {
                CellWide::Narrow
            },
            underline: true,
            ..Default::default()
        };
        if wide {
            row[col + 1] = CellSnapshot {
                wide: CellWide::SpacerTail,
                underline: true,
                ..Default::default()
            };
        }
        col += width;
    }
}

fn session_render_snapshot(
    session: &NativeTerminalSession,
) -> Result<SessionRenderInput, NativeTerminalError> {
    let selection =
        session
            .terminal
            .selection_range()?
            .map(
                |(start_col, start_row, end_col, end_row)| SelectionSnapshot {
                    start_col,
                    start_row,
                    end_col,
                    end_row,
                },
            );
    // Kitty animations advance once per prepared frame, before the image capture below, and
    // only for a visible pane. The tick invalidates image handles; the capture looks every
    // image up again.
    if kitty_animation_active(
        session.surface_attached,
        session.snapshot_slot.render_suspended(),
    ) {
        match session.terminal.advance_animations() {
            // A frame prepared outside the pump (focus, visibility, reattach) may have armed a
            // deadline the pump is not waiting on; let it re-read.
            Ok(true) => session.snapshot_slot.wake_animation(),
            Ok(false) => {}
            Err(error) => tracing::warn!(%error, "Failed to advance Kitty animations"),
        }
    }
    let mut snapshot = session.terminal.render_snapshot()?;
    #[cfg(test)]
    RENDER_SNAPSHOT_CALL_COUNT.fetch_add(1, Ordering::SeqCst);
    snapshot.cursor.visual_style = cursor_style_for_focus(session.focused);
    if session.focused {
        if let Some(preedit) = session
            .preedit
            .as_deref()
            .filter(|preedit| !preedit.is_empty())
        {
            apply_preedit_to_snapshot(&mut snapshot, preedit);
        }
    }
    let scrollbar_overlay = if session.scrollbar_overlay.visible {
        let metrics = session
            .terminal
            .scrollbar()
            .ok()
            .or(session.scrollbar_overlay.metrics);
        Some(ScrollbarOverlayState {
            visible: true,
            metrics,
        })
    } else {
        None
    };
    Ok(SessionRenderInput {
        snapshot: Arc::new(snapshot),
        selection,
        scrollbar_overlay,
        attention_frame: session.attention_frame,
        synchronized_output: session.terminal.synchronized_output_enabled()?,
    })
}

type SessionHandle = Arc<Mutex<NativeTerminalSession>>;
type SessionMap = Mutex<HashMap<String, SessionHandle>>;

fn session_handle(sessions: &SessionMap, session_id: &str) -> Option<SessionHandle> {
    sessions.lock().get(session_id).cloned()
}

fn read_session<T>(
    sessions: &SessionMap,
    session_id: &str,
    f: impl FnOnce(&NativeTerminalSession) -> T,
) -> Option<T> {
    let handle = session_handle(sessions, session_id)?;
    let session = handle.lock();
    Some(f(&session))
}

/// Whether `handle` is still the session registered under `session_id`. Close removes a session
/// while holding its lock, so a caller holding that lock gets a stable answer.
fn session_is_registered(sessions: &SessionMap, session_id: &str, handle: &SessionHandle) -> bool {
    sessions
        .lock()
        .get(session_id)
        .is_some_and(|current| Arc::ptr_eq(current, handle))
}

/// Runs `f` on a session only while `pump_generation` still owns it.
///
/// Every mutating pump branch goes through this: a retired pump can be parked on the session
/// mutex at the moment a new attach takes ownership, so a plain lookup would hand it a session
/// it no longer has any claim to. Aborting the task does not help, because cancellation is only
/// observed at an await point and the branch has already passed its last one. The map lock is
/// released before the session lock is taken, so feeding one session never blocks another.
fn with_session_owned_by<T>(
    sessions: &SessionMap,
    session_id: &str,
    owner: (u64, &Arc<SnapshotSlot>),
    f: impl FnOnce(&mut NativeTerminalSession) -> T,
) -> Option<T> {
    let handle = session_handle(sessions, session_id)?;
    let mut session = handle.lock();
    if session.pump_generation != owner.0
        || !Arc::ptr_eq(&session.snapshot_slot, owner.1)
        || !session_is_registered(sessions, session_id, &handle)
    {
        return None;
    }
    Some(f(&mut session))
}

/// Logs a terminal's memory once a compression pass completes.
fn trace_compressed_memory(session_id: &str, terminal: &NativeTerminal) {
    match terminal.memory_usage() {
        Ok(usage) => {
            let memory = crate::ipc::native_terminal::NativeTerminalMemoryReceipt::from(usage);
            tracing::debug!(
                session_id,
                resident_bytes = memory.resident_bytes,
                compressed_bytes = memory.compressed_bytes,
                image_bytes = memory.image_bytes,
                "Scrollback compression complete"
            );
        }
        Err(error) => tracing::debug!(session_id, %error, "Scrollback memory usage unavailable"),
    }
}

fn lock_replay_to_bottom(
    sessions: &SessionMap,
    session_id: &str,
    owner: (u64, &Arc<SnapshotSlot>),
) {
    with_session_owned_by(sessions, session_id, owner, |session| {
        let _ = session
            .terminal
            .scroll_viewport(crate::native_terminal::ScrollViewport::Bottom);
        session.publish_frame();
    });
}

/// The per-batch render receipt, built only when high-frequency debug events are enabled.
fn vt_consumed_debug_entry<S: serde::Serialize>(
    enabled: bool,
    session_id: &str,
    consumed_sequence: S,
) -> Option<serde_json::Value> {
    enabled.then(|| {
        serde_json::json!({
            "event": "terminal.render.vt_consumed",
            "details": {
                "sessionId": session_id,
                "consumedSequence": consumed_sequence,
                "renderedAt": std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .ok()
                    .map(|d| d.as_secs_f64() * 1000.0),
            }
        })
    })
}

type OutputChunk = (u64, bytes::Bytes);

/// Takes the output already queued behind `first` so one feed and one published frame cover it.
/// Stops at the first non-output message and returns it so the pump handles it next, in order.
fn drain_output_batch(
    first_sequence: u64,
    first_data: bytes::Bytes,
    messages: &mut tokio::sync::mpsc::Receiver<DaemonStreamMessage<'static>>,
) -> (Vec<OutputChunk>, Option<DaemonStreamMessage<'static>>) {
    let mut batch = vec![(first_sequence, first_data)];
    while batch.len() < OUTPUT_BATCH_MAX {
        match messages.try_recv() {
            Ok(DaemonStreamMessage::Output { sequence, data, .. }) => batch.push((sequence, data)),
            Ok(other) => return (batch, Some(other)),
            Err(_) => break,
        }
    }
    (batch, None)
}

/// Feeds every chunk above the applied watermark and returns the last sequence it applied.
fn feed_output_batch(
    session: &mut NativeTerminalSession,
    session_id: &str,
    batch: &[OutputChunk],
) -> Option<u64> {
    let mut applied = None;
    for (sequence, data) in batch {
        // A chunk at or below the watermark was already applied by the replay this pump was
        // started from. Feeding it would duplicate output; adopting its sequence would rewind
        // the cursor.
        if session.last_sequence.is_some_and(|last| *sequence <= last) {
            continue;
        }
        if let Err(err) = session.terminal.feed(data) {
            tracing::warn!(session_id, error = %err, "Failed to feed daemon output to native terminal");
        }
        if let Ok(true) = session.terminal.bracketed_paste_enabled() {
            session.bracketed_paste_seen = true;
        }
        session.last_sequence = Some(*sequence);
        applied = Some(*sequence);
    }
    applied
}

/// Ownership token minted by [`NativeTerminalSurfaceHostState::begin_replay_request`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayRequestToken {
    pub generation: u64,
    pub epoch: u64,
    pub last_sequence: Option<u64>,
    pub attempt_generation: Option<u64>,
    pub attach_tuple: Option<crate::daemon::protocol::PaneAttachTuple>,
    /// PTY lifetime whose output the resident grid holds, captured before this attach rebinds.
    pub resident_incarnation: Option<String>,
}

impl ReplayRequestToken {
    /// True when the attach rebinds the same PTY lifetime the resident grid was built from.
    ///
    /// A rolling handover hands the PTY and its sequence space to a successor daemon with a new
    /// epoch. The resident grid is still exact, so a continuation must not reset it: resetting
    /// would replay a ring that starts mid-frame and lose everything above the first cursor-up.
    pub fn continues_pty_lifetime(&self) -> bool {
        let incoming = self
            .attach_tuple
            .as_ref()
            .and_then(|tuple| tuple.incarnation.as_ref());
        matches!((self.resident_incarnation.as_ref(), incoming), (Some(resident), Some(incoming)) if resident == incoming)
    }
}

fn pane_liveness_tuple_matches(
    active: &crate::daemon::protocol::PaneAttachTuple,
    candidate: &crate::daemon::protocol::PaneAttachTuple,
) -> bool {
    // Compare the full frozen seven-field tuple; this deliberately supersedes the plan's older
    // “five-field” wording by also fencing incarnation and daemonEpoch.
    active.backend_session_id == candidate.backend_session_id
        && active.incarnation == candidate.incarnation
        && active.daemon_epoch == candidate.daemon_epoch
        && active.frontend_session_id == candidate.frontend_session_id
        && active.pane_identity == candidate.pane_identity
        && active.binding_key == candidate.binding_key
        && active.attempt_generation == candidate.attempt_generation
}

fn pane_liveness_presentation_receipt(
    attach_tuple: Option<crate::daemon::protocol::PaneAttachTuple>,
    presented: bool,
) -> Option<crate::daemon::protocol::PanePresentationReceipt> {
    if !presented {
        return None;
    }
    Some(crate::daemon::protocol::PanePresentationReceipt {
        attach_tuple: attach_tuple?,
        presented: true,
        presentation_time_unix_ms: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .and_then(|duration| u64::try_from(duration.as_millis()).ok()),
    })
}

fn pane_liveness_registration_matches(
    active: &crate::daemon::protocol::PaneAttachTuple,
    incoming: &crate::daemon::protocol::PaneAttachTuple,
) -> bool {
    if active.backend_session_id != incoming.backend_session_id
        || active.incarnation != incoming.incarnation
    {
        return false;
    }
    if incoming.attempt_generation > active.attempt_generation {
        return true;
    }
    active.frontend_session_id == incoming.frontend_session_id
        && active.pane_identity == incoming.pane_identity
        && active.binding_key == incoming.binding_key
        && active.attempt_generation == incoming.attempt_generation
}

#[cfg(test)]
mod pane_liveness_native_binding_tests {
    use super::pane_liveness_tuple_matches;
    use crate::daemon::protocol::PaneAttachTuple;
    use crate::native_terminal::engine::TerminalEngine;

    fn tuple() -> PaneAttachTuple {
        serde_json::from_value(serde_json::json!({
            "backendSessionId": "backend-1",
            "incarnation": "incarnation-1",
            "daemonEpoch": "7",
            "frontendSessionId": "frontend-1",
            "paneIdentity": "pane-1",
            "bindingKey": "binding-1",
            "attemptGeneration": 3
        }))
        .expect("valid seven-field pane attach tuple")
    }

    #[test]
    fn pane_liveness_native_binding_matches_all_seven_fields() {
        let active = tuple();
        assert!(pane_liveness_tuple_matches(&active, &tuple()));
        for (field, value) in [
            ("backendSessionId", serde_json::json!("backend-2")),
            ("incarnation", serde_json::json!("incarnation-2")),
            ("daemonEpoch", serde_json::json!("8")),
            ("frontendSessionId", serde_json::json!("frontend-2")),
            ("paneIdentity", serde_json::json!("pane-2")),
            ("bindingKey", serde_json::json!("binding-2")),
            ("attemptGeneration", serde_json::json!(4)),
        ] {
            let mut candidate = serde_json::to_value(tuple()).expect("serialize tuple");
            candidate[field] = value;
            let candidate: PaneAttachTuple =
                serde_json::from_value(candidate).expect("valid candidate tuple");
            assert!(!pane_liveness_tuple_matches(&active, &candidate), "{field}");
        }
    }

    #[test]
    fn pane_liveness_native_binding_positive_receipt_requires_real_presentation() {
        let tuple = tuple();
        assert!(super::pane_liveness_presentation_receipt(Some(tuple.clone()), false).is_none());
        let receipt = super::pane_liveness_presentation_receipt(Some(tuple.clone()), true)
            .expect("presented native frame has receipt");
        assert!(receipt.presented);
        assert!(super::pane_liveness_tuple_matches(
            &tuple,
            &receipt.attach_tuple
        ));
        assert!(super::pane_liveness_presentation_receipt(None, true).is_none());
    }

    #[test]
    fn pane_liveness_native_binding_rejects_stale_teardown_generation() {
        let active = tuple();
        let mut stale = tuple();
        stale.attempt_generation = active.attempt_generation - 1;
        assert!(!super::pane_liveness_tuple_matches(&active, &stale));
    }

    #[test]
    fn pane_liveness_native_binding_receipt_path_is_tuple_fenced() {
        let active = tuple();
        let mut stale = tuple();
        stale.daemon_epoch = "8".into();
        let receipt = super::pane_liveness_presentation_receipt(Some(stale), true)
            .expect("observed presentation forms receipt");
        assert!(!super::pane_liveness_tuple_matches(
            &active,
            &receipt.attach_tuple
        ));
    }

    #[test]
    fn pane_liveness_native_binding_unpresented_frame_has_no_receipt() {
        assert!(super::pane_liveness_presentation_receipt(Some(tuple()), false).is_none());
    }

    fn attachment(
        session_id: &str,
    ) -> (
        crate::daemon::DaemonAttachment,
        tokio::sync::mpsc::Sender<crate::daemon::DaemonStreamMessage<'static>>,
    ) {
        let (output, messages) = tokio::sync::mpsc::channel(1);
        (
            crate::daemon::DaemonAttachment {
                session_id: session_id.into(),
                epoch: 7,
                start_sequence: None,
                end_sequence: None,
                gap: None,
                history: bytes::Bytes::new(),
                history_segments: Vec::new(),
                pty_cols: Some(80),
                pty_rows: Some(24),
                remote_generation: None,
                vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
                messages,
                stream_task: tokio::spawn(std::future::pending()),
            },
            output,
        )
    }

    #[tokio::test]
    async fn pane_liveness_native_binding_new_completion_before_old_preserves_stream() {
        let state = super::NativeTerminalSurfaceHostState::default();
        let old = tuple();
        state
            .attach_test_session_for_liveness(&old.backend_session_id, 7, None)
            .unwrap();
        let old_token = state
            .begin_replay_request_with_tuple(&old.backend_session_id, Some(old.clone()))
            .unwrap();
        let mut new = old.clone();
        new.attempt_generation += 1;
        let new_token = state
            .begin_replay_request_with_tuple(&new.backend_session_id, Some(new.clone()))
            .unwrap();
        let (new_attachment, _new_output) = attachment(&new.backend_session_id);
        state
            .attach_daemon_attachment_with_client_and_token::<tauri::test::MockRuntime>(
                &new.backend_session_id,
                new_attachment,
                None,
                None,
                Some(new_token),
            )
            .unwrap();
        let stream_id = state
            .test_session(&new.backend_session_id)
            .lock()
            .stream_task
            .as_ref()
            .unwrap()
            .id();
        let (old_attachment, _old_output) = attachment(&old.backend_session_id);
        assert!(state
            .attach_daemon_attachment_with_client_and_token::<tauri::test::MockRuntime>(
                &old.backend_session_id,
                old_attachment,
                None,
                None,
                Some(old_token),
            )
            .is_err());
        assert_eq!(
            state.session_attach_tuple(&new.backend_session_id),
            Some(new.clone())
        );
        assert_eq!(
            state
                .test_session(&new.backend_session_id)
                .lock()
                .stream_task
                .as_ref()
                .unwrap()
                .id(),
            stream_id
        );
        state.teardown();
    }

    #[tokio::test]
    async fn pane_liveness_native_binding_old_teardown_preserves_new_pump_and_receipt() {
        let state = super::NativeTerminalSurfaceHostState::default();
        let old = tuple();
        state
            .attach_test_session_for_liveness(&old.backend_session_id, 7, None)
            .unwrap();
        let mut new = old.clone();
        new.attempt_generation += 1;
        let token = state
            .begin_replay_request_with_tuple(&new.backend_session_id, Some(new.clone()))
            .unwrap();
        let (attachment, _output) = attachment(&new.backend_session_id);
        state
            .attach_daemon_attachment_with_client_and_token::<tauri::test::MockRuntime>(
                &new.backend_session_id,
                attachment,
                None,
                None,
                Some(token),
            )
            .unwrap();
        let mut detached = state
            .subscribe_session_detach(&new.backend_session_id)
            .unwrap();
        detached.borrow_and_update();
        let pump_id = state
            .test_session(&new.backend_session_id)
            .lock()
            .pump_task
            .as_ref()
            .unwrap()
            .id();
        let bounds = super::LogicalBounds {
            x: 0.0,
            y: 0.0,
            width: 800.0,
            height: 480.0,
            scale_factor: 1.0,
        };
        let layout = state
            .prepare_session_layout(
                super::NativeTerminalBoundsRequest {
                    session_id: new.backend_session_id.clone(),
                    bounds,
                },
                super::font_manager::derived_cell_metrics(),
            )
            .unwrap();
        let slot = state
            .session_snapshot_slot(&new.backend_session_id)
            .unwrap();
        let mut presentations = slot.subscribe_presentations();
        let snapshot = state
            .snapshot_for_session(&new.backend_session_id)
            .unwrap()
            .unwrap();
        let receipt = super::NativeTerminalSurfaceReceipt {
            presented: true,
            ..super::NativeTerminalSurfaceReceipt::from_snapshot(
                layout,
                &snapshot,
                0,
                0,
                super::font_manager::derived_cell_metrics(),
                Some(bounds),
            )
        };
        assert!(slot.publish_presentation(
            slot.generation(),
            slot.current_epoch(),
            Some(&new),
            receipt
        ));
        presentations.borrow_and_update();
        assert!(!state.detach_session_fenced(&new.backend_session_id, Some(&old)));
        assert!(!state.close_session_fenced(&new.backend_session_id, Some(&old)));
        assert!(!detached.has_changed().unwrap());
        assert!(!presentations.has_changed().unwrap());
        assert!(presentations.borrow().as_ref().unwrap().receipt.presented);
        assert_eq!(
            state
                .test_session(&new.backend_session_id)
                .lock()
                .pump_task
                .as_ref()
                .unwrap()
                .id(),
            pump_id
        );
        assert_eq!(
            state.session_attach_tuple(&new.backend_session_id),
            Some(new)
        );
        state.teardown();
    }

    #[tokio::test]
    async fn pane_liveness_native_binding_epoch_handover_rebind_accepts_same_incarnation() {
        let state = super::NativeTerminalSurfaceHostState::default();
        let old = tuple();
        state
            .attach_test_session_for_liveness(&old.backend_session_id, 7, None)
            .unwrap();
        let old_token = state
            .begin_replay_request_with_tuple(&old.backend_session_id, Some(old.clone()))
            .unwrap();
        let mut new = old.clone();
        new.daemon_epoch = "8".into();
        let new_token = state
            .begin_replay_request_with_tuple(&new.backend_session_id, Some(new.clone()))
            .expect("same lifetime accepts new owner epoch");
        let (mut offer, _output) = attachment(&new.backend_session_id);
        offer.epoch = 8;
        state
            .attach_daemon_attachment_with_client_and_token::<tauri::test::MockRuntime>(
                &new.backend_session_id,
                offer,
                None,
                None,
                Some(new_token),
            )
            .unwrap();
        assert_eq!(
            state.session_attach_tuple(&new.backend_session_id),
            Some(new.clone())
        );
        assert_eq!(
            state
                .test_session(&new.backend_session_id)
                .lock()
                .daemon_epoch,
            8
        );
        assert!(!state
            .test_session(&new.backend_session_id)
            .lock()
            .owns_replay_request(&old_token));
        assert!(!state.detach_session_fenced(&new.backend_session_id, Some(&old)));
        let mut foreign = new.clone();
        foreign.incarnation = Some("foreign-lifetime".into());
        assert!(state
            .begin_replay_request_with_tuple(&new.backend_session_id, Some(foreign))
            .is_none());
        assert_eq!(
            state.session_attach_tuple(&new.backend_session_id),
            Some(new)
        );
        state.teardown();
    }

    fn visible_text(
        state: &super::NativeTerminalSurfaceHostState,
        session_id: &str,
    ) -> Vec<String> {
        let snapshot = state.snapshot_for_session(session_id).unwrap().unwrap();
        (0..24)
            .map(|row| snapshot.row_text(row).trim_end().to_string())
            .collect()
    }

    fn resident_offer(
        session_id: &str,
        epoch: u64,
        start: u64,
        end: u64,
        history: &'static [u8],
    ) -> (
        crate::daemon::DaemonAttachment,
        tokio::sync::mpsc::Sender<crate::daemon::DaemonStreamMessage<'static>>,
    ) {
        let (mut offer, output) = attachment(session_id);
        offer.epoch = epoch;
        offer.start_sequence = Some(start);
        offer.end_sequence = Some(end);
        offer.history = bytes::Bytes::from_static(history);
        (offer, output)
    }

    #[tokio::test]
    async fn handover_rebind_of_same_pty_lifetime_keeps_resident_grid() {
        let state = super::NativeTerminalSurfaceHostState::default();
        let old = tuple();
        state
            .attach_test_session_for_liveness(&old.backend_session_id, 7, None)
            .unwrap();
        let token = state
            .begin_replay_request_with_tuple(&old.backend_session_id, Some(old.clone()))
            .unwrap();
        let (offer, _first) = resident_offer(
            &old.backend_session_id,
            7,
            1,
            10,
            b"top line\r\nmiddle line\r\n",
        );
        state
            .attach_daemon_attachment_with_client_and_token::<tauri::test::MockRuntime>(
                &old.backend_session_id,
                offer,
                None,
                None,
                Some(token),
            )
            .unwrap();

        // The successor daemon serves the same PTY under a new epoch; its tail starts mid-frame
        // with a cursor-up that only lands correctly on top of the resident grid.
        let mut new = old.clone();
        new.daemon_epoch = "8".into();
        new.attempt_generation += 1;
        let token = state
            .begin_replay_request_with_tuple(&new.backend_session_id, Some(new.clone()))
            .unwrap();
        assert_eq!(token.last_sequence, Some(10));
        assert!(token.continues_pty_lifetime());
        let (offer, _second) = resident_offer(
            &new.backend_session_id,
            8,
            11,
            12,
            b"\x1b[1A\rrewritten\x1b[K",
        );
        state
            .attach_daemon_attachment_with_client_and_token::<tauri::test::MockRuntime>(
                &new.backend_session_id,
                offer,
                None,
                None,
                Some(token),
            )
            .unwrap();

        let rows = visible_text(&state, &new.backend_session_id);
        assert_eq!(
            &rows[..2],
            ["top line", "rewritten"],
            "resident grid must survive a handover rebind"
        );
        assert_eq!(
            state
                .test_session(&new.backend_session_id)
                .lock()
                .last_sequence,
            Some(12)
        );
        state.teardown();
    }

    #[tokio::test]
    async fn warm_reattach_accepts_a_paired_binding_whose_epoch_is_the_target_machine_epoch() {
        // A paired binding holds its target machine's daemon epoch, which never equals the epoch
        // of the daemon that serves the attach. The warm path must still be warm: falling through
        // to a full attach on every visibility toggle would re-attach the daemon and rebuild the
        // grid for a pane that never changed.
        let state = super::NativeTerminalSurfaceHostState::default();
        let mut active = tuple();
        active.daemon_epoch = "1794525374973".into();
        let id = &active.backend_session_id;
        state.attach_test_session_for_liveness(id, 7, None).unwrap();
        let token = state
            .begin_replay_request_with_tuple(id, Some(active.clone()))
            .unwrap();
        let (offer, _output) = resident_offer(id, 7, 1, 2, b"warm\r\n");
        state
            .attach_daemon_attachment_with_client_and_token::<tauri::test::MockRuntime>(
                id,
                offer,
                None,
                None,
                Some(token),
            )
            .unwrap();
        let handle = state.test_session(id);
        {
            // The served epoch is what the resident grid lives in.
            let session = handle.lock();
            assert_eq!(session.daemon_epoch, 7);
        }

        // Re-offering the very same binding takes the warm path instead of re-attaching.
        let reattached = state
            .reattach_existing_session_with_bounds_and_tuple(id, None, Some(&active))
            .expect("warm reattach must not be refused");
        assert!(
            reattached,
            "a live session with its own binding must reattach warm"
        );
        state.teardown();
    }

    #[tokio::test]
    async fn reattach_with_gap_preserves_pre_gap_scrollback() {
        let state = super::NativeTerminalSurfaceHostState::default();
        let active = tuple();
        let id = &active.backend_session_id;
        state.attach_test_session_for_liveness(id, 7, None).unwrap();
        let token = state
            .begin_replay_request_with_tuple(id, Some(active.clone()))
            .unwrap();
        let (mut offer, _first) = resident_offer(id, 7, 1, 30, b"");
        offer.history = bytes::Bytes::from(
            (0..30)
                .map(|line| format!("before-gap-{line}\r\n"))
                .collect::<String>(),
        );
        state
            .attach_daemon_attachment_with_client_and_token::<tauri::test::MockRuntime>(
                id,
                offer,
                None,
                None,
                Some(token),
            )
            .unwrap();
        let token = state
            .begin_replay_request_with_tuple(id, Some(active.clone()))
            .unwrap();
        let (mut offer, _second) = resident_offer(id, 7, 40, 41, b"after-gap\r\n");
        offer.gap = Some(crate::terminal::ReplayGap {
            requested_after_sequence: 30,
            available_from_sequence: 40,
        });
        state
            .attach_daemon_attachment_with_client_and_token::<tauri::test::MockRuntime>(
                id,
                offer,
                None,
                None,
                Some(token),
            )
            .unwrap();
        {
            let handle = state.test_session(id);
            let session = handle.lock();
            assert!(!session
                .terminal
                .search_grid("before-gap-0", false)
                .unwrap()
                .is_empty());
            assert!(!session
                .terminal
                .search_grid("after-gap", false)
                .unwrap()
                .is_empty());
            assert_eq!(session.last_sequence, Some(41));
        }
        state.teardown();
    }

    #[tokio::test]
    async fn new_pty_lifetime_under_new_epoch_rebuilds_from_offer() {
        let state = super::NativeTerminalSurfaceHostState::default();
        let old = tuple();
        state
            .attach_test_session_for_liveness(&old.backend_session_id, 7, None)
            .unwrap();
        let token = state
            .begin_replay_request_with_tuple(&old.backend_session_id, Some(old.clone()))
            .unwrap();
        let (offer, _first) =
            resident_offer(&old.backend_session_id, 7, 1, 10, b"stale output\r\n");
        state
            .attach_daemon_attachment_with_client_and_token::<tauri::test::MockRuntime>(
                &old.backend_session_id,
                offer,
                None,
                None,
                Some(token),
            )
            .unwrap();
        state
            .test_session(&old.backend_session_id)
            .lock()
            .incarnation = Some("previous-lifetime".into());

        let mut new = old.clone();
        new.daemon_epoch = "8".into();
        new.attempt_generation += 1;
        let token = state
            .begin_replay_request_with_tuple(&new.backend_session_id, Some(new.clone()))
            .unwrap();
        assert!(!token.continues_pty_lifetime());
        let (offer, _second) = resident_offer(&new.backend_session_id, 8, 1, 3, b"fresh output");
        state
            .attach_daemon_attachment_with_client_and_token::<tauri::test::MockRuntime>(
                &new.backend_session_id,
                offer,
                None,
                None,
                Some(token),
            )
            .unwrap();

        let rows = visible_text(&state, &new.backend_session_id);
        assert_eq!(rows[0], "fresh output");
        assert!(rows.iter().all(|row| !row.contains("stale output")));
        assert_eq!(
            state
                .test_session(&new.backend_session_id)
                .lock()
                .last_sequence,
            Some(3)
        );
        state.teardown();
    }

    #[tokio::test]
    async fn pane_liveness_native_binding_bounds_response_carries_observed_tuple() {
        let state = super::NativeTerminalSurfaceHostState::default();
        let active = tuple();
        state
            .attach_test_session_for_liveness(&active.backend_session_id, 7, None)
            .unwrap();
        state
            .test_session(&active.backend_session_id)
            .lock()
            .active_attach_tuple = Some(active.clone());
        let bounds = super::LogicalBounds {
            x: 0.0,
            y: 0.0,
            width: 800.0,
            height: 480.0,
            scale_factor: 1.0,
        };
        let layout = state
            .prepare_session_layout(
                super::NativeTerminalBoundsRequest {
                    session_id: active.backend_session_id.clone(),
                    bounds,
                },
                super::font_manager::derived_cell_metrics(),
            )
            .unwrap();
        let snapshot = state
            .snapshot_for_session(&active.backend_session_id)
            .unwrap()
            .unwrap();
        let receipt = super::NativeTerminalSurfaceReceipt {
            presented: true,
            ..super::NativeTerminalSurfaceReceipt::from_snapshot(
                layout,
                &snapshot,
                0,
                0,
                super::font_manager::derived_cell_metrics(),
                Some(bounds),
            )
        };
        assert_eq!(
            state.bound_presentation_observation(&active.backend_session_id, &receipt),
            (Some(active.clone()), false)
        );
        let slot = state
            .session_snapshot_slot(&active.backend_session_id)
            .unwrap();
        let mut presentations = slot.subscribe_presentations();
        assert!(slot.publish_presentation(
            slot.generation(),
            slot.current_epoch(),
            Some(&active),
            receipt
        ));
        assert!(presentations.has_changed().unwrap());
        presentations.borrow_and_update();
        assert_eq!(
            state.bound_presentation_observation(&active.backend_session_id, &receipt),
            (Some(active.clone()), true)
        );
        assert!(state.detach_session_fenced(&active.backend_session_id, Some(&active)));
        assert_eq!(
            state.bound_presentation_observation(&active.backend_session_id, &receipt),
            (Some(active), false)
        );
        state.teardown();
    }

    #[test]
    fn pane_liveness_registration_matches_accepts_newer_generation_with_evolved_binding() {
        let active: PaneAttachTuple = serde_json::from_value(serde_json::json!({
            "backendSessionId": "backend-1", "incarnation": "incarnation-1", "daemonEpoch": "7",
            "frontendSessionId": "front-1", "paneIdentity": "pane-1", "bindingKey": "bk-1", "attemptGeneration": 1
        })).unwrap();
        let incoming: PaneAttachTuple = serde_json::from_value(serde_json::json!({
            "backendSessionId": "backend-1", "incarnation": "incarnation-1", "daemonEpoch": "7",
            "frontendSessionId": "front-1", "paneIdentity": "pane-1", "bindingKey": "bk-2", "attemptGeneration": 2
        })).unwrap();
        assert!(super::pane_liveness_registration_matches(
            &active, &incoming
        ));
    }

    #[test]
    fn pane_liveness_registration_matches_rejects_older_generation() {
        let active: PaneAttachTuple = serde_json::from_value(serde_json::json!({
            "backendSessionId": "backend-1", "incarnation": "incarnation-1", "daemonEpoch": "7",
            "frontendSessionId": "front-1", "paneIdentity": "pane-1", "bindingKey": "bk-1", "attemptGeneration": 2
        })).unwrap();
        let incoming: PaneAttachTuple = serde_json::from_value(serde_json::json!({
            "backendSessionId": "backend-1", "incarnation": "incarnation-1", "daemonEpoch": "7",
            "frontendSessionId": "front-1", "paneIdentity": "pane-1", "bindingKey": "bk-1", "attemptGeneration": 1
        })).unwrap();
        assert!(!super::pane_liveness_registration_matches(
            &active, &incoming
        ));
    }

    #[tokio::test]
    async fn daemon_stream_exit_sets_output_stream_ended_and_finishes_output() {
        let state = super::NativeTerminalSurfaceHostState::default();
        let session_id = "test-exit-session";
        state
            .attach_test_session_for_liveness(session_id, 7, None)
            .unwrap();
        let token = state
            .begin_replay_request_with_tuple(session_id, None)
            .unwrap();
        let (output, messages) = tokio::sync::mpsc::channel(10);
        let attachment = crate::daemon::DaemonAttachment {
            session_id: session_id.into(),
            epoch: 7,
            start_sequence: None,
            end_sequence: None,
            gap: None,
            history: bytes::Bytes::new(),
            history_segments: Vec::new(),
            pty_cols: Some(80),
            pty_rows: Some(24),
            remote_generation: None,
            vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
            messages,
            stream_task: tokio::spawn(std::future::pending()),
        };
        state
            .attach_daemon_attachment_with_client_and_token::<tauri::test::MockRuntime>(
                session_id,
                attachment,
                None,
                None,
                Some(token),
            )
            .unwrap();

        assert!(!state.test_session(session_id).lock().output_stream_ended);

        output
            .send(crate::daemon::DaemonStreamMessage::Exit {
                session_id: session_id.into(),
                exit_code: Some(0),
                incarnation: None,
            })
            .await
            .unwrap();

        let mut pump_task = state
            .test_session(session_id)
            .lock()
            .pump_task
            .take()
            .expect("attached output pump");
        let completed =
            tokio::time::timeout(std::time::Duration::from_secs(3), &mut pump_task).await;
        if completed.is_err() {
            pump_task.abort();
            let _ = pump_task.await;
        }
        let ended = state.test_session(session_id).lock().output_stream_ended;
        state.teardown();
        completed
            .expect("Exit must complete the subscribed output pump")
            .expect("output pump task");
        assert!(ended);
    }

    #[tokio::test]
    async fn fresh_session_attach_restores_initial_geometry_after_history_segments() {
        use super::TerminalEngine as _;

        let state = super::NativeTerminalSurfaceHostState::default();
        let session_id = "fresh-session-geometry";
        let (_, messages) = tokio::sync::mpsc::channel(1);
        let attachment = crate::daemon::DaemonAttachment {
            session_id: session_id.into(),
            epoch: 7,
            start_sequence: None,
            end_sequence: None,
            gap: None,
            history: bytes::Bytes::new(),
            history_segments: vec![crate::terminal::output_hub::HistorySegment {
                cols: Some(80),
                rows: Some(24),
                bytes: b"hello world\n".to_vec(),
            }],
            pty_cols: Some(140),
            pty_rows: Some(50),
            remote_generation: None,
            vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
            messages,
            stream_task: tokio::spawn(std::future::pending()),
        };
        state
            .attach_daemon_attachment_with_client_and_token::<tauri::test::MockRuntime>(
                session_id, attachment, None, None, None,
            )
            .unwrap();

        let dims = state
            .test_session(session_id)
            .lock()
            .terminal
            .dimensions()
            .unwrap();
        assert_eq!(dims, (140, 50));
        state.teardown();
    }
}

/// How a replay offer relates to what the resident grid has already applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayVerdict {
    /// Every offered byte is new and continues the applied stream: feed without resetting.
    Delta,
    /// The offer is already fully applied: feeding it again would duplicate output.
    NoOp,
    /// The resident grid cannot be reconciled with the offer, so the offer is the only truth.
    Rebuild,
}

/// Classifies a replay offer against the resident grid's last applied sequence.
///
/// `is_delta` is the producer's own statement that no bytes were lost; sequence numbers alone
/// cannot establish it, because a resize allocates a sequence without publishing a chunk and so
/// leaves a legitimate hole that is indistinguishable from dropped output. Anything unproven
/// resolves to [`ReplayVerdict::Rebuild`], which is what this code did unconditionally before.
pub fn classify_replay(
    last_applied: Option<u64>,
    start_sequence: Option<u64>,
    end_sequence: Option<u64>,
    is_delta: Option<bool>,
) -> ReplayVerdict {
    let Some(last_applied) = last_applied else {
        return ReplayVerdict::Rebuild;
    };
    if is_delta != Some(true) {
        return ReplayVerdict::Rebuild;
    }
    // A stale snapshot may report an end at or below what the grid already has; replaying it
    // would duplicate output, and adopting its end would rewind the cursor for the next offer.
    if end_sequence.is_some_and(|end| end <= last_applied) {
        return ReplayVerdict::NoOp;
    }
    match start_sequence {
        // Segment payloads carry no per-sequence offsets, so an offer that straddles the applied
        // boundary cannot be trimmed to its unapplied tail.
        Some(start) if start > last_applied => ReplayVerdict::Delta,
        _ => ReplayVerdict::Rebuild,
    }
}

/// A throwaway terminal rebuilt from an attach answer's history, for reading a session whose pane
/// holds no terminal (Tier-2 hibernation). PTY writes stay suppressed: the history already reached
/// the program, so a query in it must not be answered again.
pub(crate) fn terminal_from_attachment_history(
    cols: u16,
    rows: u16,
    history: &[u8],
    segments: &[HistorySegment],
) -> Result<NativeTerminal, NativeTerminalError> {
    let mut terminal = NativeTerminal::new(cols, rows)?;
    let _ = terminal.set_scrollback_limit_lines(Some(cached_terminal_preferences().scrollback));
    terminal.set_pty_writes_suppressed(true);
    feed_attachment_history(&mut terminal, history, segments)?;
    terminal.discard_buffered_pty_writes();
    Ok(terminal)
}

/// [`terminal_from_attachment_history`] for a hibernated pane that kept its scrollback: the kept
/// screen and scrollback, then the daemon's output after the record's cursor. When the daemon
/// reports a same-epoch `ReplayGap`, the pre-gap active viewport is pushed into scrollback first so
/// post-gap screen seeds (`\x1b[H`) or ConPTY/TUI clears (`\x1b[2J\x1b[1;1H`) cannot overwrite kept
/// active-screen lines.
pub(crate) fn terminal_from_hibernated_scrollback(
    scrollback: &HibernatedScrollback,
    history: &[u8],
    segments: &[HistorySegment],
    has_gap: bool,
    pty_dims: Option<(u16, u16)>,
) -> Result<NativeTerminal, NativeTerminalError> {
    let mut terminal = scrollback.terminal()?;
    if has_gap {
        let replay_dims = segments
            .first()
            .and_then(|segment| segment.cols.zip(segment.rows))
            .or(pty_dims);
        prepare_terminal_for_resync_replay(&mut terminal, None, replay_dims, None)?;
    } else if segments.is_empty() {
        if let Some((cols, rows)) = pty_dims {
            if terminal.dimensions()? != (cols, rows) {
                let metrics = font_manager::derived_cell_metrics();
                terminal.resize(cols, rows, metrics.width_px, metrics.height_px)?;
            }
        }
    }
    feed_attachment_history(&mut terminal, history, segments)?;
    terminal.discard_buffered_pty_writes();
    Ok(terminal)
}

/// Prepares a terminal with resident scrollback/screen content for a post-gap resync or replay:
/// returns the VT parser to ground, closes synchronized output, resizes to `replay_dims` (if any)
/// before scrolling so growing rows cannot pull pre-gap lines back out of scrollback, writes the
/// optional in-band `notice` immediately after the last populated active row, and scrolls every
/// populated active row (including `notice`) into scrollback with the cursor homed at `(1, 1)`.
fn prepare_terminal_for_resync_replay(
    terminal: &mut NativeTerminal,
    notice: Option<&str>,
    replay_dims: Option<(u16, u16)>,
    cell_metrics: Option<CellMetrics>,
) -> Result<(), NativeTerminalError> {
    terminal.feed(b"\x18\x1b\\\x1b[0m")?;
    terminal.finish_synchronized_output()?;

    if terminal.is_alternate_screen().unwrap_or(false) {
        if let Some(notice) = notice {
            terminal.feed_str("\r\n")?;
            terminal.feed_str(notice)?;
            terminal.feed_str("\r\n")?;
        }
        return Ok(());
    }

    if let Some((cols, rows)) = replay_dims {
        if terminal.dimensions()? != (cols, rows) {
            let metrics = cell_metrics.unwrap_or_else(font_manager::derived_cell_metrics);
            terminal.resize(cols, rows, metrics.width_px, metrics.height_px)?;
        }
    }

    // Reset horizontal/vertical scroll margins and origin mode so newlines at the bottom row
    // scroll the entire active viewport cleanly into scrollback.
    terminal.feed(b"\x1b[?69l\x1b[?6l\x1b[r")?;

    let (_, rows) = terminal.dimensions()?;
    let rows_usize = usize::from(rows);
    let scrollback = terminal.scrollback_rows()?;
    let mut populated_active_rows = 0usize;
    for offset in (0..rows_usize).rev() {
        if !terminal
            .screen_row_text(scrollback + offset)?
            .trim_end()
            .is_empty()
        {
            populated_active_rows = offset + 1;
            break;
        }
    }

    let rows_to_push = if let Some(notice) = notice {
        if populated_active_rows < rows_usize {
            let target_row_1based = populated_active_rows + 1;
            terminal.feed_str(&format!("\x1b[{target_row_1based};1H"))?;
        } else {
            terminal.feed_str(&format!("\x1b[{rows};1H\r\n"))?;
        }
        terminal.feed_str(notice)?;
        let (_, cursor_y) = terminal.cursor_position()?;
        (usize::from(cursor_y) + 1).min(rows_usize)
    } else {
        populated_active_rows
    };

    if rows_to_push > 0 {
        terminal.feed_str(&format!("\x1b[{rows};1H"))?;
        let newlines = "\r\n".repeat(rows_to_push);
        terminal.feed(newlines.as_bytes())?;
    }
    terminal.feed(b"\x1b[H")?;
    Ok(())
}

fn feed_attachment_history(
    terminal: &mut NativeTerminal,
    history: &[u8],
    segments: &[HistorySegment],
) -> Result<(), NativeTerminalError> {
    if segments.is_empty() {
        return terminal.feed(history);
    }
    for segment in segments {
        if let (Some(cols), Some(rows)) = (segment.cols, segment.rows) {
            if terminal.dimensions()? != (cols, rows) {
                let metrics = font_manager::derived_cell_metrics();
                terminal.resize(cols, rows, metrics.width_px, metrics.height_px)?;
            }
        }
        terminal.feed(&segment.bytes)?;
    }
    Ok(())
}

fn emit_native_terminal_event<R: Runtime>(
    app: Option<&tauri::AppHandle<R>>,
    event_sink: &RwLock<Option<NativeTerminalEventSink>>,
    event: NativeTerminalEvent,
) {
    if let Some(app) = app {
        let result = match &event {
            NativeTerminalEvent::Title(payload) => emit_to_session_owner(
                app,
                &payload.session_id,
                NATIVE_TERMINAL_TITLE_EVENT,
                payload,
            ),
            NativeTerminalEvent::Bell(payload) => emit_to_session_owner(
                app,
                &payload.session_id,
                NATIVE_TERMINAL_BELL_EVENT,
                payload,
            ),
            NativeTerminalEvent::AgentState(payload) => emit_to_session_owner(
                app,
                &payload.session_id,
                NATIVE_TERMINAL_AGENT_STATE_EVENT,
                payload,
            ),
            NativeTerminalEvent::Scrollbar(payload) => emit_to_session_owner(
                app,
                &payload.session_id,
                NATIVE_TERMINAL_SCROLLBAR_EVENT,
                payload,
            ),
            NativeTerminalEvent::Hibernated(payload) => emit_to_session_owner(
                app,
                &payload.session_id,
                NATIVE_TERMINAL_HIBERNATED_EVENT,
                payload,
            ),
        };
        if let Err(error) = result {
            tracing::debug!(%error, "Failed to emit native terminal event");
        }
    }
    let sink = event_sink.read().clone();
    if let Some(sink) = sink {
        sink(event);
    }
}

impl NativeTerminalSurfaceHostState {
    pub fn reset_agent_state<R: Runtime>(
        &self,
        session_id: &str,
        app: Option<&tauri::AppHandle<R>>,
    ) {
        let changed = {
            if let Some(handle) = self.session(session_id) {
                let mut sess = handle.lock();
                sess.agent_reports_own_state = false;
                sess.last_agent_activity = Some(crate::agent_detect::AgentActivity::Idle);
                true
            } else {
                false
            }
        };
        if changed {
            let payload = NativeTerminalAgentStatePayload {
                session_id: session_id.to_string(),
                state: "idle".to_string(),
                rule_id: "manual-reset".to_string(),
                manifest_id: "".to_string(),
                agent: None,
                provider_session: None,
                detail: None,
                is_snapshot: false,
                state_source: None,
                outcome: None,
                kind: None,
                authoritative_identity: false,
            };
            emit_native_terminal_event(
                app,
                &self.event_sink,
                NativeTerminalEvent::AgentState(payload),
            );
        }
    }

    pub fn has_focused_session(&self) -> bool {
        self.session_handles().iter().any(|(_, session)| {
            let focused = session.lock().focused;
            focused
        })
    }

    pub fn set_event_sink(&self, sink: NativeTerminalEventSink) {
        *self.event_sink.write() = Some(sink);
    }

    pub fn set_pty_resize_sink_if_absent(&self, sink: NativeTerminalPtyResizeSink) -> bool {
        let mut current = self.pty_resize_sink.write();
        if current.is_some() {
            return false;
        }
        *current = Some(sink);
        true
    }

    fn notify_pty_resize(&self, session_id: &str, cols: u16, rows: u16) {
        if let Some(sink) = self.pty_resize_sink.read().clone() {
            sink(session_id, cols, rows);
        }
    }

    pub fn set_pty_redraw_sink_if_absent(&self, sink: NativeTerminalPtyRedrawSink) -> bool {
        let mut current = self.pty_redraw_sink.write();
        if current.is_some() {
            return false;
        }
        *current = Some(sink);
        true
    }

    fn notify_pty_redraw(&self, session_id: &str, cols: u16, rows: u16) {
        if let Some(sink) = self.pty_redraw_sink.read().clone() {
            sink(session_id, cols, rows);
        }
    }

    pub fn session_layout(&self, session_id: &str) -> Option<SurfaceCompositionLayout> {
        read_session(&self.sessions, session_id, |session| session.layout).flatten()
    }

    pub fn session_logical_bounds(&self, session_id: &str) -> Option<LogicalBounds> {
        read_session(&self.sessions, session_id, |session| session.logical_bounds).flatten()
    }

    pub fn session_cell_metrics(&self, session_id: &str) -> Option<CellMetrics> {
        read_session(&self.sessions, session_id, |session| session.cell_metrics).flatten()
    }

    pub fn set_scrollbar_overlay_visible(
        &self,
        session_id: &str,
        visible: bool,
    ) -> Result<(), NativeTerminalError> {
        validate_session_id(session_id)?;
        let handle = self
            .session(session_id)
            .ok_or(NativeTerminalError::NoValue)?;
        let mut session = handle.lock();
        session.scrollbar_overlay.visible = visible;
        if visible {
            if let Ok(scrollbar) = session.terminal.scrollbar() {
                session.scrollbar_overlay.metrics = Some(scrollbar);
            }
        }
        Ok(())
    }

    pub fn set_attention_frame(
        &self,
        session_id: &str,
        attention: bool,
    ) -> Result<(), NativeTerminalError> {
        validate_session_id(session_id)?;
        let handle = self
            .session(session_id)
            .ok_or(NativeTerminalError::NoValue)?;
        let mut session = handle.lock();
        session.attention_frame = attention;
        Ok(())
    }

    /// Maps DOM logical coordinates against attached session viewports.
    /// Uses half-open bounds `left <= x < right` and `top <= y < bottom` so split
    /// boundaries deterministically map to exactly one pane.
    pub fn session_at_logical_point(&self, lx: f64, ly: f64) -> Option<String> {
        self.session_at_logical_point_matching(lx, ly, |_| true)
    }

    /// The first attached session under the logical point that `accept` admits, e.g. only the
    /// sessions owned by the clicked window. `accept` runs with no session lock held.
    pub fn session_at_logical_point_matching(
        &self,
        lx: f64,
        ly: f64,
        accept: impl Fn(&str) -> bool,
    ) -> Option<String> {
        self.session_handles()
            .into_iter()
            .find_map(|(id, session)| {
                let under_point = {
                    let session = session.lock();
                    session.surface_attached
                        && session
                            .logical_bounds
                            .is_some_and(|bounds| bounds.contains(lx, ly))
                };
                (under_point && accept(&id)).then_some(id)
            })
    }

    pub fn with_session_terminal_and_context<T>(
        &self,
        session_id: &str,
        f: impl FnOnce(&mut NativeTerminal, bool) -> Result<T, NativeTerminalError>,
    ) -> Result<T, NativeTerminalError> {
        validate_session_id(session_id)?;
        let handle = self
            .session(session_id)
            .ok_or(NativeTerminalError::NoValue)?;
        let mut session = handle.lock();
        let is_agent = session.last_agent_activity.is_some() || session.agent_reports_own_state;
        let bracketed_effective = session.bracketed_paste_seen || is_agent;
        f(&mut session.terminal, bracketed_effective)
    }

    pub fn with_session_terminal<T>(
        &self,
        session_id: &str,
        f: impl FnOnce(&mut NativeTerminal) -> Result<T, NativeTerminalError>,
    ) -> Result<T, NativeTerminalError> {
        self.with_session_terminal_and_context(session_id, |term, _| f(term))
    }

    /// Like [`Self::with_session_terminal`] for requests that read scrollback (search,
    /// select-all, copy). Reading restores compressed pages, so the session pump is told to
    /// re-arm idle compression.
    pub fn with_session_history<T>(
        &self,
        session_id: &str,
        f: impl FnOnce(&mut NativeTerminal) -> Result<T, NativeTerminalError>,
    ) -> Result<T, NativeTerminalError> {
        validate_session_id(session_id)?;
        let handle = self
            .session(session_id)
            .ok_or(NativeTerminalError::NoValue)?;
        let mut session = handle.lock();
        let result = f(&mut session.terminal);
        session.snapshot_slot.mark_history_read();
        result
    }

    pub fn reapply_theme_to_sessions(&self) {
        let theme = &cached_terminal_preferences().theme;
        for (session_id, session) in self.session_handles() {
            let applied = session.lock().terminal.apply_theme_preferences(theme);
            if let Err(error) = applied {
                tracing::warn!(
                    session_id = %session_id,
                    ?error,
                    "ghostty theme injection failed on reapply; using built-in palette"
                );
            }
        }
    }

    pub fn reapply_scrollback_to_sessions(&self) {
        let scrollback = cached_terminal_preferences().scrollback;
        for (session_id, session) in self.session_handles() {
            let applied = session
                .lock()
                .terminal
                .set_scrollback_limit_lines(Some(scrollback));
            if let Err(error) = applied {
                tracing::warn!(
                    session_id = %session_id,
                    ?error,
                    "ghostty scrollback limit update failed on reapply"
                );
            }
        }
    }

    /// Notifies every live session whose program enabled DEC mode 2031 that the color scheme
    /// changed to `appearance`. Sessions without 2031, or replaying history, get nothing.
    ///
    /// Holding each session's lock serializes this with that session's history replay, which runs
    /// under the same lock with PTY writes suppressed.
    pub fn report_color_scheme_to_sessions(&self, appearance: crate::terminal::TerminalAppearance) {
        for (session_id, session) in self.session_handles() {
            let session = session.lock();
            if session.output_stream_ended {
                continue;
            }
            if let Err(error) = session.terminal.report_color_scheme_change(appearance) {
                tracing::warn!(
                    session_id = %session_id,
                    ?error,
                    "color scheme report (DEC 2031) failed"
                );
            }
        }
    }

    /// Rejects geometry work for a session with no mounted compositor surface.
    ///
    /// Returns [`NativeTerminalError::SessionDetached`] for both a closed session and one that is
    /// still streaming in the background after its pane unmounted.
    pub fn ensure_surface_attached(&self, session_id: &str) -> Result<(), NativeTerminalError> {
        validate_session_id(session_id)?;
        match self.session(session_id) {
            Some(session) if session.lock().surface_attached => Ok(()),
            Some(_) | None => Err(NativeTerminalError::SessionDetached(session_id.to_string())),
        }
    }

    fn lock_attached_hosts(
        &self,
        session_id: &str,
    ) -> Result<parking_lot::MutexGuard<'_, HostMap>, NativeTerminalError> {
        let hosts = self.hosts.lock();
        self.ensure_surface_attached(session_id)?;
        Ok(hosts)
    }

    pub fn emit_scrollbar_if_changed<R: Runtime>(
        &self,
        app: Option<&tauri::AppHandle<R>>,
        session_id: &str,
    ) {
        let event = {
            let Some(handle) = self.session(session_id) else {
                return;
            };
            let mut session = handle.lock();
            take_native_terminal_scrollbar_event(&mut session, session_id)
        };
        if let Some(event) = event {
            emit_native_terminal_event(app, &self.event_sink, event);
        }
    }

    pub fn prepare_session_layout(
        &self,
        request: NativeTerminalBoundsRequest,
        cell_metrics: CellMetrics,
    ) -> Result<SurfaceCompositionLayout, NativeTerminalError> {
        self.prepare_session_layout_fenced(request, cell_metrics, None, None)
    }

    /// [`Self::prepare_session_layout`] for a cold reattach of a hibernated pane: a pane that is
    /// not live yet gets its terminal back from the record's captured scrollback, with the replay
    /// cursor and epoch it was hibernated at, so the attach asks the daemon only for later output.
    /// Without captured scrollback this is a plain reservation and the attach replays in full.
    pub fn prepare_hibernated_session_layout(
        &self,
        request: NativeTerminalBoundsRequest,
        cell_metrics: CellMetrics,
        record: &HibernatedSessionRecord,
    ) -> Result<SurfaceCompositionLayout, NativeTerminalError> {
        self.prepare_session_layout_fenced(request, cell_metrics, None, Some(record))
    }

    fn prepare_session_layout_fenced(
        &self,
        request: NativeTerminalBoundsRequest,
        cell_metrics: CellMetrics,
        token: Option<&ReplayRequestToken>,
        resume: Option<&HibernatedSessionRecord>,
    ) -> Result<SurfaceCompositionLayout, NativeTerminalError> {
        let layout = request.layout(cell_metrics)?;
        let mut sessions = self.sessions.lock();
        let existing = sessions.get(&request.session_id).cloned();
        let (handle, initialized) = match existing {
            Some(handle) => {
                drop(sessions);
                (handle, false)
            }
            None if token.is_some() => {
                return Err(NativeTerminalError::SessionDetached(request.session_id));
            }
            None => {
                let prefs = cached_terminal_preferences();
                let seed = resume.and_then(|record| record.scrollback.as_deref());
                let (mut terminal, last_sequence, daemon_epoch) = match (resume, seed) {
                    (Some(record), Some(seed)) => {
                        let terminal = seed.terminal()?;
                        terminal.set_pty_writes_suppressed(false);
                        (terminal, record.last_sequence, record.daemon_epoch)
                    }
                    _ => {
                        let mut terminal = NativeTerminal::new(layout.cols, layout.rows)?;
                        let _ = terminal.set_scrollback_limit_lines(Some(prefs.scrollback));
                        (terminal, None, 0)
                    }
                };
                if let Err(error) = terminal.apply_theme_preferences(&prefs.theme) {
                    tracing::warn!(
                        ?error,
                        "ghostty theme injection failed; using built-in palette"
                    );
                }
                let (update_sender, _) = tokio::sync::watch::channel(());
                let render_coordinator = Arc::new(RenderScheduleCoordinator::new());
                let handle = Arc::new(Mutex::new(NativeTerminalSession {
                    terminal,
                    focused: false,
                    preedit: None,
                    layout: None,
                    logical_bounds: None,
                    cell_metrics: None,
                    stream_task: None,
                    pump_task: None,
                    pty_write_task: None,
                    is_remote: false,
                    remote_generation: None,
                    last_sequence,
                    daemon_epoch,
                    pump_generation: 0,
                    active_attach_tuple: None,
                    attempt_generation: 0,
                    incarnation: None,
                    update_sender,
                    detach_sender: tokio::sync::watch::channel(()).0,
                    render_coordinator,
                    last_agent_activity: None,
                    last_provider_session: None,
                    last_agent_identity: None,
                    screen_agent: None,
                    last_scrollbar: None,
                    scrollbar_overlay: ScrollbarOverlayState::default(),
                    attention_frame: false,
                    agent_reports_own_state: false,
                    surface_attached: true,
                    output_stream_ended: false,
                    bracketed_paste_seen: false,
                    snapshot_slot: Arc::new(SnapshotSlot::new()),
                    pty_resized_at: None,
                    host_answers_vt_queries: false,
                    hidden_seq: None,
                    hidden_since: None,
                    hibernate_notify: Arc::new(tokio::sync::Notify::new()),
                }));
                sessions.insert(request.session_id.clone(), Arc::clone(&handle));
                drop(sessions);
                (handle, true)
            }
        };
        let mut session = handle.lock();
        if let Some(token) = token {
            if !session.owns_replay_request(token) {
                return Err(NativeTerminalError::SessionDetached(request.session_id));
            }
            session.surface_attached = true;
        }
        if !session.surface_attached
            || !session_is_registered(&self.sessions, &request.session_id, &handle)
        {
            return Err(NativeTerminalError::SessionDetached(request.session_id));
        }

        let prior_scrollbar = session.terminal.scrollbar().ok();
        let is_at_bottom = prior_scrollbar.is_none_or(|sb| {
            let max_offset = sb.total.saturating_sub(sb.len);
            max_offset == 0 || sb.offset >= max_offset.saturating_sub(BOTTOM_LOCK_TOLERANCE_ROWS)
        });
        let prior_scroll_ratio = if is_at_bottom {
            None
        } else {
            prior_scrollbar.and_then(|sb| {
                let max_offset = sb.total.saturating_sub(sb.len);
                if max_offset > 0 {
                    Some(sb.offset as f64 / max_offset as f64)
                } else {
                    None
                }
            })
        };

        let dimensions_changed = session.terminal.dimensions()? != (layout.cols, layout.rows);
        let metrics_changed = session.cell_metrics != Some(cell_metrics);
        let resized = if initialized || dimensions_changed || metrics_changed {
            session.terminal.resize(
                layout.cols,
                layout.rows,
                cell_metrics.width_px,
                cell_metrics.height_px,
            )?;

            if let Some(ratio) = prior_scroll_ratio {
                if let Ok(new_sb) = session.terminal.scrollbar() {
                    let new_max_offset = new_sb.total.saturating_sub(new_sb.len);
                    if new_max_offset > 0 {
                        let target_offset = (ratio * new_max_offset as f64).round() as usize;
                        let _ = session.terminal.scroll_viewport(
                            crate::native_terminal::ScrollViewport::Row(target_offset),
                        );
                    }
                }
            } else {
                let _ = session
                    .terminal
                    .scroll_viewport(crate::native_terminal::ScrollViewport::Bottom);
            }
            dimensions_changed
        } else {
            // No re-lock here. A bounds update with unchanged dimensions still runs on every
            // wheel-triggered render, and the tolerance above cannot tell "one notch above the
            // tail" from "at the tail": snapping here consumed the scroll the user had just
            // requested, so the pane looked unresponsive. Keeping the bottom is the resize
            // path's job, where the grid actually changes underneath the viewport.
            false
        };
        session.layout = Some(layout);
        session.logical_bounds = Some(request.bounds);
        session.cell_metrics = Some(cell_metrics);
        if resized && !initialized {
            session.pty_resized_at = Some(std::time::Instant::now());
        }
        session.snapshot_slot.set_attached(true);
        session.publish_frame();
        drop(session);
        if initialized || resized {
            self.notify_pty_resize(&request.session_id, layout.cols, layout.rows);
        }
        Ok(layout)
    }

    fn presentation_geometry_for_session(&self, session_id: &str) -> SurfacePresentationGeometry {
        let hosts = self.hosts.lock();
        let viewers = hosts.get(session_id);
        viewers
            .and_then(|viewers| {
                viewers
                    .size_driver
                    .as_ref()
                    .and_then(|driver| viewers.hosts.get(driver))
                    .or_else(|| viewers.hosts.values().next())
            })
            .map_or(SurfacePresentationGeometry::Default, |host| {
                host.active_presentation_geometry()
            })
    }

    pub fn attach_daemon_attachment_with_bounds<R: Runtime>(
        &self,
        session_id: &str,
        attachment: DaemonAttachment,
        app: Option<tauri::AppHandle<R>>,
        bounds: Option<LogicalBounds>,
    ) -> Result<(), NativeTerminalError> {
        self.attach_daemon_attachment_with_bounds_and_client(
            session_id, attachment, app, bounds, None,
        )
    }

    pub fn attach_daemon_attachment_with_bounds_and_client<R: Runtime>(
        &self,
        session_id: &str,
        attachment: DaemonAttachment,
        app: Option<tauri::AppHandle<R>>,
        bounds: Option<LogicalBounds>,
        daemon_client: Option<Arc<crate::daemon::DaemonClient>>,
    ) -> Result<(), NativeTerminalError> {
        self.attach_daemon_attachment_with_bounds_client_and_token(
            session_id,
            attachment,
            app,
            bounds,
            daemon_client,
            None,
        )
    }

    pub fn attach_daemon_attachment_with_bounds_client_and_token<R: Runtime>(
        &self,
        session_id: &str,
        attachment: DaemonAttachment,
        app: Option<tauri::AppHandle<R>>,
        bounds: Option<LogicalBounds>,
        daemon_client: Option<Arc<crate::daemon::DaemonClient>>,
        token: Option<ReplayRequestToken>,
    ) -> Result<(), NativeTerminalError> {
        validate_session_id(session_id)?;
        if token.is_none() && self.session_attach_tuple(session_id).is_some() {
            attachment.stream_task.abort();
            return Err(NativeTerminalError::SessionDetached(session_id.to_string()));
        }
        if let Some(bounds) = bounds {
            let layout = self
                .presentation_geometry_for_session(session_id)
                .resolve(bounds)
                .and_then(|bounds| {
                    let metrics = font_manager::derived_cell_metrics_for_scale(bounds.scale_factor);
                    self.prepare_session_layout_fenced(
                        NativeTerminalBoundsRequest {
                            session_id: session_id.to_string(),
                            bounds,
                        },
                        metrics,
                        token.as_ref(),
                        None,
                    )
                });
            if let Err(error) = layout {
                tracing::warn!(
                    session_id,
                    ?error,
                    "initial bounds layout failed during attach; falling back to default dimensions"
                );
            }
        }
        self.attach_daemon_attachment_with_client_and_token(
            session_id,
            attachment,
            app,
            daemon_client,
            token,
        )
    }

    pub fn reattach_existing_session_with_bounds(
        &self,
        session_id: &str,
        bounds: Option<LogicalBounds>,
    ) -> Result<bool, NativeTerminalError> {
        self.reattach_existing_session_with_bounds_and_tuple(session_id, bounds, None)
    }

    pub fn reattach_existing_session_with_bounds_and_tuple(
        &self,
        session_id: &str,
        bounds: Option<LogicalBounds>,
        tuple: Option<&crate::daemon::protocol::PaneAttachTuple>,
    ) -> Result<bool, NativeTerminalError> {
        validate_session_id(session_id)?;
        // A warm attach may schedule output before the next explicit bounds render. Keep
        // its stored grid and density coherent with the already-created native child.
        let geometry = self.presentation_geometry_for_session(session_id);
        let _hosts = self.hosts.lock();
        let Some(handle) = self.session(session_id) else {
            return Ok(false);
        };
        let mut session = handle.lock();
        if !session_is_registered(&self.sessions, session_id, &handle) {
            return Ok(false);
        }
        if tuple.is_none() && session.active_attach_tuple.is_some() {
            return Err(NativeTerminalError::SessionDetached(session_id.to_string()));
        }
        let stream_is_live = session
            .stream_task
            .as_ref()
            .is_some_and(|task| !task.is_finished());
        let pump_is_live = session
            .pump_task
            .as_ref()
            .is_some_and(|task| !task.is_finished());
        if !stream_is_live || !pump_is_live || session.output_stream_ended {
            return Ok(false);
        }
        if tuple.is_some_and(|tuple| {
            tuple.backend_session_id != session_id
                || session
                    .incarnation
                    .as_ref()
                    .is_some_and(|incarnation| tuple.incarnation.as_ref() != Some(incarnation))
        }) {
            return Err(NativeTerminalError::SessionDetached(session_id.to_string()));
        }

        if let Some(tuple) = tuple {
            if let Some(active) = &session.active_attach_tuple {
                if !pane_liveness_registration_matches(active, tuple) {
                    // The older attempt cannot install itself over the live
                    // binding; the rejection is settled at the real fence.
                    #[cfg(feature = "local-split-qa")]
                    emit_stale_registration_rejected_qa(session_id, Some(active), tuple);
                    return Err(NativeTerminalError::SessionDetached(session_id.to_string()));
                }
            } else if session.attempt_generation > tuple.attempt_generation {
                #[cfg(feature = "local-split-qa")]
                emit_stale_registration_rejected_qa(session_id, None, tuple);
                return Err(NativeTerminalError::SessionDetached(session_id.to_string()));
            }
            // A paired binding carries its target machine's epoch, which is never this daemon's
            // served epoch, so an equality test alone would drop every paired pane out of the
            // warm reattach fast path and re-attach the daemon on each visibility toggle. The
            // binding already installed is proof enough: it is the same tuple, so the grid it
            // describes is the grid this session already holds.
            if tuple.daemon_epoch != session.daemon_epoch.to_string()
                && session.active_attach_tuple.as_ref() != Some(tuple)
            {
                return Ok(false);
            }
            if session.active_attach_tuple.as_ref() != Some(tuple) {
                session.snapshot_slot.set_attached(false);
                session.render_coordinator.consume_render();
            }
            session.attempt_generation = tuple.attempt_generation;
            session.incarnation = tuple.incarnation.clone();
            session.active_attach_tuple = Some(tuple.clone());
        }

        session.surface_attached = true;
        session.hidden_seq = None;
        session.hidden_since = None;
        session.snapshot_slot.set_attached(true);
        let resized_dimensions = if let Some(bounds) = bounds {
            let layout = match geometry.resolve(bounds).and_then(|bounds| {
                let metrics = font_manager::derived_cell_metrics_for_scale(bounds.scale_factor);
                NativeTerminalBoundsRequest {
                    session_id: session_id.to_string(),
                    bounds,
                }
                .layout(metrics)
                .map(|layout| (bounds, metrics, layout))
            }) {
                Ok(layout) => Some(layout),
                Err(error) => {
                    tracing::warn!(
                        session_id,
                        ?error,
                        "bounds layout failed during reattach; keeping existing dimensions"
                    );
                    None
                }
            };
            if let Some((bounds, metrics, layout)) = layout {
                let prior_scrollbar = session.terminal.scrollbar().ok();
                let is_at_bottom = prior_scrollbar.is_none_or(|sb| {
                    let max_offset = sb.total.saturating_sub(sb.len);
                    max_offset == 0
                        || sb.offset >= max_offset.saturating_sub(BOTTOM_LOCK_TOLERANCE_ROWS)
                });
                let prior_scroll_ratio = if is_at_bottom {
                    None
                } else {
                    prior_scrollbar.and_then(|sb| {
                        let max_offset = sb.total.saturating_sub(sb.len);
                        if max_offset > 0 {
                            Some(sb.offset as f64 / max_offset as f64)
                        } else {
                            None
                        }
                    })
                };

                if session.terminal.dimensions()? != (layout.cols, layout.rows) {
                    session.terminal.resize(
                        layout.cols,
                        layout.rows,
                        metrics.width_px,
                        metrics.height_px,
                    )?;
                    session.pty_resized_at = Some(std::time::Instant::now());

                    if let Some(ratio) = prior_scroll_ratio {
                        if let Ok(new_sb) = session.terminal.scrollbar() {
                            let new_max_offset = new_sb.total.saturating_sub(new_sb.len);
                            if new_max_offset > 0 {
                                let target_offset =
                                    (ratio * new_max_offset as f64).round() as usize;
                                let _ = session.terminal.scroll_viewport(
                                    crate::native_terminal::ScrollViewport::Row(target_offset),
                                );
                            }
                        }
                    } else {
                        let _ = session
                            .terminal
                            .scroll_viewport(crate::native_terminal::ScrollViewport::Bottom);
                    }
                } else if is_at_bottom {
                    let _ = session
                        .terminal
                        .scroll_viewport(crate::native_terminal::ScrollViewport::Bottom);
                }
                session.layout = Some(layout);
                session.logical_bounds = Some(bounds);
                session.cell_metrics = Some(metrics);
                Some((layout.cols, layout.rows))
            } else {
                None
            }
        } else {
            None
        };
        session.publish_frame();
        session.render_coordinator.consume_render();
        drop(session);
        if let Some((cols, rows)) = resized_dimensions {
            self.notify_pty_resize(session_id, cols, rows);
        }
        // `reattach-marker`: a legitimate reattach reinstalled the surface and
        // stream for the SAME backend; only a tuple-bearing reattach settles it,
        // so a plain bounds update never occupies the runner's receipt index.
        #[cfg(feature = "local-split-qa")]
        if let Some(reattached_tuple) = tuple {
            if let Some(channel) = crate::ipc::qa_barrier::active_channel() {
                emit_reattach_marker_qa(
                    &channel,
                    session_id,
                    reattached_tuple,
                    resized_dimensions.is_some(),
                );
            }
        }
        Ok(true)
    }

    pub fn attach_daemon_attachment<R: Runtime>(
        &self,
        session_id: &str,
        attachment: DaemonAttachment,
        app: Option<tauri::AppHandle<R>>,
    ) -> Result<(), NativeTerminalError> {
        self.attach_daemon_attachment_with_client(session_id, attachment, app, None)
    }

    pub fn attach_daemon_attachment_with_client<R: Runtime>(
        &self,
        session_id: &str,
        attachment: DaemonAttachment,
        app: Option<tauri::AppHandle<R>>,
        daemon_client: Option<Arc<crate::daemon::DaemonClient>>,
    ) -> Result<(), NativeTerminalError> {
        self.attach_daemon_attachment_with_client_and_token(
            session_id,
            attachment,
            app,
            daemon_client,
            None,
        )
    }

    /// `token` is the ownership proof minted by [`Self::begin_replay_request`]. When present, the
    /// attach refuses to install its stream unless the token still owns the session, so a replay
    /// fetched against a cursor that a newer attach has already superseded is dropped instead of
    /// being applied on top of the newer state.
    pub fn attach_daemon_attachment_with_client_and_token<R: Runtime>(
        &self,
        session_id: &str,
        attachment: DaemonAttachment,
        app: Option<tauri::AppHandle<R>>,
        daemon_client: Option<Arc<crate::daemon::DaemonClient>>,
        token: Option<ReplayRequestToken>,
    ) -> Result<(), NativeTerminalError> {
        validate_session_id(session_id)?;

        let is_remote = attachment.remote_generation.is_some();
        let initial_generation = attachment.remote_generation;
        let initial_dims = (80, 24);

        let existing_handle = self.session(session_id);
        let created_handle: SessionHandle;
        let (
            update_sender,
            render_coordinator,
            events,
            slot,
            pump_generation,
            absorbs_replay_burst,
            redraw_dims,
            mut detached,
            hibernate_notify,
        ) = {
            if token.is_some() && existing_handle.is_none() {
                attachment.stream_task.abort();
                return Err(NativeTerminalError::SessionDetached(session_id.to_string()));
            }
            let existing = existing_handle.as_ref().map(|handle| handle.lock());
            if existing_handle
                .as_ref()
                .is_some_and(|handle| !session_is_registered(&self.sessions, session_id, handle))
            {
                attachment.stream_task.abort();
                return Err(NativeTerminalError::SessionDetached(session_id.to_string()));
            }
            // The ownership check lives INSIDE the session's mutation lock. Checking it under a separate
            // lock first would leave a window where a newer attach takes ownership between the
            // check and the mutation, which is the very race the token exists to close. A missing
            // session is a rejection too: the pane was closed, and recreating it here would
            // resurrect a session the user already dismissed.
            if let (Some(token), Some(session)) = (token.as_ref(), existing.as_ref()) {
                if !session.owns_replay_request(token) {
                    attachment.stream_task.abort();
                    return Err(NativeTerminalError::SessionDetached(session_id.to_string()));
                }
                if let Some(token_gen) = token.attempt_generation {
                    if session.attempt_generation > token_gen
                        || (session.attempt_generation == token_gen
                            && token.attach_tuple.is_none()
                            && token.generation != session.pump_generation)
                    {
                        attachment.stream_task.abort();
                        return Err(NativeTerminalError::SessionDetached(session_id.to_string()));
                    }
                }
                if let Some(ref token_tuple) = token.attach_tuple {
                    if let Some(ref active_tuple) = session.active_attach_tuple {
                        if active_tuple.attempt_generation > token_tuple.attempt_generation
                            || (active_tuple.attempt_generation == token_tuple.attempt_generation
                                && !pane_liveness_tuple_matches(active_tuple, token_tuple))
                        {
                            attachment.stream_task.abort();
                            return Err(NativeTerminalError::SessionDetached(
                                session_id.to_string(),
                            ));
                        }
                    } else if session.attempt_generation > token_tuple.attempt_generation {
                        attachment.stream_task.abort();
                        return Err(NativeTerminalError::SessionDetached(session_id.to_string()));
                    }
                }
            }
            if token.is_none()
                && existing
                    .as_ref()
                    .is_some_and(|session| session.active_attach_tuple.is_some())
            {
                attachment.stream_task.abort();
                return Err(NativeTerminalError::SessionDetached(session_id.to_string()));
            }
            // Replay rebuilds a grid from raw history, which cannot reproduce the last frame of a
            // full-screen or inline TUI. The PTY is usually already at the pane size, so nothing
            // sends SIGWINCH; ask the program to repaint once the grid has been rebuilt.
            self.hibernated_sessions.lock().remove(session_id);
            reset_replay_settled_in(&self.replay_settlement, session_id);
            let mut redraw_dims = None;
            let mut session = if let Some(mut session) = existing {
                let is_fresh_startup = self.consume_pending_startup(session_id);
                if let Some(ref token) = token {
                    if let Some(ref tuple) = token.attach_tuple {
                        session.attempt_generation = tuple.attempt_generation;
                        session.incarnation = tuple.incarnation.clone();
                        session.active_attach_tuple = Some(tuple.clone());
                    } else if let Some(gen) = token.attempt_generation {
                        session.attempt_generation = gen;
                    }
                }
                // A backgrounded session kept streaming without a surface; this attach gives it
                // one again and re-enables geometry updates.
                session.surface_attached = true;
                session.hidden_seq = None;
                session.hidden_since = None;
                session.snapshot_slot.set_attached(true);
                session.output_stream_ended = false;
                if let Some(task) = session.stream_task.take() {
                    task.abort();
                }
                if let Some(task) = session.pump_task.take() {
                    task.abort();
                }
                if let Some(task) = session.pty_write_task.take() {
                    task.abort();
                }
                if is_remote {
                    session.is_remote = true;
                    if initial_generation.is_some() {
                        session.remote_generation = initial_generation;
                        session.terminal.set_remote_generation(initial_generation);
                    }
                }
                if attachment.history_segments.is_empty() {
                    if let (Some(cols), Some(rows)) = (attachment.pty_cols, attachment.pty_rows) {
                        if session.terminal.dimensions()? != (cols, rows) {
                            let metrics = session
                                .cell_metrics
                                .unwrap_or_else(font_manager::derived_cell_metrics);
                            session.terminal.resize(
                                cols,
                                rows,
                                metrics.width_px,
                                metrics.height_px,
                            )?;
                        }
                    }
                }
                let was_bracketed = session.bracketed_paste_seen
                    || session.terminal.bracketed_paste_enabled().unwrap_or(false);
                // Aborting the old pump above is not enough: it may already be inside a message,
                // holding no lock but about to write a sequence from the previous stream. Bumping
                // the generation under this same lock fences those late writes out.
                session.pump_generation = session.pump_generation.wrapping_add(1);
                let epoch_changed = session.daemon_epoch != attachment.epoch;
                // A handover keeps the PTY and its sequence space under a new epoch; only a new
                // PTY lifetime invalidates the resident grid and its cursor.
                let lifetime_changed = epoch_changed
                    && !token
                        .as_ref()
                        .is_some_and(ReplayRequestToken::continues_pty_lifetime);
                session.daemon_epoch = attachment.epoch;
                let verdict = if is_fresh_startup || lifetime_changed {
                    ReplayVerdict::Rebuild
                } else {
                    classify_replay(
                        session.last_sequence,
                        attachment.start_sequence,
                        attachment.end_sequence,
                        Some(attachment.gap.is_none()),
                    )
                };
                let was_at_bottom = session.terminal.scrollbar().ok().is_none_or(|sb| {
                    let max_offset = sb.total.saturating_sub(sb.len);
                    max_offset == 0
                        || sb.offset >= max_offset.saturating_sub(BOTTOM_LOCK_TOLERANCE_ROWS)
                });
                let host_answers_vt_queries = attachment.vt_query_ownership
                    == crate::daemon::protocol::VtQueryOwnership::Host;
                let suppress_history_pty_writes = !is_fresh_startup
                    || attachment.vt_query_ownership
                        != crate::daemon::protocol::VtQueryOwnership::Client;
                session.host_answers_vt_queries = host_answers_vt_queries;
                if suppress_history_pty_writes {
                    // Display reconstruction or daemon-answered history: suppress and discard
                    // buffered writes so scrollback queries are not re-emitted.
                    session.terminal.discard_buffered_pty_writes();
                    session.terminal.set_pty_writes_suppressed(true);
                    if verdict == ReplayVerdict::Rebuild {
                        if attachment.gap.is_some()
                            && !lifetime_changed
                            && session.last_sequence.is_some()
                        {
                            // A missing tail does not invalidate the same PTY's resident history.
                            // Push the pre-gap active viewport and resync marker into scrollback
                            // before replaying across the gap so post-gap screen seeds (`\x1b[H`)
                            // or ConPTY/TUI clears (`\x1b[2J\x1b[1;1H`) cannot overwrite pre-gap
                            // active-screen rows.
                            let first_segment_dims = attachment
                                .history_segments
                                .first()
                                .and_then(|segment| segment.cols.zip(segment.rows));
                            let cell_metrics = session.cell_metrics;
                            prepare_terminal_for_resync_replay(
                                &mut session.terminal,
                                Some(
                                    "\x1b[33m[Ferryx: output stream resynced - output below may repeat lines above]\x1b[0m",
                                ),
                                first_segment_dims,
                                cell_metrics,
                            )?;
                        } else {
                            session.terminal.reset();
                        }
                    }
                    if verdict != ReplayVerdict::NoOp {
                        feed_attachment_history(
                            &mut session.terminal,
                            &attachment.history,
                            &attachment.history_segments,
                        )?;
                    }
                    session
                        .terminal
                        .set_pty_writes_suppressed(host_answers_vt_queries);
                    session.terminal.discard_buffered_pty_writes();
                } else {
                    // Fresh startup against a daemon that did not answer history queries:
                    // keep startup PTY writes buffered until the writer attaches.
                    session.terminal.set_pty_writes_suppressed(false);
                    feed_attachment_history(
                        &mut session.terminal,
                        &attachment.history,
                        &attachment.history_segments,
                    )?;
                }
                if was_bracketed && !session.terminal.bracketed_paste_enabled().unwrap_or(false) {
                    let _ = session.terminal.feed_str("\x1b[?2004h");
                    session.bracketed_paste_seen = true;
                }
                if let Some(layout) = session.layout {
                    if session.terminal.dimensions()? != (layout.cols, layout.rows) {
                        let metrics = session
                            .cell_metrics
                            .unwrap_or_else(font_manager::derived_cell_metrics);
                        session.terminal.resize(
                            layout.cols,
                            layout.rows,
                            metrics.width_px,
                            metrics.height_px,
                        )?;
                    }
                }
                if was_at_bottom || verdict == ReplayVerdict::Rebuild {
                    let _ = session
                        .terminal
                        .scroll_viewport(crate::native_terminal::ScrollViewport::Bottom);
                }
                if !is_fresh_startup && verdict == ReplayVerdict::Rebuild {
                    redraw_dims = Some(session.terminal.dimensions()?);
                }
                // Sequences only order within one epoch, and a stale snapshot may end below what
                // the grid already applied; neither may rewind the replay cursor. A new epoch
                // discards the old cursor outright, including when it carries no end of its own:
                // keeping a number from a retired counter would fence out the new epoch's output.
                session.last_sequence = if lifetime_changed {
                    attachment.end_sequence
                } else {
                    match (session.last_sequence, attachment.end_sequence) {
                        (Some(applied), Some(offered)) => Some(applied.max(offered)),
                        (applied, None) => applied,
                        (None, offered) => offered,
                    }
                };
                // The re-fed history is the session's whole visible state. Cancelling the
                // scheduled render without republishing would leave the slot holding the
                // pre-attach frame, so the first paint after attach shows stale content.
                session.publish_frame();
                session.render_coordinator.consume_render();
                session
            } else {
                let is_fresh_startup = self.consume_pending_startup(session_id);
                let initial_cols = attachment.pty_cols.unwrap_or(initial_dims.0);
                let initial_rows = attachment.pty_rows.unwrap_or(initial_dims.1);
                let mut terminal = NativeTerminal::new(initial_cols, initial_rows)?;
                let prefs = cached_terminal_preferences();
                if let Err(error) = terminal.apply_theme_preferences(&prefs.theme) {
                    tracing::warn!(
                        ?error,
                        "ghostty theme injection failed; using built-in palette"
                    );
                }
                let _ = terminal.set_scrollback_limit_lines(Some(prefs.scrollback));
                terminal.set_remote_generation(initial_generation);
                let host_answers_vt_queries = attachment.vt_query_ownership
                    == crate::daemon::protocol::VtQueryOwnership::Host;
                let suppress_history_pty_writes = !is_fresh_startup
                    || attachment.vt_query_ownership
                        != crate::daemon::protocol::VtQueryOwnership::Client;
                if suppress_history_pty_writes {
                    // Display reconstruction or daemon-answered history: suppress PTY writes.
                    terminal.set_pty_writes_suppressed(true);
                    feed_attachment_history(
                        &mut terminal,
                        &attachment.history,
                        &attachment.history_segments,
                    )?;
                    terminal.discard_buffered_pty_writes();
                    terminal.set_pty_writes_suppressed(host_answers_vt_queries);
                } else {
                    feed_attachment_history(
                        &mut terminal,
                        &attachment.history,
                        &attachment.history_segments,
                    )?;
                }
                if let (Some(cols), Some(rows)) = (attachment.pty_cols, attachment.pty_rows) {
                    if terminal.dimensions()? != (cols, rows) {
                        let metrics = font_manager::derived_cell_metrics();
                        terminal.resize(cols, rows, metrics.width_px, metrics.height_px)?;
                    }
                }
                let _ = terminal.scroll_viewport(crate::native_terminal::ScrollViewport::Bottom);
                if !is_fresh_startup {
                    redraw_dims = Some(terminal.dimensions()?);
                }
                let bracketed_paste_seen = terminal.bracketed_paste_enabled().unwrap_or(false);
                // A fresh session created by an attach owns a surface by definition.
                let (update_sender, _) = tokio::sync::watch::channel(());
                let render_coordinator = Arc::new(RenderScheduleCoordinator::new());
                let initial_pump_gen = token.as_ref().map(|token| token.generation).unwrap_or(0);
                let (tuple, attempt_gen, incarnation) = match &token {
                    Some(t) => (
                        t.attach_tuple.clone(),
                        t.attempt_generation.unwrap_or(0),
                        t.attach_tuple
                            .as_ref()
                            .and_then(|at| at.incarnation.clone()),
                    ),
                    None => (None, 0, None),
                };
                created_handle = Arc::new(Mutex::new(NativeTerminalSession {
                    terminal,
                    focused: false,
                    preedit: None,
                    layout: None,
                    logical_bounds: None,
                    cell_metrics: None,
                    stream_task: None,
                    pump_task: None,
                    pty_write_task: None,
                    is_remote,
                    remote_generation: initial_generation,
                    last_sequence: attachment.end_sequence,
                    daemon_epoch: attachment.epoch,
                    pump_generation: initial_pump_gen,
                    active_attach_tuple: tuple,
                    attempt_generation: attempt_gen,
                    incarnation,
                    update_sender: update_sender.clone(),
                    detach_sender: tokio::sync::watch::channel(()).0,
                    render_coordinator: Arc::clone(&render_coordinator),
                    last_agent_activity: None,
                    last_provider_session: None,
                    last_agent_identity: None,
                    screen_agent: None,
                    last_scrollbar: None,
                    scrollbar_overlay: ScrollbarOverlayState::default(),
                    attention_frame: false,
                    agent_reports_own_state: false,
                    surface_attached: true,
                    bracketed_paste_seen,
                    output_stream_ended: false,
                    snapshot_slot: Arc::new(SnapshotSlot::new()),
                    pty_resized_at: None,
                    host_answers_vt_queries,
                    hidden_seq: None,
                    hidden_since: None,
                    hibernate_notify: Arc::new(tokio::sync::Notify::new()),
                }));
                let session = created_handle.lock();
                match self.sessions.lock().entry(session_id.to_string()) {
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        entry.insert(Arc::clone(&created_handle));
                    }
                    // A concurrent attach created the session while this one built its grid
                    // outside the map lock; that attach owns it.
                    std::collections::hash_map::Entry::Occupied(_) => {
                        attachment.stream_task.abort();
                        return Err(NativeTerminalError::SessionDetached(session_id.to_string()));
                    }
                }
                session
            };
            let update_sender = session.update_sender.clone();
            let render_coordinator = Arc::clone(&session.render_coordinator);
            let events = take_native_terminal_events(&mut session, session_id);
            // Captured from the SAME transaction that mutated the session. Re-reading these under
            // a fresh lock would sample state a newer attach may already own, so the pump would
            // run with a generation that never fences it.
            let slot = Arc::clone(&session.snapshot_slot);
            let pump_generation = session.pump_generation;
            let absorbs_replay_burst = session.is_remote;
            let detached = session.detach_sender.subscribe();
            let hibernate_notify = Arc::clone(&session.hibernate_notify);
            (
                update_sender,
                render_coordinator,
                events,
                slot,
                pump_generation,
                absorbs_replay_burst,
                redraw_dims,
                detached,
                hibernate_notify,
            )
        };

        for event in events {
            emit_native_terminal_event(app.as_ref(), &self.event_sink, event);
        }
        if let Some((cols, rows)) = redraw_dims {
            self.notify_pty_redraw(session_id, cols, rows);
        }

        let stream_task = attachment.stream_task;
        let mut messages = attachment.messages;
        let sessions = Arc::clone(&self.sessions);
        let hosts = Arc::clone(&self.hosts);
        let event_sink = Arc::clone(&self.event_sink);
        let hibernated_sessions = Arc::clone(&self.hibernated_sessions);
        let replay_settlement = Arc::clone(&self.replay_settlement);
        let hibernation_locks = Arc::clone(&self.hibernation_locks);
        let daemon_supports_session_bell_events =
            Arc::clone(&self.daemon_supports_session_bell_events);
        let dom_overlay_owns_input = Arc::clone(&self.dom_overlay_owns_input);
        let hidden_hibernate_delay = self.hidden_hibernate_delay;
        let hidden_warm_cap = self.hidden_warm_cap;
        let session_id_owned = session_id.to_string();
        let app_handle = app.clone();
        let gpu_worker = Arc::clone(&self.gpu_worker);
        let attachment_slot = Arc::clone(&slot);
        {
            // Weak references: the slot lives inside the session, so a strong one would cycle.
            let sessions = Arc::downgrade(&sessions);
            let owner_slot = Arc::downgrade(&slot);
            let session_id = session_id_owned.clone();
            // Runs on the main thread under the hosts lock, so it never waits: a busy session map
            // or session reports `false` and the render schedules a follow-up instead.
            slot.set_frame_builder(Arc::new(move || {
                let (Some(sessions), Some(slot)) = (sessions.upgrade(), owner_slot.upgrade())
                else {
                    return true;
                };
                let Some(handle) = sessions.try_lock().map(|map| map.get(&session_id).cloned())
                else {
                    return false;
                };
                let Some(handle) = handle else {
                    return true;
                };
                let Some(session) = handle.try_lock() else {
                    return false;
                };
                if session.pump_generation != pump_generation
                    || !Arc::ptr_eq(&session.snapshot_slot, &slot)
                {
                    return true;
                }
                match sessions.try_lock() {
                    Some(map)
                        if map
                            .get(&session_id)
                            .is_some_and(|current| Arc::ptr_eq(current, &handle)) => {}
                    Some(_) => return true,
                    None => return false,
                }
                session.publish_frame();
                true
            }));
        }
        let remote_gen_notify = Arc::new(tokio::sync::Notify::new());
        let remote_gen_notify_pump = Arc::clone(&remote_gen_notify);
        // Shared by this attach's pump and writer, so a synthetic disconnect from the writer is
        // followed by the pump's next real status; a reattach starts a fresh one.
        let remote_status = Arc::new(Mutex::new(
            crate::terminal::remote_status_key::RemoteStatusDedup::default(),
        ));
        let remote_status_pump = Arc::clone(&remote_status);
        let pump_task = tokio::spawn(async move {
            let schedule_render = || {
                // A detached slot has no surface to present: the render would hop to the main
                // thread only to find nothing to consume. The slot stays stale, and the reattach
                // publishes and renders the current grid.
                if !slot.is_attached() {
                    return;
                }
                if render_coordinator.schedule_render() {
                    if let Some(window) = app_handle
                        .as_ref()
                        .and_then(|app| window_for_session(app, &session_id_owned))
                    {
                        dispatch_scheduled_render(
                            window,
                            Arc::clone(&hosts),
                            Arc::clone(&slot),
                            session_id_owned.clone(),
                            Arc::clone(&render_coordinator),
                            Arc::clone(&gpu_worker),
                        );
                    } else {
                        render_coordinator.consume_render();
                    }
                }
            };
            let lock_to_bottom = || {
                lock_replay_to_bottom(&sessions, &session_id_owned, (pump_generation, &slot));
            };
            let mut replay_absorb = absorbs_replay_burst.then(|| {
                let now = tokio::time::Instant::now();
                (now, now, REPLAY_ABSORB_MAX, true)
            });
            let mut initial_replay_settled = !absorbs_replay_burst;
            // Only this task feeds the terminal once it runs, so idle ticks skip the session lock
            // unless a handled message may have changed it.
            let mut deadline = None;
            let mut animation_deadline = None;
            let mut refresh_deadline = true;
            // Idle scrollback compression. Output restarts its idle delay; steps run only from
            // the idle-timeout branch below, under the session lock, never while a replay or
            // redraw burst is being absorbed.
            let mut compression = CompressionScheduler::default();
            // Hidden-pane release (Tier-1) and hibernation (Tier-2): armed by a detach that left
            // the session without a surface. Tier-1 fires after HIDDEN_PANE_RELEASE_DELAY; Tier-2
            // fires after `hidden_hibernate_delay` (or earlier via `hibernate_notify` on warm-cap
            // LRU overflow) when all eligibility guards hold.
            let mut detach_watch_open = true;
            let mut hidden_release_at: Option<tokio::time::Instant> = None;
            let mut hidden_hibernate_at: Option<tokio::time::Instant> = None;
            let mut hidden_released = false;
            let mut hibernated_event: Option<NativeTerminalHibernatedPayload> = None;
            // A non-output message drained while batching output is handled on the next turn.
            let mut carried: Option<DaemonStreamMessage<'static>> = None;
            loop {
                if refresh_deadline {
                    (deadline, animation_deadline) =
                        read_session(&sessions, &session_id_owned, |session| {
                            let animation = animation_pump_deadline(
                                session.surface_attached,
                                session.snapshot_slot.render_suspended(),
                                session.terminal.animation_deadline(),
                            );
                            if animation.is_none() {
                                session.terminal.forget_animation_deadline();
                            }
                            (session.terminal.synchronized_output_deadline(), animation)
                        })
                        .unwrap_or((None, None));
                }
                refresh_deadline = true;
                let received = if let Some(msg) = carried.take() {
                    Ok(Some(msg))
                } else {
                    tokio::select! {
                    biased;
                    _ = async {
                        match deadline {
                            Some(deadline) => tokio::time::sleep_until(deadline).await,
                            None => std::future::pending::<()>().await,
                        }
                    } => {
                        with_session_owned_by(&sessions, &session_id_owned, (pump_generation, &slot), |session| {
                            if let Err(error) = session.terminal.expire_synchronized_output(tokio::time::Instant::now()) {
                                tracing::warn!(session_id = %session_id_owned, %error, "Failed to end synchronized output");
                            }
                            session.publish_frame();
                        });
                        update_sender.send_replace(());
                        schedule_render();
                        continue;
                    }
                    _ = async {
                        match animation_deadline {
                            Some(deadline) => tokio::time::sleep_until(deadline).await,
                            None => std::future::pending::<()>().await,
                        }
                    } => {
                        // The next Kitty animation frame is due: prepare a frame, which ticks the
                        // animation and arms the following deadline.
                        let redraw = with_session_owned_by(&sessions, &session_id_owned, (pump_generation, &slot), |session| {
                            let now = tokio::time::Instant::now();
                            let visible = kitty_animation_active(
                                session.surface_attached,
                                session.snapshot_slot.render_suspended(),
                            );
                            if visible {
                                session.publish_frame();
                            }
                            // A frame that ticked re-armed a later deadline. One that could not
                            // (no layout yet, or the pane went away) must not fire again at once.
                            session.terminal.clear_due_animation_deadline(now);
                            visible
                        })
                        .unwrap_or(false);
                        if redraw {
                            update_sender.send_replace(());
                            schedule_render();
                        }
                        continue;
                    }
                    _ = slot.history_read() => {
                        // A search, select-all or copy read scrollback and restored compressed
                        // pages; restart the idle delay the way output does.
                        refresh_deadline = false;
                        compression.mark_activity(std::time::Instant::now());
                        continue;
                    }
                    changed = detached.changed(), if detach_watch_open => {
                        if changed.is_err() {
                            detach_watch_open = false;
                            continue;
                        }
                        let (hidden, hidden_since) = with_session_owned_by(
                            &sessions,
                            &session_id_owned,
                            (pump_generation, &slot),
                            |session| (!session.surface_attached, session.hidden_since),
                        )
                        .unwrap_or((false, None));
                        hidden_released = false;
                        let now = tokio::time::Instant::now();
                        hidden_release_at = hidden.then(|| now + HIDDEN_PANE_RELEASE_DELAY);
                        hidden_hibernate_at = if hidden {
                            hidden_hibernate_delay.map(|delay| hidden_since.unwrap_or(now) + delay)
                        } else {
                            None
                        };
                        continue;
                    }
                    _ = async {
                        match hidden_release_at {
                            Some(at) => tokio::time::sleep_until(at).await,
                            None => std::future::pending::<()>().await,
                        }
                    } => {
                        hidden_release_at = None;
                        hidden_released = with_session_owned_by(&sessions, &session_id_owned, (pump_generation, &slot), |session| {
                            if session.surface_attached {
                                return false;
                            }
                            session.terminal.release_render_caches();
                            true
                        })
                        .unwrap_or(false);
                        if hidden_released {
                            compression.arm_now(std::time::Instant::now());
                        }
                        continue;
                    }
                    _ = async {
                        match hidden_hibernate_at {
                            Some(at) => tokio::time::sleep_until(at).await,
                            None => std::future::pending::<()>().await,
                        }
                    } => {
                        hidden_hibernate_at = None;
                        if let Some(payload) = try_hibernate_session(
                            &hosts,
                            &sessions,
                            &hibernated_sessions,
                            &replay_settlement,
                            &hibernation_locks,
                            &daemon_supports_session_bell_events,
                            &dom_overlay_owns_input,
                            hidden_hibernate_delay,
                            hidden_warm_cap,
                            &session_id_owned,
                            (pump_generation, &slot),
                        ) {
                            hibernated_event = Some(payload);
                            break;
                        }
                        continue;
                    }
                    _ = hibernate_notify.notified() => {
                        if let Some(payload) = try_hibernate_session(
                            &hosts,
                            &sessions,
                            &hibernated_sessions,
                            &replay_settlement,
                            &hibernation_locks,
                            &daemon_supports_session_bell_events,
                            &dom_overlay_owns_input,
                            hidden_hibernate_delay,
                            hidden_warm_cap,
                            &session_id_owned,
                            (pump_generation, &slot),
                        ) {
                            hibernated_event = Some(payload);
                            break;
                        }
                        continue;
                    }
                    _ = slot.animation_woken() => {
                        // A visible pane with no armed deadline (it was just uncovered) may hold
                        // a paused animation: prepare one frame so its tick re-arms the deadline.
                        // Output that arrived while it was occluded left the ready frame stale;
                        // the uncovered pane must show the current grid.
                        let redraw = with_session_owned_by(&sessions, &session_id_owned, (pump_generation, &slot), |session| {
                            let visible = kitty_animation_active(
                                session.surface_attached,
                                session.snapshot_slot.render_suspended(),
                            );
                            let stale = visible && session.snapshot_slot.is_stale();
                            let resume = visible && session.terminal.animation_deadline().is_none();
                            if stale || resume {
                                session.publish_frame();
                            }
                            stale || (resume && session.terminal.animation_deadline().is_some())
                        })
                        .unwrap_or(false);
                        if redraw {
                            update_sender.send_replace(());
                            schedule_render();
                        }
                        continue;
                    }
                    result = async {
                        let now_tokio = tokio::time::Instant::now();
                        let now = std::time::Instant::now();
                        let absorb_ends_in = replay_absorb.map(|(started_at, last_output_at, max, _)| {
                            replay_absorb_remaining(
                                now_tokio.saturating_duration_since(started_at),
                                now_tokio.saturating_duration_since(last_output_at),
                                max,
                            )
                        });
                        let compression_due = if replay_absorb.is_some() {
                            None
                        } else {
                            compression.next_wakeup(now)
                        };
                        let wakeup = pump_idle_wakeup(absorb_ends_in, compression_due);
                        #[cfg(test)]
                        if let Some(wakeup) = wakeup {
                            slot.note_idle_wakeup(wakeup);
                        }
                        match wakeup {
                            Some(idle) => tokio::time::timeout(idle, messages.recv()).await,
                            None => Ok(messages.recv().await),
                        }
                    } => result,
                    }
                };
                let msg = match received {
                    Ok(Some(msg)) => msg,
                    Ok(None) => {
                        let owned_stream_ended = with_session_owned_by(&sessions, &session_id_owned, (pump_generation, &slot), |session| {
                            if let Err(error) = session.terminal.finish_synchronized_output() {
                                tracing::warn!(session_id = %session_id_owned, %error, "Failed to finish terminal output");
                            }
                            session.output_stream_ended = true;
                            session.publish_frame();
                        })
                        .is_some();
                        if owned_stream_ended {
                            if !initial_replay_settled {
                                mark_replay_settled_in(&replay_settlement, &session_id_owned);
                            }
                            if let Some(app) = app_handle.as_ref() {
                                if let Err(error) = emit_to_session_owner(
                                    app,
                                    &session_id_owned,
                                    "native_terminal_stream_ended",
                                    NativeTerminalStreamEndedPayload {
                                        session_id: session_id_owned.clone(),
                                        cause: NativeTerminalStreamEndCause::DaemonDisconnected,
                                    },
                                ) {
                                    tracing::warn!(session_id = %session_id_owned, %error, "Failed to notify terminal stream disconnect");
                                }
                            }
                        }
                        update_sender.send_replace(());
                        schedule_render();
                        break;
                    }
                    Err(_) => {
                        refresh_deadline = false;
                        if let Some((started_at, last_output_at, max, locks_bottom)) = replay_absorb
                        {
                            let now = tokio::time::Instant::now();
                            if !replay_absorb_continues(
                                now.saturating_duration_since(started_at),
                                now.saturating_duration_since(last_output_at),
                                max,
                            ) {
                                replay_absorb = None;
                                // A post-resize redraw keeps the viewport where the VT left it;
                                // only the attach replay must land on the bottom.
                                if locks_bottom {
                                    lock_to_bottom();
                                    if !initial_replay_settled
                                        && with_session_owned_by(
                                            &sessions,
                                            &session_id_owned,
                                            (pump_generation, &slot),
                                            |_| (),
                                        )
                                        .is_some()
                                    {
                                        initial_replay_settled = true;
                                        mark_replay_settled_in(
                                            &replay_settlement,
                                            &session_id_owned,
                                        );
                                    }
                                }
                                schedule_render();
                            }
                        }
                        let now = std::time::Instant::now();
                        if replay_absorb.is_none() && compression.is_due(now) {
                            let enabled = cached_terminal_preferences().scrollback_compression;
                            match with_session_owned_by(
                                &sessions,
                                &session_id_owned,
                                (pump_generation, &slot),
                                |sess| {
                                    let step =
                                        compression.run_due_step(now, enabled, &mut sess.terminal);
                                    if matches!(step, Ok(Some(CompressionStep::Complete))) {
                                        trace_compressed_memory(&session_id_owned, &sess.terminal);
                                        if hidden_released && !sess.surface_attached {
                                            sess.terminal.release_render_caches();
                                        }
                                    }
                                    step
                                },
                            ) {
                                Some(Ok(_)) => {}
                                Some(Err(error)) => {
                                    tracing::warn!(session_id = %session_id_owned, %error, "Scrollback compression step failed");
                                }
                                None => compression.disarm(),
                            }
                        }
                        continue;
                    }
                };
                match msg {
                    DaemonStreamMessage::Output { sequence, data, .. } => {
                        let (batch, next) = drain_output_batch(sequence, data, &mut messages);
                        carried = next;
                        let mut resized_at = None;
                        let mut consumed_sequence = None;
                        let (session_exists, events) = with_session_owned_by(
                            &sessions,
                            &session_id_owned,
                            (pump_generation, &slot),
                            |sess| {
                                consumed_sequence =
                                    feed_output_batch(sess, &session_id_owned, &batch);
                                if consumed_sequence.is_none() {
                                    return (false, Vec::new());
                                }
                                resized_at = sess.pty_resized_at.take();
                                // No frame is built per output batch: the render scheduled below
                                // builds one from the grid when it actually runs, so a burst between
                                // two renders costs one snapshot (see `SnapshotSlot::build_stale_frame`).
                                sess.snapshot_slot.mark_stale();
                                (true, take_native_terminal_events(sess, &session_id_owned))
                            },
                        )
                        .unwrap_or((false, Vec::new()));

                        if session_exists {
                            note_output_activity(&mut compression, &mut hidden_released, || {
                                read_session(&sessions, &session_id_owned, |session| {
                                    session.surface_attached
                                })
                                .unwrap_or(true)
                            });
                        }
                        // The per-batch render receipt fires at output cadence; a build without
                        // the debug opt-in must not even assemble its JSON tree.
                        if let Some(entry) = session_exists
                            .then(|| {
                                vt_consumed_debug_entry(
                                    crate::ipc::debug::high_frequency_switch_debug_enabled(),
                                    &session_id_owned,
                                    consumed_sequence,
                                )
                            })
                            .flatten()
                        {
                            crate::ipc::debug::log_native_switch_debug(entry);
                        }
                        for event in events {
                            emit_native_terminal_event(app_handle.as_ref(), &event_sink, event);
                        }
                        if session_exists {
                            update_sender.send_replace(());
                        }

                        if session_exists {
                            let now_std = std::time::Instant::now();
                            let now = tokio::time::Instant::now();
                            // First output after a PTY resize is the SIGWINCH redraw; absorb it.
                            if replay_absorb.is_none()
                                && resized_at.is_some_and(|at| {
                                    now_std.duration_since(at) < RESIZE_REDRAW_ARM_WINDOW
                                })
                            {
                                replay_absorb = Some((now, now, RESIZE_REDRAW_ABSORB_MAX, false));
                            }
                            let absorbing = match replay_absorb {
                                Some((started_at, last_output_at, max, locks_bottom))
                                    if replay_absorb_continues(
                                        now.saturating_duration_since(started_at),
                                        now.saturating_duration_since(last_output_at),
                                        max,
                                    ) =>
                                {
                                    replay_absorb = Some((started_at, now, max, locks_bottom));
                                    true
                                }
                                Some((_, _, _, locks_bottom)) => {
                                    replay_absorb = None;
                                    if locks_bottom {
                                        lock_to_bottom();
                                        if !initial_replay_settled
                                            && with_session_owned_by(
                                                &sessions,
                                                &session_id_owned,
                                                (pump_generation, &slot),
                                                |_| (),
                                            )
                                            .is_some()
                                        {
                                            initial_replay_settled = true;
                                            mark_replay_settled_in(
                                                &replay_settlement,
                                                &session_id_owned,
                                            );
                                        }
                                    }
                                    false
                                }
                                None => false,
                            };
                            if !absorbing {
                                schedule_render();
                            }
                        }
                    }
                    DaemonStreamMessage::Lagged {
                        history,
                        segments,
                        start_sequence,
                        end_sequence,
                        replay_is_delta,
                        ..
                    } => {
                        let (session_exists, events) = {
                            let handle = session_handle(&sessions, &session_id_owned);
                            let mut session_guard = handle.as_ref().map(|handle| handle.lock());
                            if let Some(sess) = session_guard.as_deref_mut().filter(|sess| {
                                sess.pump_generation == pump_generation
                                    && Arc::ptr_eq(&sess.snapshot_slot, &slot)
                                    && handle.as_ref().is_some_and(|handle| {
                                        session_is_registered(&sessions, &session_id_owned, handle)
                                    })
                            }) {
                                let verdict = classify_replay(
                                    sess.last_sequence,
                                    start_sequence,
                                    end_sequence,
                                    replay_is_delta,
                                );
                                let was_at_bottom =
                                    sess.terminal.scrollbar().ok().is_none_or(|sb| {
                                        let max_offset = sb.total.saturating_sub(sb.len);
                                        max_offset == 0
                                            || sb.offset
                                                >= max_offset
                                                    .saturating_sub(BOTTOM_LOCK_TOLERANCE_ROWS)
                                    });
                                let was_bracketed = sess.bracketed_paste_seen
                                    || sess.terminal.bracketed_paste_enabled().unwrap_or(false);
                                sess.terminal.set_pty_writes_suppressed(true);
                                let parsed_segments: Vec<HistorySegment> = segments
                                    .into_iter()
                                    .map(|s| HistorySegment {
                                        cols: s.cols,
                                        rows: s.rows,
                                        bytes: s.bytes.to_vec(),
                                    })
                                    .collect();
                                if verdict == ReplayVerdict::Rebuild {
                                    // Keep the grid and scrollback: push pre-gap active-screen
                                    // rows and the resync marker into scrollback so a post-gap
                                    // screen seed (`\x1b[H`) or clear (`\x1b[2J\x1b[1;1H`) cannot
                                    // overwrite lines the user was reading.
                                    let first_segment_dims = parsed_segments
                                        .first()
                                        .and_then(|segment| segment.cols.zip(segment.rows));
                                    let cell_metrics = sess.cell_metrics;
                                    let _ = prepare_terminal_for_resync_replay(
                                        &mut sess.terminal,
                                        Some(
                                            "\x1b[33m[Ferryx: output stream resynced — output below may repeat lines above]\x1b[0m",
                                        ),
                                        first_segment_dims,
                                        cell_metrics,
                                    );
                                }
                                if verdict != ReplayVerdict::NoOp {
                                    if let Err(err) = feed_attachment_history(
                                        &mut sess.terminal,
                                        &history,
                                        &parsed_segments,
                                    ) {
                                        tracing::warn!(
                                            session_id = %session_id_owned,
                                            error = %err,
                                            "Failed to feed recovery history to native terminal"
                                        );
                                    }
                                }
                                sess.terminal
                                    .set_pty_writes_suppressed(sess.host_answers_vt_queries);
                                sess.terminal.discard_buffered_pty_writes();
                                if was_bracketed
                                    && !sess.terminal.bracketed_paste_enabled().unwrap_or(false)
                                {
                                    let _ = sess.terminal.feed_str("\x1b[?2004h");
                                    sess.bracketed_paste_seen = true;
                                }
                                if let Some(end) = end_sequence {
                                    sess.last_sequence =
                                        Some(sess.last_sequence.map_or(end, |last| last.max(end)));
                                }
                                sess.publish_frame();
                                // feed_attachment_history leaves the grid at the last
                                // segment's dimensions; restore the pane's layout size so the
                                // Bottom lock below applies to the on-screen grid.
                                if let Some(layout) = sess.layout {
                                    if let Ok(dims) = sess.terminal.dimensions() {
                                        if dims != (layout.cols, layout.rows) {
                                            let metrics = sess
                                                .cell_metrics
                                                .unwrap_or_else(font_manager::derived_cell_metrics);
                                            let _ = sess.terminal.resize(
                                                layout.cols,
                                                layout.rows,
                                                metrics.width_px,
                                                metrics.height_px,
                                            );
                                        }
                                    }
                                }
                                if was_at_bottom {
                                    let _ = sess.terminal.scroll_viewport(
                                        crate::native_terminal::ScrollViewport::Bottom,
                                    );
                                }
                                (true, take_native_terminal_events(sess, &session_id_owned))
                            } else {
                                (false, Vec::new())
                            }
                        };
                        for event in events {
                            emit_native_terminal_event(app_handle.as_ref(), &event_sink, event);
                        }
                        if session_exists {
                            schedule_render();
                            update_sender.send_replace(());
                            note_output_activity(&mut compression, &mut hidden_released, || {
                                read_session(&sessions, &session_id_owned, |session| {
                                    session.surface_attached
                                })
                                .unwrap_or(true)
                            });
                        }
                    }
                    DaemonStreamMessage::Gap {
                        available_from_sequence,
                        ..
                    } => {
                        let (session_exists, events) = {
                            let handle = session_handle(&sessions, &session_id_owned);
                            let mut session_guard = handle.as_ref().map(|handle| handle.lock());
                            if let Some(sess) = session_guard.as_deref_mut().filter(|sess| {
                                sess.pump_generation == pump_generation
                                    && Arc::ptr_eq(&sess.snapshot_slot, &slot)
                                    && handle.as_ref().is_some_and(|handle| {
                                        session_is_registered(&sessions, &session_id_owned, handle)
                                    })
                            }) {
                                let was_at_bottom =
                                    sess.terminal.scrollbar().ok().is_none_or(|sb| {
                                        let max_offset = sb.total.saturating_sub(sb.len);
                                        max_offset == 0
                                            || sb.offset
                                                >= max_offset
                                                    .saturating_sub(BOTTOM_LOCK_TOLERANCE_ROWS)
                                    });
                                let was_bracketed = sess.bracketed_paste_seen
                                    || sess.terminal.bracketed_paste_enabled().unwrap_or(false);
                                sess.terminal.set_pty_writes_suppressed(true);
                                // Sanitize parser state and move the pre-gap active viewport +
                                // notice into scrollback so post-gap clears or cursor-home redraws
                                // cannot overwrite pre-gap active-screen rows.
                                let cell_metrics = sess.cell_metrics;
                                let _ = prepare_terminal_for_resync_replay(
                                    &mut sess.terminal,
                                    Some(
                                        "\x1b[33m[Ferryx: output stream gap — some terminal output was missed]\x1b[0m",
                                    ),
                                    None,
                                    cell_metrics,
                                );
                                sess.terminal
                                    .set_pty_writes_suppressed(sess.host_answers_vt_queries);
                                sess.terminal.discard_buffered_pty_writes();
                                if was_bracketed
                                    && !sess.terminal.bracketed_paste_enabled().unwrap_or(false)
                                {
                                    let _ = sess.terminal.feed_str("\x1b[?2004h");
                                    sess.bracketed_paste_seen = true;
                                }
                                if was_at_bottom {
                                    let _ = sess.terminal.scroll_viewport(
                                        crate::native_terminal::ScrollViewport::Bottom,
                                    );
                                }
                                sess.last_sequence =
                                    Some(sess.last_sequence.map_or(
                                        available_from_sequence.saturating_sub(1),
                                        |last| last.max(available_from_sequence.saturating_sub(1)),
                                    ));
                                sess.publish_frame();
                                (true, take_native_terminal_events(sess, &session_id_owned))
                            } else {
                                (false, Vec::new())
                            }
                        };
                        for event in events {
                            emit_native_terminal_event(app_handle.as_ref(), &event_sink, event);
                        }
                        if session_exists {
                            schedule_render();
                            update_sender.send_replace(());
                        }
                    }
                    DaemonStreamMessage::AgentState {
                        state,
                        agent,
                        provider_session,
                        detail,
                        is_snapshot,
                        origin,
                        state_source,
                        outcome,
                        kind,
                        ..
                    } => {
                        let origin = crate::daemon::protocol::AgentStateOrigin::from_wire(
                            origin,
                            state_source,
                        );
                        if let Some(reported) =
                            crate::agent_detect::AgentActivity::from_wire(&state)
                        {
                            let (changed, resolved_agent) = {
                                let handle = session_handle(&sessions, &session_id_owned);
                                let mut session_guard = handle.as_ref().map(|handle| handle.lock());
                                match session_guard.as_deref_mut().filter(|sess| {
                                    sess.pump_generation == pump_generation
                                        && Arc::ptr_eq(&sess.snapshot_slot, &slot)
                                        && handle.as_ref().is_some_and(|handle| {
                                            session_is_registered(
                                                &sessions,
                                                &session_id_owned,
                                                handle,
                                            )
                                        })
                                }) {
                                    Some(sess) => {
                                        // Screen inference is the FALLBACK, not a tiebreaker, and
                                        // this flag suppresses it. Two producers claim the
                                        // session, each for its own reason:
                                        //  - the agent itself, for as long as its process lives,
                                        //    including the `idle` it reports between turns (its
                                        //    last frame is still on screen);
                                        //  - a process release, because the screen the exited
                                        //    agent left behind still shows its spinner and would
                                        //    otherwise resurrect the activity that just ended.
                                        // A later process sighting is what lifts the suppression:
                                        // a new agent is running, so its screen is live evidence
                                        // again until it reports for itself.
                                        // A discovered provider session names the conversation
                                        // only, so it does not suppress inference either.
                                        sess.agent_reports_own_state = origin.claims_activity();
                                        // `/new` gives the pane a new conversation while the
                                        // activity state stays put, so a rotated provider session
                                        // is a change in its own right.
                                        let provider_rotated = provider_session.is_some()
                                            && sess.last_provider_session != provider_session;
                                        if provider_rotated {
                                            sess.last_provider_session = provider_session.clone();
                                        }
                                        let repeats = sess.last_agent_activity == Some(reported);
                                        // A correction changes the identity while the activity
                                        // stands still, so identity alone has to count as a
                                        // change; the reported state is the new baseline either
                                        // way: a released session that keeps its old activity here
                                        // would replay it from the exited agent's leftover screen.
                                        let agent_changed =
                                            sess.last_agent_identity.as_deref() != agent.as_deref();
                                        sess.last_agent_identity =
                                            agent.as_deref().map(str::to_owned);
                                        sess.last_agent_activity = Some(reported);
                                        // The reporting extension names the engine that hosts it,
                                        // never the agent running on top of it, so its id is only
                                        // usable once the screen has nothing to say. The daemon
                                        // sends the screen's agent just ahead of such a report.
                                        let resolved = crate::agent_detect::resolve_agent_identity(
                                            agent.as_deref(),
                                            sess.screen_agent.as_deref(),
                                        );
                                        (
                                            agent_state_report_is_news(
                                                is_snapshot,
                                                repeats,
                                                provider_rotated,
                                                agent_changed,
                                            ),
                                            resolved,
                                        )
                                    }
                                    None => (false, None),
                                }
                            };
                            if changed {
                                emit_native_terminal_event(
                                    app_handle.as_ref(),
                                    &event_sink,
                                    NativeTerminalEvent::AgentState(
                                        NativeTerminalAgentStatePayload {
                                            session_id: session_id_owned.clone(),
                                            state: state.to_string(),
                                            rule_id: String::new(),
                                            manifest_id: resolved_agent
                                                .as_deref()
                                                .unwrap_or(AGENT_EXTENSION_MANIFEST_ID)
                                                .to_string(),
                                            agent: agent.as_deref().map(str::to_owned),
                                            provider_session: provider_session.clone(),
                                            detail: detail.as_ref().map(|value| value.to_string()),
                                            is_snapshot,
                                            state_source: origin.wire_source(),
                                            outcome,
                                            kind,
                                            authoritative_identity: agent_identity_is_authoritative(
                                                origin,
                                                agent.as_deref(),
                                            ),
                                        },
                                    ),
                                );
                            }
                        }
                    }
                    DaemonStreamMessage::AgentScreen {
                        state,
                        agent,
                        rule_id,
                        ..
                    } => {
                        // The daemon's screen detection is the fallback inference: it never
                        // overrides a session whose agent (or a process release) owns its state,
                        // and only a changed activity is news, as with the pane's old detection.
                        let event = with_session_owned_by(
                            &sessions,
                            &session_id_owned,
                            (pump_generation, &slot),
                            |sess| {
                                sess.screen_agent = agent.as_deref().map(str::to_owned);
                                let state = state
                                    .as_deref()
                                    .and_then(crate::agent_detect::AgentActivity::from_wire)?;
                                if sess.agent_reports_own_state
                                    || sess.last_agent_activity == Some(state)
                                {
                                    return None;
                                }
                                sess.last_agent_activity = Some(state);
                                Some(NativeTerminalAgentStatePayload {
                                    session_id: session_id_owned.clone(),
                                    state: state.as_str().to_string(),
                                    rule_id: rule_id.as_deref().unwrap_or_default().to_string(),
                                    manifest_id: agent.as_deref().unwrap_or_default().to_string(),
                                    agent: None,
                                    provider_session: None,
                                    detail: None,
                                    is_snapshot: false,
                                    state_source: None,
                                    outcome: None,
                                    kind: None,
                                    authoritative_identity: false,
                                })
                            },
                        )
                        .flatten();
                        if let Some(payload) = event {
                            emit_native_terminal_event(
                                app_handle.as_ref(),
                                &event_sink,
                                NativeTerminalEvent::AgentState(payload),
                            );
                        }
                    }
                    DaemonStreamMessage::RemoteStatus {
                        state,
                        generation,
                        failure,
                        replay_gap,
                        descriptor,
                        ..
                    } => {
                        with_session_owned_by(
                            &sessions,
                            &session_id_owned,
                            (pump_generation, &slot),
                            |sess| {
                                sess.is_remote = true;
                                sess.remote_generation = Some(generation);
                                sess.terminal.set_remote_generation(Some(generation));
                            },
                        );
                        remote_gen_notify_pump.notify_waiters();
                        let changed = remote_status_pump.lock().should_emit(
                            &session_id_owned,
                            crate::terminal::remote_status_key::RemoteStatusKey::from_parts(
                                &state,
                                generation,
                                &failure,
                                &replay_gap,
                                &descriptor,
                            ),
                        );
                        if let Some(app) = app_handle.as_ref().filter(|_| changed) {
                            if let Err(error) = emit_to_session_owner(
                                app,
                                &session_id_owned,
                                "terminal_remote_status",
                                serde_json::json!({
                                    "sessionId": session_id_owned,
                                    "state": state,
                                    "generation": generation,
                                    "failure": failure,
                                    "replayGap": replay_gap,
                                    "descriptor": descriptor,
                                }),
                            ) {
                                tracing::warn!(%error, "Failed to emit remote terminal status");
                            }
                        }
                    }
                    DaemonStreamMessage::DagRunUpdated { .. }
                    | DaemonStreamMessage::DagInventory { .. }
                    | DaemonStreamMessage::Mail { .. }
                    | DaemonStreamMessage::Bell { .. } => {}
                    DaemonStreamMessage::Exit { .. } => {
                        let owned_stream_ended = with_session_owned_by(&sessions, &session_id_owned, (pump_generation, &slot), |session| {
                            if let Err(error) = session.terminal.finish_synchronized_output() {
                                tracing::warn!(session_id = %session_id_owned, %error, "Failed to finish terminal output");
                            }
                            session.output_stream_ended = true;
                            session.publish_frame();
                        })
                        .is_some();
                        if owned_stream_ended {
                            if !initial_replay_settled {
                                mark_replay_settled_in(&replay_settlement, &session_id_owned);
                            }
                            if let Some(app) = app_handle.as_ref() {
                                if let Err(error) = emit_to_session_owner(
                                    app,
                                    &session_id_owned,
                                    "native_terminal_stream_ended",
                                    NativeTerminalStreamEndedPayload {
                                        session_id: session_id_owned.clone(),
                                        cause: NativeTerminalStreamEndCause::Exited,
                                    },
                                ) {
                                    tracing::warn!(session_id = %session_id_owned, %error, "Failed to notify terminal stream disconnect");
                                }
                            }
                        }
                        update_sender.send_replace(());
                        schedule_render();
                        break;
                    }
                }
            }
            drop(schedule_render);
            drop(lock_to_bottom);
            drop(slot);
            drop(messages);
            if let Some(payload) = hibernated_event {
                emit_native_terminal_event(
                    app_handle.as_ref(),
                    &event_sink,
                    NativeTerminalEvent::Hibernated(payload),
                );
            }
        });

        let mut pty_write_sender = None;
        let pty_write_task = if let Some(daemon_client) = daemon_client {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<
                crate::native_terminal::bell::PtyWriteRecord,
            >();
            pty_write_sender = Some(tx);
            let client = daemon_client.clone();
            let sessions = Arc::clone(&self.sessions);
            let id = session_id.to_string();
            let app_handle_for_writer = app.clone();
            let remote_gen_notify_writer = Arc::clone(&remote_gen_notify);
            let remote_status_writer = Arc::clone(&remote_status);
            Some(tokio::spawn(async move {
                while let Some(record) = rx.recv().await {
                    let crate::native_terminal::bell::PtyWriteRecord {
                        generation: orig_gen,
                        data,
                    } = record;
                    let (is_remote, current_gen) = {
                        let handle = session_handle(&sessions, &id);
                        let guard = handle.as_ref().map(|handle| handle.lock());
                        let sess = guard.as_deref();
                        (
                            sess.map(|s| s.is_remote).unwrap_or(false),
                            sess.and_then(|s| s.remote_generation),
                        )
                    };

                    if is_remote || orig_gen.is_some() {
                        let target_gen = match orig_gen {
                            Some(gen) => {
                                if current_gen != Some(gen) {
                                    tracing::warn!(
                                        session_id = %id,
                                        orig_gen = gen,
                                        current_gen = ?current_gen,
                                        "Discarding terminal pty write because originating generation no longer matches"
                                    );
                                    continue;
                                }
                                gen
                            }
                            None => {
                                // Startup reply generated before generation was observed:
                                // wait up to 2 seconds for pump_task to install remote_generation.
                                let deadline = tokio::time::Instant::now()
                                    + std::time::Duration::from_millis(2000);
                                let resolved_gen = loop {
                                    let notified = remote_gen_notify_writer.notified();
                                    tokio::pin!(notified);
                                    notified.as_mut().enable();
                                    if let Some(gen) =
                                        read_session(&sessions, &id, |s| s.remote_generation)
                                            .flatten()
                                    {
                                        break Some(gen);
                                    }
                                    if tokio::time::timeout_at(deadline, notified).await.is_err() {
                                        break read_session(&sessions, &id, |s| {
                                            s.remote_generation
                                        })
                                        .flatten();
                                    }
                                };
                                let Some(gen) = resolved_gen else {
                                    tracing::warn!(
                                        session_id = %id,
                                        "Timed out waiting for remote generation to deliver startup pty write"
                                    );
                                    continue;
                                };
                                gen
                            }
                        };

                        let deadline =
                            tokio::time::Instant::now() + std::time::Duration::from_millis(2000);
                        let mut backoff_ms = 5u64;
                        loop {
                            match client
                                .write_terminal_at_generation(&id, Some(target_gen), data.clone())
                                .await
                            {
                                Ok(()) => break,
                                Err(err) if is_busy_error(&err) => {
                                    let current =
                                        read_session(&sessions, &id, |s| s.remote_generation)
                                            .flatten();
                                    if current != Some(target_gen) {
                                        tracing::warn!(
                                            session_id = %id,
                                            "Discarding terminal pty write after remote generation changed during busy retry"
                                        );
                                        break;
                                    }
                                    if tokio::time::Instant::now() >= deadline {
                                        tracing::error!(
                                            session_id = %id,
                                            "Exhausted busy retries (2s) delivering VT response to remote session; remote control stalled"
                                        );
                                        let failure = serde_json::json!({ "kind": "network", "message": "Remote terminal control connection timed out" });
                                        let changed = remote_status_writer.lock().should_emit(
                                            &id,
                                            crate::terminal::remote_status_key::RemoteStatusKey::from_parts(
                                                &"disconnected", target_gen, &failure,
                                                &serde_json::Value::Null, &serde_json::Value::Null,
                                            ),
                                        );
                                        if let Some(app) =
                                            app_handle_for_writer.as_ref().filter(|_| changed)
                                        {
                                            let _ = emit_to_session_owner(
                                                app,
                                                &id,
                                                "terminal_remote_status",
                                                serde_json::json!({
                                                    "sessionId": id,
                                                    "state": "disconnected",
                                                    "generation": target_gen,
                                                    "replayGap": null,
                                                    "failure": failure,
                                                }),
                                            );
                                        }
                                        break;
                                    }
                                    tokio::time::sleep(std::time::Duration::from_millis(
                                        backoff_ms,
                                    ))
                                    .await;
                                    backoff_ms = (backoff_ms * 2).min(50);
                                }
                                Err(err) => {
                                    tracing::warn!(
                                        session_id = %id,
                                        %err,
                                        "Failed to deliver terminal pty write to remote session"
                                    );
                                    break;
                                }
                            }
                        }
                    } else {
                        // Local session: deliver locally with None
                        let _ = client.write_terminal_at_generation(&id, None, data).await;
                    }
                }
            }))
        } else {
            None
        };

        {
            let handle = self.session(session_id);
            let mut session = handle.as_ref().map(|handle| handle.lock());
            // Install only if this attach still owns the session. A newer attach may have bumped
            // the generation while the pump/writer tasks were being spawned; overwriting its
            // handles here would abandon the live stream and leave the pane fed by a pump this
            // attach no longer has any claim to.
            let owns = session.as_ref().is_some_and(|session| {
                session.pump_generation == pump_generation
                    && Arc::ptr_eq(&session.snapshot_slot, &attachment_slot)
                    && session.active_attach_tuple.as_ref()
                        == token.as_ref().and_then(|token| token.attach_tuple.as_ref())
            }) && handle
                .as_ref()
                .is_some_and(|handle| session_is_registered(&self.sessions, session_id, handle));
            if !owns {
                drop(session);
                stream_task.abort();
                pump_task.abort();
                if let Some(task) = pty_write_task {
                    task.abort();
                }
                return Err(NativeTerminalError::SessionDetached(session_id.to_string()));
            }
            if let Some(session) = session.as_deref_mut() {
                if let Some(sender) = pty_write_sender {
                    session.terminal.set_pty_write_sender(sender);
                }
                session.stream_task = Some(stream_task);
                session.pump_task = Some(pump_task);
                session.pty_write_task = pty_write_task;
            }
        }

        if !absorbs_replay_burst {
            self.mark_replay_settled(session_id);
        }

        Ok(())
    }

    /// Releases the GPU surface for an unmounted pane while KEEPING the terminal session and its
    /// daemon pump alive, so a backgrounded agent keeps reporting title/bell/agent-state instead of
    /// freezing on its last observed value. Use [`Self::close_session`] to discard the session.
    pub fn detach_session(&self, session_id: &str) {
        self.detach_session_fenced(session_id, None);
    }

    pub fn detach_session_fenced(
        &self,
        session_id: &str,
        tuple: Option<&crate::daemon::protocol::PaneAttachTuple>,
    ) -> bool {
        let mut hosts = self.hosts.lock();
        self.detach_session_locked(&mut hosts, session_id, tuple)
    }

    /// Fenced detach of ONE window's viewer. Other windows presenting the session keep their
    /// hosts and keep rendering; only when the last viewer goes is the surface background-detached
    /// exactly like `detach_session_fenced`. The pump and daemon attach are never touched.
    pub fn detach_viewer_fenced(
        &self,
        session_id: &str,
        tuple: Option<&crate::daemon::protocol::PaneAttachTuple>,
        label: &str,
    ) -> bool {
        let mut hosts = self.hosts.lock();
        let others = viewer_labels(&hosts, session_id)
            .into_iter()
            .any(|viewer| viewer != label);
        if !others {
            return self.detach_session_locked(&mut hosts, session_id, tuple);
        }
        let fenced = read_session(&self.sessions, session_id, |session| {
            session.active_attach_tuple.as_ref() == tuple
        });
        if fenced != Some(true) {
            return false;
        }
        let driver_before = hosts
            .get(session_id)
            .and_then(|viewers| viewers.size_driver.clone());
        remove_viewer_host(&mut hosts, session_id, label);
        // The departing viewer drove the PTY size: the promoted driver's own bounds resize it now.
        // Otherwise the next render presents the departed window's geometry in the survivor.
        let promoted = hosts
            .get(session_id)
            .and_then(|viewers| viewers.size_driver.clone())
            .filter(|driver| driver_before.as_deref() != Some(driver.as_str()))
            .and_then(|driver| {
                viewer_host(&hosts, session_id, &driver).and_then(|host| host.logical_bounds)
            });
        drop(hosts);
        if let Some(bounds) = promoted {
            self.resize_to_driver_bounds(session_id, bounds);
        }
        true
    }

    fn detach_session_locked(
        &self,
        hosts: &mut HostMap,
        session_id: &str,
        tuple: Option<&crate::daemon::protocol::PaneAttachTuple>,
    ) -> bool {
        let Some(handle) = self.session(session_id) else {
            return false;
        };
        let mut session = handle.lock();
        if session.active_attach_tuple.as_ref() != tuple {
            return false;
        }
        session.focused = false;
        session.layout = None;
        session.logical_bounds = None;
        session.surface_attached = false;
        session.hidden_seq = Some(self.next_hidden_seq());
        session.hidden_since = Some(tokio::time::Instant::now());
        session.snapshot_slot.set_attached(false);
        session.render_coordinator.consume_render();
        session.detach_sender.send_replace(());
        drop(session);
        hosts.remove(session_id);
        self.notify_eligible_hibernation_candidates_locked(hosts);
        true
    }

    /// Discards a session entirely, aborting its daemon stream and pump tasks.
    pub fn close_session(&self, session_id: &str) {
        self.close_session_fenced(session_id, None);
    }

    pub fn close_session_fenced(
        &self,
        session_id: &str,
        tuple: Option<&crate::daemon::protocol::PaneAttachTuple>,
    ) -> bool {
        let mut hosts = self.hosts.lock();
        let handle = self.session(session_id);
        let mut session = handle.as_ref().map(|handle| handle.lock());
        if let (Some(expected), Some(session)) = (tuple, session.as_ref()) {
            if session.active_attach_tuple.as_ref() != Some(expected)
                || session.attempt_generation > expected.attempt_generation
            {
                return false;
            }
        }
        self.clear_pending_session(session_id);
        self.hibernated_sessions.lock().remove(session_id);
        self.replay_settlement.lock().remove(session_id);
        self.hibernation_locks.lock().remove(session_id);
        if let (Some(handle), Some(session)) = (handle.as_ref(), session.as_deref_mut()) {
            let mut sessions = self.sessions.lock();
            if sessions
                .get(session_id)
                .is_some_and(|current| Arc::ptr_eq(current, handle))
            {
                sessions.remove(session_id);
            }
            drop(sessions);
            session.snapshot_slot.set_attached(false);
            if let Some(task) = session.stream_task.take() {
                task.abort();
            }
            if let Some(task) = session.pump_task.take() {
                task.abort();
            }
            if let Some(task) = session.pty_write_task.take() {
                task.abort();
            }
        }
        drop(session);

        hosts.remove(session_id);
        true
    }

    pub fn teardown(&self) {
        let mut hosts = self.hosts.lock();
        let drained: Vec<SessionHandle> = self.sessions.lock().drain().map(|(_, s)| s).collect();
        for handle in drained {
            let mut session = handle.lock();
            if let Some(task) = session.stream_task.take() {
                task.abort();
            }
            if let Some(task) = session.pump_task.take() {
                task.abort();
            }
            if let Some(task) = session.pty_write_task.take() {
                task.abort();
            }
        }
        self.hibernated_sessions.lock().clear();
        self.replay_settlement.lock().clear();
        self.hibernation_locks.lock().clear();
        hosts.clear();
    }

    pub fn target_descriptor(&self) -> PlatformCompositorDescriptor {
        let hosts = self.hosts.lock();
        if let Some(host) = hosts
            .values()
            .flat_map(|viewers| viewers.hosts.values())
            .next()
        {
            host.descriptor()
        } else {
            PlatformCompositorDescriptor::active_for_platform()
        }
    }

    pub fn has_session_host(&self, session_id: &str) -> bool {
        session_has_any_host(&self.hosts.lock(), session_id)
    }

    /// Window labels currently presenting `session_id`, sorted.
    pub fn viewer_windows(&self, session_id: &str) -> Vec<String> {
        viewer_labels(&self.hosts.lock(), session_id)
    }

    /// Number of (session, window) viewer hosts.
    pub fn session_host_count(&self) -> usize {
        self.hosts
            .lock()
            .values()
            .map(|viewers| viewers.hosts.len())
            .sum()
    }

    /// True when `session_id` is live in this process (stream and pump running, surface attached)
    /// and presented by at least one window: a further window can join it as a viewer.
    pub fn session_is_shareable(&self, session_id: &str) -> bool {
        let hosts = self.hosts.lock();
        if !session_has_any_host(&hosts, session_id) {
            return false;
        }
        read_session(&self.sessions, session_id, |session| {
            session.surface_attached
                && !session.output_stream_ended
                && session
                    .stream_task
                    .as_ref()
                    .is_some_and(|task| !task.is_finished())
                && session
                    .pump_task
                    .as_ref()
                    .is_some_and(|task| !task.is_finished())
        })
        .unwrap_or(false)
    }

    /// Registers window `label` as a viewer of a live session and presents the current frame there.
    ///
    /// Never re-attaches to the daemon, never fences the pump and never changes the attach tuple
    /// or attempt generation: the returned tuple is the active one, adopted verbatim by the
    /// viewer pane. Returns `None` when the session is not shareable (the caller attaches normally).
    pub fn register_viewer<R: Runtime>(
        &self,
        window: &Window<R>,
        session_id: &str,
        bounds: Option<LogicalBounds>,
    ) -> Result<Option<Option<crate::daemon::protocol::PaneAttachTuple>>, NativeTerminalError> {
        self.register_viewer_with(window, session_id, bounds, NativeTerminalSurfaceHost::new)
    }

    fn register_viewer_with<R: Runtime>(
        &self,
        window: &Window<R>,
        session_id: &str,
        bounds: Option<LogicalBounds>,
        create_host: impl FnOnce(
            &Window<R>,
            f64,
        ) -> Result<NativeTerminalSurfaceHost, NativeTerminalError>,
    ) -> Result<Option<Option<crate::daemon::protocol::PaneAttachTuple>>, NativeTerminalError> {
        validate_session_id(session_id)?;
        if !self.session_is_shareable(session_id) {
            return Ok(None);
        }
        let label = window.label().to_string();
        {
            let mut hosts = self.hosts.lock();
            if viewer_host(&hosts, session_id, &label).is_none() {
                let scale = bounds.map_or(1.0, |bounds| bounds.scale_factor);
                let mut host = create_host(window, scale)?;
                if let Some(bounds) = bounds {
                    let metrics = font_manager::derived_cell_metrics_for_scale(bounds.scale_factor);
                    let own = NativeTerminalBoundsRequest {
                        session_id: session_id.to_string(),
                        bounds,
                    }
                    .layout(metrics)?;
                    host.layout = Some(own);
                    host.logical_bounds = Some(bounds);
                }
                insert_viewer_host(&mut hosts, session_id, &label, host);
            }
        }
        crate::window_registry::record_viewer(window.app_handle(), session_id, &label);
        if let Some((coordinator, slot)) = self.attached_render_target(session_id) {
            spawn_viewer_render(
                window.clone(),
                Arc::clone(&self.hosts),
                slot,
                session_id.to_string(),
                coordinator,
                Arc::clone(&self.gpu_worker),
                std::time::Duration::ZERO,
            );
        }
        Ok(Some(self.session_attach_tuple(session_id)))
    }

    /// Drops the viewer of `session_id` in window `label` only. The session, its pump and the
    /// other viewers are untouched. Dropping the LAST viewer is a plain background detach, exactly
    /// like `detach_session`. Returns whether a viewer was removed.
    pub fn detach_viewer(&self, session_id: &str, label: &str) -> bool {
        let tuple = self.session_attach_tuple(session_id);
        self.detach_viewer_fenced(session_id, tuple.as_ref(), label)
    }

    /// Drops every viewer a closed window held. Sessions keep running; a session whose last
    /// viewer was this window is background-detached (the daemon keeps the PTY).
    pub fn forget_window_viewers(&self, label: &str) -> Vec<String> {
        let affected: Vec<String> = {
            let hosts = self.hosts.lock();
            let mut affected: Vec<String> = hosts
                .iter()
                .filter(|(_, viewers)| viewers.hosts.contains_key(label))
                .map(|(session_id, _)| session_id.clone())
                .collect();
            affected.sort();
            affected
        };
        for session_id in &affected {
            self.detach_viewer(session_id, label);
        }
        affected
    }

    /// Size policy hook: the viewer in `label` was focused or received input, so it now drives the
    /// session's PTY size (tmux "latest"). The VT/PTY is resized to that viewer's grid at once.
    /// Returns true when the driver changed.
    pub fn note_viewer_focused(&self, session_id: &str, label: &str) -> bool {
        let bounds = {
            let mut hosts = self.hosts.lock();
            let Some(viewers) = hosts.get_mut(session_id) else {
                return false;
            };
            let Some(host) = viewers.hosts.get(label) else {
                return false;
            };
            if viewers.size_driver.as_deref() == Some(label) {
                return false;
            }
            let bounds = host.logical_bounds;
            viewers.size_driver = Some(label.to_string());
            bounds
        };
        if let Some(bounds) = bounds {
            self.resize_to_driver_bounds(session_id, bounds);
        }
        true
    }

    /// Resizes the shared VT/PTY to the new size driver's own surface bounds.
    fn resize_to_driver_bounds(&self, session_id: &str, bounds: LogicalBounds) {
        let metrics = font_manager::derived_cell_metrics_for_scale(bounds.scale_factor);
        let request = NativeTerminalBoundsRequest {
            session_id: session_id.to_string(),
            bounds,
        };
        if let Err(error) = self.prepare_session_layout(request, metrics) {
            tracing::debug!(
                session_id,
                ?error,
                "size driver change could not resize the session"
            );
        }
    }

    /// Window focus: the focused window becomes the size driver of every session it presents.
    pub fn note_window_focused(&self, label: &str) {
        let sessions: Vec<String> = self
            .hosts
            .lock()
            .iter()
            .filter(|(_, viewers)| viewers.hosts.contains_key(label))
            .map(|(session_id, _)| session_id.clone())
            .collect();
        for session_id in sessions {
            self.note_viewer_focused(&session_id, label);
        }
    }

    /// Window label driving the session's PTY size, if any viewer exists.
    pub fn size_driver(&self, session_id: &str) -> Option<String> {
        self.hosts
            .lock()
            .get(session_id)
            .and_then(|viewers| viewers.size_driver.clone())
    }

    pub fn subscribe_session_update(
        &self,
        session_id: &str,
    ) -> Result<tokio::sync::watch::Receiver<()>, NativeTerminalError> {
        validate_session_id(session_id)?;
        let session = self
            .session(session_id)
            .ok_or(NativeTerminalError::NoValue)?;
        let receiver = session.lock().update_sender.subscribe();
        Ok(receiver)
    }

    pub(crate) fn subscribe_session_detach(
        &self,
        session_id: &str,
    ) -> Result<tokio::sync::watch::Receiver<()>, NativeTerminalError> {
        validate_session_id(session_id)?;
        let session = self
            .session(session_id)
            .ok_or(NativeTerminalError::NoValue)?;
        let receiver = session.lock().detach_sender.subscribe();
        Ok(receiver)
    }

    pub fn session_render_coordinator(
        &self,
        session_id: &str,
    ) -> Option<Arc<RenderScheduleCoordinator>> {
        read_session(&self.sessions, session_id, |session| {
            Arc::clone(&session.render_coordinator)
        })
    }

    pub fn schedule_session_render(&self, session_id: &str) -> bool {
        self.session_render_coordinator(session_id)
            .map(|coordinator| coordinator.schedule_render())
            .unwrap_or(false)
    }

    pub fn consume_session_render(&self, session_id: &str) -> bool {
        self.session_render_coordinator(session_id)
            .map(|coordinator| coordinator.consume_render())
            .unwrap_or(false)
    }

    pub fn is_session_render_pending(&self, session_id: &str) -> bool {
        self.session_render_coordinator(session_id)
            .map(|coordinator| coordinator.is_render_pending())
            .unwrap_or(false)
    }

    /// Snapshot of all currently registered session ids (diagnostic helper).
    /// Ownership token for one attach transaction.
    ///
    /// Reading the replay cursor and then awaiting the daemon is not sound: the old pump keeps
    /// applying output across the await, so the response is a delta against a cursor the grid has
    /// already passed. Minting a token fences the old pump and captures the cursor under one lock,
    /// and the attach refuses to install its handles unless the token still owns the session.
    pub fn begin_replay_request(&self, session_id: &str) -> Option<ReplayRequestToken> {
        self.begin_replay_request_with_tuple(session_id, None)
    }

    /// Ownership token for one attach transaction, binding an optional 7-field attach tuple.
    ///
    /// Validates monotonicity: if the session has an active attachment with a strictly newer
    /// attempt generation, this stale attach attempt is rejected early without fencing the active stream.
    pub fn begin_replay_request_with_tuple(
        &self,
        session_id: &str,
        tuple: Option<crate::daemon::protocol::PaneAttachTuple>,
    ) -> Option<ReplayRequestToken> {
        let _hosts = self.hosts.lock();
        let handle = self.session(session_id)?;
        let mut session = handle.lock();
        if !session_is_registered(&self.sessions, session_id, &handle) {
            return None;
        }

        // If an active tuple exists and incoming tuple is strictly older, reject early!
        if let Some(ref incoming) = tuple {
            if incoming.backend_session_id != session_id {
                return None;
            }
            if let Some(ref active) = session.active_attach_tuple {
                if !pane_liveness_registration_matches(active, incoming) {
                    tracing::warn!(
                        session_id,
                        active_gen = active.attempt_generation,
                        incoming_gen = incoming.attempt_generation,
                        "rejecting stale attach attempt: active generation is newer"
                    );
                    return None;
                }
            } else if session.attempt_generation > incoming.attempt_generation {
                return None;
            }
        }

        if tuple.is_none() && session.active_attach_tuple.is_some() {
            return None;
        }
        let resident_incarnation = session.incarnation.clone();
        if let Some(ref tuple) = tuple {
            session.active_attach_tuple = Some(tuple.clone());
            session.attempt_generation = tuple.attempt_generation;
            session.incarnation = tuple.incarnation.clone();
            session.snapshot_slot.set_attached(false);
            session.render_coordinator.consume_render();
        }
        session.pump_generation = session.pump_generation.wrapping_add(1);
        if let Some(task) = session.stream_task.take() {
            task.abort();
        }
        if let Some(task) = session.pump_task.take() {
            task.abort();
        }
        if let Some(task) = session.pty_write_task.take() {
            task.abort();
        }
        let attempt_gen = tuple.as_ref().map(|t| t.attempt_generation);
        Some(ReplayRequestToken {
            generation: session.pump_generation,
            epoch: session.daemon_epoch,
            last_sequence: session.last_sequence,
            attempt_generation: attempt_gen,
            attach_tuple: tuple,
            resident_incarnation,
        })
    }

    /// Authoritative 7-field attach tuple currently bound to the native session.
    pub fn session_attach_tuple(
        &self,
        session_id: &str,
    ) -> Option<crate::daemon::protocol::PaneAttachTuple> {
        read_session(&self.sessions, session_id, |s| {
            s.active_attach_tuple.clone()
        })
        .flatten()
    }

    /// Drives the runner's `trigger-stale-binding` control against the LIVE
    /// binding, through the product's real fences:
    ///
    /// 1. the authoritative seven-field binding is read from the attached session
    ///    (nothing is invented);
    /// 2. an older attempt that differs in exactly the field the command names is
    ///    really offered while that newer binding is active - the existing
    ///    registration fence rejects it, and the `stale-receipt-rejected` receipt
    ///    is written by that fence from its own comparison;
    /// 3. a legitimate reattach of the SAME live binding then proceeds through the
    ///    same production path and settles `reattach-marker`.
    ///
    /// Returns `false` when the command cannot be serviced yet (no daemon session
    /// with a live binding), so the caller keeps it pending instead of answering
    /// with a fabricated outcome. A command that can never be serviced (an
    /// unsupported mutate field) returns `true` after reporting itself.
    #[cfg(feature = "local-split-qa")]
    pub(crate) async fn drive_stale_binding_command(
        &self,
        channel: &Arc<crate::ipc::qa_barrier::QaBarrierChannel>,
        daemon_client: Option<&Arc<crate::daemon::DaemonClient>>,
    ) -> bool {
        let Some(command) = channel.take_command(TRIGGER_STALE_BINDING) else {
            return false;
        };
        let mutate_field = command
            .get("mutateField")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("attemptGeneration");
        if !STALE_BINDING_MUTABLE_FIELDS.contains(&mutate_field) {
            eprintln!(
                "FERRYX_QA_STALE_BINDING_UNSUPPORTED_FIELD: '{mutate_field}' is not compared by the registration fence (supported: {STALE_BINDING_MUTABLE_FIELDS:?}); no receipt was written"
            );
            return true;
        }
        let Some(session_id) = self.stale_binding_target(daemon_client).await else {
            return false;
        };
        let Some(active) = self.session_attach_tuple(&session_id) else {
            return false;
        };
        let Some(stale) = mutate_attach_tuple_field(&active, mutate_field) else {
            eprintln!(
                "FERRYX_QA_STALE_BINDING_UNSATISFIABLE: the live binding has attemptGeneration {} and cannot be made strictly older",
                active.attempt_generation
            );
            return true;
        };

        // A REAL stale offer against the live binding: the ownership-token fence
        // and the registration fence are the production ones, and the rejection
        // receipt comes from the fence, never from this caller.
        let token_refused = self
            .begin_replay_request_with_tuple(&session_id, Some(stale.clone()))
            .is_none();
        let stale_attempt =
            self.reattach_existing_session_with_bounds_and_tuple(&session_id, None, Some(&stale));
        if stale_attempt.is_ok() {
            eprintln!(
                "FERRYX_QA_STALE_BINDING_NOT_REJECTED: the live binding did not reject the stale attempt on '{mutate_field}' (token_refused={token_refused}); no rejection was written"
            );
            return true;
        }

        // Only a fence-rejected attempt is followed by the legitimate reattach, so
        // the two receipts keep the order the scenario awaits.
        let reattach =
            self.reattach_existing_session_with_bounds_and_tuple(&session_id, None, Some(&active));
        if !matches!(reattach, Ok(true)) {
            eprintln!(
                "FERRYX_QA_STALE_BINDING_REATTACH_UNSETTLED: the legitimate reattach of the live binding did not install"
            );
        }
        true
    }

    /// The session the stale-binding control must drive: one that really exists in
    /// the owning daemon AND carries a live seven-field binding here. Nothing is
    /// synthesized: without such a session the command stays unserviced.
    #[cfg(feature = "local-split-qa")]
    async fn stale_binding_target(
        &self,
        daemon_client: Option<&Arc<crate::daemon::DaemonClient>>,
    ) -> Option<String> {
        let mut candidates: Vec<String> = Vec::new();
        if let Some(client) = daemon_client {
            if let Ok(sessions) = client.list_sessions().await {
                candidates.extend(sessions);
            }
        }
        if candidates.is_empty() {
            let mut registered = self.registered_session_ids();
            registered.sort();
            candidates = registered;
        }
        candidates
            .into_iter()
            .find(|session_id| self.session_attach_tuple(session_id).is_some())
    }

    pub fn bound_presentation_observation(
        &self,
        session_id: &str,
        receipt: &NativeTerminalSurfaceReceipt,
    ) -> (Option<crate::daemon::protocol::PaneAttachTuple>, bool) {
        let Some(handle) = self.session(session_id) else {
            return (None, false);
        };
        let session = handle.lock();
        let tuple = session.active_attach_tuple.clone();
        let presentations = session.snapshot_slot.subscribe_presentations();
        let observed = *presentations.borrow();
        let presented = receipt.presented
            && !receipt.render_deferred
            && !receipt.render_suspended
            && session.surface_attached
            && observed.is_some_and(|frame| {
                frame.receipt == *receipt
                    && session
                        .snapshot_slot
                        .is_attached_with_epoch(frame.attachment_epoch)
                    && !session.snapshot_slot.is_stale()
                    && session.snapshot_slot.consume().is_some_and(|current| {
                        current.generation == frame.generation && current.attach_tuple == tuple
                    })
            });
        (tuple, presented)
    }

    /// Check whether a session is present in resident state (test utility).
    #[cfg(test)]
    pub fn has_session(&self, session_id: &str) -> bool {
        self.sessions.lock().contains_key(session_id)
    }

    #[cfg(test)]
    fn test_session(&self, session_id: &str) -> SessionHandle {
        self.session(session_id).expect("session exists")
    }

    /// Attempt generation currently bound to the native session.
    pub fn session_attempt_generation(&self, session_id: &str) -> Option<u64> {
        read_session(&self.sessions, session_id, |s| s.attempt_generation)
    }

    /// Remote generation last observed for the native session; `None` for a local session.
    /// Input written outside the frontend IPC path (e.g. the macOS wheel monitor) must carry it,
    /// or the daemon refuses the write for a remote session.
    pub fn session_remote_generation(&self, session_id: &str) -> Option<u64> {
        read_session(&self.sessions, session_id, |s| s.remote_generation).flatten()
    }

    /// Incarnation currently bound to the native session.
    pub fn session_incarnation(&self, session_id: &str) -> Option<String> {
        read_session(&self.sessions, session_id, |s| s.incarnation.clone()).flatten()
    }

    /// Last daemon sequence applied to the resident grid, for an attach that must request only
    /// the tail the grid has not seen.
    pub fn session_last_sequence(&self, session_id: &str) -> Option<u64> {
        read_session(&self.sessions, session_id, |session| session.last_sequence).flatten()
    }

    /// Task 3 (local-split-qa): producer component identity for the private
    /// presentation barrier receipts emitted by
    /// [`NativeTerminalSurfaceHostState::hold_presentation_barrier_qa`].
    #[cfg(feature = "local-split-qa")]
    pub const PRESENTATION_PRODUCER_ID: &str = "surface-host-render-coordinator";

    #[cfg(any(test, feature = "local-split-qa"))]
    pub fn attach_test_session_for_liveness(
        &self,
        session_id: &str,
        epoch: u64,
        last_sequence: Option<u64>,
    ) -> Result<Arc<RenderScheduleCoordinator>, NativeTerminalError> {
        validate_session_id(session_id)?;
        let mut terminal = NativeTerminal::new(80, 24)?;
        let _ = terminal.set_scrollback_limit_lines(Some(cached_terminal_preferences().scrollback));
        let (update_sender, _) = tokio::sync::watch::channel(());
        let (detach_sender, _) = tokio::sync::watch::channel(());
        let render_coordinator = Arc::new(RenderScheduleCoordinator::new());
        let session = NativeTerminalSession {
            terminal,
            focused: false,
            preedit: None,
            layout: None,
            logical_bounds: None,
            cell_metrics: None,
            stream_task: None,
            pump_task: None,
            pty_write_task: None,
            is_remote: false,
            remote_generation: None,
            last_sequence,
            daemon_epoch: epoch,
            pump_generation: 1,
            active_attach_tuple: None,
            attempt_generation: 0,
            incarnation: None,
            update_sender,
            detach_sender,
            render_coordinator: Arc::clone(&render_coordinator),
            last_agent_activity: None,
            last_provider_session: None,
            last_agent_identity: None,
            screen_agent: None,
            last_scrollbar: None,
            scrollbar_overlay: ScrollbarOverlayState::default(),
            attention_frame: false,
            agent_reports_own_state: false,
            bracketed_paste_seen: false,
            surface_attached: true,
            output_stream_ended: false,
            snapshot_slot: Arc::new(SnapshotSlot::new()),
            pty_resized_at: None,
            host_answers_vt_queries: false,
            hidden_seq: None,
            hidden_since: None,
            hibernate_notify: Arc::new(tokio::sync::Notify::new()),
        };
        self.sessions
            .lock()
            .insert(session_id.to_string(), Arc::new(Mutex::new(session)));
        Ok(render_coordinator)
    }

    pub fn session_liveness_observation(
        &self,
        session_id: &str,
    ) -> Option<crate::ipc::debug::PaneLivenessSnapshot> {
        let handle = self.session(session_id)?;
        let session = handle.lock();
        Some(crate::ipc::debug::PaneLivenessSnapshot {
            telemetry_available: true,
            session_id: Some(session_id.to_string()),
            vt_session_id: Some(session_id.to_string()),
            vt_epoch: Some(session.daemon_epoch.to_string()),
            vt_consumed_sequence: session.last_sequence,
            has_unpresented_frames: Some(session.render_coordinator.is_render_pending()),
            ..Default::default()
        })
    }

    /// Task 3 (local-split-qa): hold the REAL presentation coordinator
    /// producer on the private QA barrier. A frame is genuinely scheduled and
    /// pending (`has_unpresented_frames` from the real collector), so the
    /// held classification `BlockedInPresentation` is measured producer-level
    /// evidence - coordinator pending state, NOT OS/GPU presentation (that
    /// proof stays native, deferred to task 10). After the correlated
    /// release, the SAME owned frame is rendered through the coordinator's
    /// ownership-fenced begin/finish path and a fresh snapshot settles the
    /// barrier with stage-progress evidence.
    #[cfg(feature = "local-split-qa")]
    pub async fn hold_presentation_barrier_qa(
        &self,
        coordinator: &RenderScheduleCoordinator,
        session_id: &str,
        channel: &crate::ipc::qa_barrier::QaBarrierChannel,
    ) -> Option<crate::ipc::qa_barrier::ReleaseOutcome> {
        use crate::ipc::debug::{classify_pane_liveness, PaneLivenessVerdict};
        use crate::ipc::qa_barrier::{
            verdict_str, PRESENTATION_BARRIER, PRODUCER_ID as CHANNEL_PRODUCER,
        };

        let spec = channel.spec(PRESENTATION_BARRIER)?;
        assert!(
            coordinator.schedule_render(),
            "QA presentation barrier requires a fresh pending frame"
        );
        let held_snapshot = self
            .session_liveness_observation(session_id)
            .unwrap_or_default();
        let held_verdict = classify_pane_liveness(&held_snapshot);
        channel.write_held(
            &spec,
            session_id,
            "presentation_frame_pending",
            serde_json::json!({
                "classifierVerdict": verdict_str(held_verdict),
                "coordinatorEvidence": "coordinator-pending",
                "presentationEvidence": "coordinator-pending",
                "hasUnpresentedFrames": true,
                "producerComponent": Self::PRESENTATION_PRODUCER_ID,
            }),
        );
        let outcome = channel.wait_for_release(&spec).await;
        match outcome {
            crate::ipc::qa_barrier::ReleaseOutcome::Released => {
                // Consume the SAME scheduled frame through the real
                // ownership-fenced completion path.
                let owner = coordinator.begin_owned_render();
                let followed_up = coordinator.finish_owned_render(owner.unwrap_or(0), false);
                debug_assert!(
                    !followed_up,
                    "QA presentation fixture must not mint a follow-up frame"
                );
            }
            crate::ipc::qa_barrier::ReleaseOutcome::DeadlineExceeded => {
                // Bounded cancellation: cancel pending render work, never
                // park the coordinator.
                coordinator.consume_render();
            }
        }
        let fresh_snapshot = self
            .session_liveness_observation(session_id)
            .unwrap_or_default();
        let verdict = classify_pane_liveness(&fresh_snapshot);
        let render_pending_after = fresh_snapshot.has_unpresented_frames == Some(true);
        let missing = [
            ("daemonEpoch", fresh_snapshot.daemon_epoch.is_none()),
            ("readerPaused", fresh_snapshot.reader_paused.is_none()),
            ("kernelStopped", fresh_snapshot.kernel_stopped.is_none()),
            ("suspended", fresh_snapshot.suspended.is_none()),
            (
                "presentationReceiptReceived",
                fresh_snapshot.presentation_receipt_received.is_none(),
            ),
        ]
        .into_iter()
        .filter_map(|(field, missing)| missing.then_some(field))
        .collect::<Vec<_>>();
        channel.append_receipt(
            PRESENTATION_BARRIER,
            &spec.operation_id,
            serde_json::json!({
                "sessionId": session_id,
                "stage": "presentation_frame_settled",
                "classifierVerdict": verdict_str(verdict),
                "evidenceMissing": verdict == PaneLivenessVerdict::Unknown,
                "evidenceMissingFields": missing,
                "stageProgress": {
                    "frameConsumed": !render_pending_after,
                    "renderPendingAfter": render_pending_after,
                    "releaseOutcome": outcome.as_str(),
                },
                "snapshot": serde_json::to_value(&fresh_snapshot)
                    .unwrap_or(serde_json::Value::Null),
                "coordinatorEvidence": "coordinator-consumed",
                "presentationEvidence": "coordinator-consumed",
                "producerComponent": Self::PRESENTATION_PRODUCER_ID,
                "channelProducer": CHANNEL_PRODUCER,
            }),
        );
        Some(outcome)
    }
    /// Resident replay cursor as `(daemon_epoch, last_sequence)`. The epoch travels with the
    /// sequence because a cursor is only meaningful inside the epoch that issued it.
    pub fn session_replay_cursor(&self, session_id: &str) -> Option<(u64, u64)> {
        let handle = self.session(session_id)?;
        let session = handle.lock();
        session.last_sequence.map(|seq| (session.daemon_epoch, seq))
    }

    pub fn registered_session_ids(&self) -> Vec<String> {
        self.sessions.lock().keys().cloned().collect()
    }

    pub fn snapshot_for_session(
        &self,
        session_id: &str,
    ) -> Result<Option<RenderSnapshot>, NativeTerminalError> {
        validate_session_id(session_id)?;
        let Some(handle) = self.session(session_id) else {
            return Ok(None);
        };
        let render_input = session_render_snapshot(&handle.lock())?;
        Ok(Some(Arc::unwrap_or_clone(render_input.snapshot)))
    }

    pub fn encode_attached_input(
        &self,
        session_id: &str,
        input: &NativeTerminalInput,
    ) -> Result<Vec<u8>, NativeTerminalError> {
        validate_session_id(session_id)?;
        let handle = self
            .session(session_id)
            .ok_or_else(|| NativeTerminalError::SessionDetached(session_id.to_string()))?;
        let mut session = handle.lock();
        if !session.surface_attached || session.output_stream_ended {
            return Err(NativeTerminalError::SessionDetached(session_id.to_string()));
        }
        let bytes = input.encoded(&session.terminal)?;
        if !bytes.is_empty() {
            let _ = session
                .terminal
                .scroll_viewport(crate::native_terminal::ScrollViewport::Bottom);
            if let Ok(sb) = session.terminal.scrollbar() {
                session.scrollbar_overlay.metrics = Some(sb);
            }
            session.publish_frame();
        }
        Ok(bytes)
    }

    pub fn scroll_attached_terminal(
        &self,
        session_id: &str,
        behavior: crate::native_terminal::ScrollViewport,
    ) -> Result<(), NativeTerminalError> {
        validate_session_id(session_id)?;
        let handle = self
            .session(session_id)
            .ok_or_else(|| NativeTerminalError::SessionDetached(session_id.to_string()))?;
        let mut session = handle.lock();
        if !session.surface_attached {
            return Err(NativeTerminalError::SessionDetached(session_id.to_string()));
        }
        let result = session.terminal.scroll_viewport(behavior);
        // Scrolling into compressed scrollback restores those pages; re-arm idle compression the
        // way other history reads do (`with_session_history`).
        session.snapshot_slot.mark_history_read();
        result
    }

    pub fn encode_input(
        &self,
        session_id: &str,
        input: &NativeTerminalInput,
    ) -> Result<Vec<u8>, NativeTerminalError> {
        validate_session_id(session_id)?;
        let mut sessions = self.sessions.lock();
        let handle = match sessions.get(session_id).cloned() {
            Some(handle) => handle,
            None => {
                let mut terminal = NativeTerminal::new(80, 24)?;
                let _ = terminal
                    .set_scrollback_limit_lines(Some(cached_terminal_preferences().scrollback));
                let (update_sender, _) = tokio::sync::watch::channel(());
                let render_coordinator = Arc::new(RenderScheduleCoordinator::new());
                let handle = Arc::new(Mutex::new(NativeTerminalSession {
                    terminal,
                    focused: false,
                    preedit: None,
                    layout: None,
                    logical_bounds: None,
                    cell_metrics: None,
                    stream_task: None,
                    pump_task: None,
                    pty_write_task: None,
                    is_remote: false,
                    remote_generation: None,
                    last_sequence: None,
                    daemon_epoch: 0,
                    pump_generation: 0,
                    active_attach_tuple: None,
                    attempt_generation: 0,
                    incarnation: None,
                    update_sender,
                    detach_sender: tokio::sync::watch::channel(()).0,
                    render_coordinator,
                    last_agent_activity: None,
                    last_provider_session: None,
                    last_agent_identity: None,
                    screen_agent: None,
                    last_scrollbar: None,
                    scrollbar_overlay: ScrollbarOverlayState::default(),
                    attention_frame: false,
                    agent_reports_own_state: false,
                    surface_attached: true,
                    bracketed_paste_seen: false,
                    output_stream_ended: false,
                    snapshot_slot: Arc::new(SnapshotSlot::new()),
                    pty_resized_at: None,
                    host_answers_vt_queries: false,
                    hidden_seq: None,
                    hidden_since: None,
                    hibernate_notify: Arc::new(tokio::sync::Notify::new()),
                }));
                sessions.insert(session_id.to_string(), Arc::clone(&handle));
                handle
            }
        };
        drop(sessions);
        let mut session = handle.lock();
        let bytes = input.encoded(&session.terminal)?;
        if !bytes.is_empty() {
            let _ = session
                .terminal
                .scroll_viewport(crate::native_terminal::ScrollViewport::Bottom);
            if let Ok(sb) = session.terminal.scrollbar() {
                session.scrollbar_overlay.metrics = Some(sb);
            }
            session.publish_frame();
        }
        Ok(bytes)
    }

    pub fn get_receipt<R: Runtime>(
        &self,
        _window: &Window<R>,
        session_id: &str,
    ) -> Result<NativeTerminalSurfaceReceipt, NativeTerminalError> {
        validate_session_id(session_id)?;
        let handle = self
            .session(session_id)
            .ok_or(NativeTerminalError::NoValue)?;
        let session = handle.lock();
        let layout = session.layout.ok_or(NativeTerminalError::NoValue)?;
        let cell_metrics = session.cell_metrics.ok_or(NativeTerminalError::NoValue)?;
        let (cursor_col, cursor_row) = session
            .terminal
            .cursor_position()
            .or_else(|_| {
                session
                    .snapshot_slot
                    .consume()
                    .map(|f| (f.input.snapshot.cursor.x, f.input.snapshot.cursor.y))
                    .ok_or(NativeTerminalError::NoValue)
            })
            .unwrap_or((0, 0));
        Ok(NativeTerminalSurfaceReceipt {
            presented: false,
            render_deferred: false,
            render_suspended: false,
            renderer_released: false,
            cols: layout.cols,
            rows: layout.rows,
            rebuilt_rows: 0,
            reused_rows: 0,
            cursor_col,
            cursor_row,
            cell_width_px: cell_metrics.width_px,
            cell_height_px: cell_metrics.height_px,
            effective_scale_factor: session.logical_bounds.map(|bounds| bounds.scale_factor),
        })
    }

    pub fn degraded_receipt(&self, session_id: &str) -> NativeTerminalSurfaceReceipt {
        let handle = self
            .sessions
            .try_lock()
            .and_then(|sessions| sessions.get(session_id).cloned());
        let session_info = handle
            .as_ref()
            .and_then(|handle| handle.try_lock())
            .map(|session| {
                let layout = session.layout;
                let cell_metrics = session.cell_metrics;
                let bounds = session.logical_bounds;
                let cursor = session.terminal.cursor_position().ok().or_else(|| {
                    session
                        .snapshot_slot
                        .consume()
                        .map(|f| (f.input.snapshot.cursor.x, f.input.snapshot.cursor.y))
                });
                (layout, cell_metrics, bounds, cursor)
            });

        let (layout, cell_metrics, bounds, cursor) =
            session_info.unwrap_or((None, None, None, None));
        let default_metrics = font_manager::derived_cell_metrics();
        let cell_metrics = cell_metrics.unwrap_or(default_metrics);
        let cols = layout.map(|l| l.cols).unwrap_or(80);
        let rows = layout.map(|l| l.rows).unwrap_or(24);
        let (cursor_col, cursor_row) = cursor.unwrap_or((0, 0));

        NativeTerminalSurfaceReceipt {
            presented: false,
            render_deferred: false,
            render_suspended: false,
            renderer_released: false,
            cols,
            rows,
            rebuilt_rows: 0,
            reused_rows: 0,
            cursor_col,
            cursor_row,
            cell_width_px: cell_metrics.width_px,
            cell_height_px: cell_metrics.height_px,
            effective_scale_factor: bounds.map(|b| b.scale_factor),
        }
    }

    pub fn render<R: Runtime>(
        &self,
        window: &Window<R>,
        request: NativeTerminalBoundsRequest,
    ) -> Result<NativeTerminalSurfaceReceipt, NativeTerminalError> {
        self.render_fenced(window, request, None)
    }

    pub fn render_fenced<R: Runtime>(
        &self,
        window: &Window<R>,
        mut request: NativeTerminalBoundsRequest,
        tuple: Option<&crate::daemon::protocol::PaneAttachTuple>,
    ) -> Result<NativeTerminalSurfaceReceipt, NativeTerminalError> {
        let session_id = request.session_id.clone();
        let label = window.label().to_string();
        let (scale_factor, cell_metrics, logical_bounds, layout, handle) = {
            // A pane that unmounted while its ResizeObserver callback was still in flight (rapid tab
            // switching) sends geometry for a session the compositor has already released. Rendering it
            // would rebuild a GPU surface for a pane nobody can see, so report the benign detached state
            // and let the caller drop the update.
            let mut hosts = self.lock_attached_hosts(&session_id)?;
            if tuple.is_some()
                && read_session(&self.sessions, &session_id, |session| {
                    session.active_attach_tuple.as_ref() == tuple
                }) != Some(true)
            {
                return Err(NativeTerminalError::SessionDetached(session_id));
            }
            let drives_size = is_size_driver(&hosts, &session_id, &label);
            let host = match viewer_host(&hosts, &session_id, &label).is_some() {
                true => {
                    viewer_host_mut(&mut hosts, &session_id, &label).expect("viewer host present")
                }
                false => {
                    let host = insert_viewer_host(
                        &mut hosts,
                        &session_id,
                        &label,
                        NativeTerminalSurfaceHost::new(window, request.bounds.scale_factor)?,
                    );
                    // Every window presenting a session is one of its viewers; the first one owns it.
                    crate::window_registry::record_viewer(window.app_handle(), &session_id, &label);
                    host
                }
            };
            request.bounds = host
                .active_presentation_geometry()
                .resolve(request.bounds)?;
            let scale_factor = request.bounds.scale_factor;
            let cell_metrics = font_manager::derived_cell_metrics_for_scale(scale_factor);
            let logical_bounds = request.bounds;
            // Only the size-driving viewer resizes the shared VT/PTY. Any other viewer keeps its own
            // surface size and presents the shared grid inside it (padded or clipped).
            let layout = if drives_size {
                self.prepare_session_layout(request, cell_metrics)?
            } else {
                let own = request.layout(cell_metrics)?;
                let shared = self.session_layout(&session_id).unwrap_or(own);
                SurfaceCompositionLayout {
                    physical_bounds: own.physical_bounds,
                    cols: shared.cols,
                    rows: shared.rows,
                }
            };
            let handle = self
                .session(&session_id)
                .ok_or(NativeTerminalError::NoValue)?;
            (scale_factor, cell_metrics, logical_bounds, layout, handle)
        };
        // Snapshot capture runs after releasing the global `hosts` mutex so unrelated panes
        // do not block on this session's VT lock.
        let render_input = {
            let session = handle.lock();
            // A pane learns that its geometry is on screen only through the receipt, and its
            // listener may have missed earlier ones; every bounds request asks for one more.
            session.snapshot_slot.request_presentation_receipt();
            session_render_snapshot(&session)?
        };

        let renderer_config = RendererConfig {
            cell_width_px: cell_metrics.width_px,
            cell_height_px: cell_metrics.height_px,
            device_scale_factor: if scale_factor.is_finite() && scale_factor > 0.0 {
                scale_factor as f32
            } else {
                1.0
            },
            theme: RendererTheme::from(cached_terminal_preferences().as_ref()),
        };
        let receipt = {
            let mut hosts = self.lock_attached_hosts(&session_id)?;
            if tuple.is_some()
                && read_session(&self.sessions, &session_id, |session| {
                    session.active_attach_tuple.as_ref() == tuple
                }) != Some(true)
            {
                return Err(NativeTerminalError::SessionDetached(session_id));
            }
            let host = viewer_host_mut(&mut hosts, &session_id, &label)
                .ok_or_else(|| NativeTerminalError::SessionDetached(session_id.clone()))?;
            host.update_config(renderer_config)?;
            host.layout = Some(layout);
            host.logical_bounds = Some(logical_bounds);
            host.update_viewport(Some(logical_bounds));

            host.render_snapshot(window, layout, &render_input)?
        };
        if receipt.render_deferred && !render_input.synchronized_output {
            let schedule_info = self.attached_render_target(&session_id);
            if let Some((coordinator, slot)) = schedule_info {
                if coordinator.schedule_render() {
                    let window = window.clone();
                    let hosts = Arc::clone(&self.hosts);
                    let session_id = session_id.clone();
                    let gpu_worker = Arc::clone(&self.gpu_worker);
                    defer_scheduled_render(
                        window,
                        hosts,
                        slot,
                        session_id,
                        coordinator,
                        gpu_worker,
                    );
                }
            }
        }
        self.rearm_dropped_direct_frame(window, &session_id, receipt);
        Ok(receipt)
    }

    pub fn set_focus<R: Runtime>(
        &self,
        window: &Window<R>,
        session_id: &str,
        focused: bool,
    ) -> Result<NativeTerminalSurfaceReceipt, NativeTerminalError> {
        self.render_current_with_focus(window, session_id, Some(focused), None)
    }

    pub fn render_current<R: Runtime>(
        &self,
        window: &Window<R>,
        session_id: &str,
    ) -> Result<NativeTerminalSurfaceReceipt, NativeTerminalError> {
        self.render_current_with_focus(window, session_id, None, None)
    }

    pub fn render_current_fenced<R: Runtime>(
        &self,
        window: &Window<R>,
        session_id: &str,
        tuple: Option<&crate::daemon::protocol::PaneAttachTuple>,
    ) -> Result<NativeTerminalSurfaceReceipt, NativeTerminalError> {
        self.render_current_with_focus(window, session_id, None, tuple)
    }

    fn render_current_with_focus<R: Runtime>(
        &self,
        window: &Window<R>,
        session_id: &str,
        focused: Option<bool>,
        tuple: Option<&crate::daemon::protocol::PaneAttachTuple>,
    ) -> Result<NativeTerminalSurfaceReceipt, NativeTerminalError> {
        validate_session_id(session_id)?;
        // Capture and publish the snapshot before acquiring the global `hosts` mutex so
        // unrelated panes do not block on this session's VT lock.
        let (layout, logical_bounds, cell_metrics, render_input) = {
            let handle = self
                .session(session_id)
                .ok_or_else(|| NativeTerminalError::SessionDetached(session_id.to_string()))?;
            let mut session = handle.lock();
            if !session.surface_attached {
                return Err(NativeTerminalError::SessionDetached(session_id.to_string()));
            }
            if tuple.is_some() && session.active_attach_tuple.as_ref() != tuple {
                return Err(NativeTerminalError::SessionDetached(session_id.to_string()));
            }
            if let Some(focused) = focused {
                session.focused = focused;
            }
            let layout = session.layout.ok_or(NativeTerminalError::NoValue)?;
            let logical_bounds = session.logical_bounds.ok_or(NativeTerminalError::NoValue)?;
            let cell_metrics = session.cell_metrics.ok_or(NativeTerminalError::NoValue)?;
            let render_input = session_render_snapshot(&session)?;
            session.snapshot_slot.request_presentation_receipt();
            // The native host defers this frame to the GPU worker, which paints whatever the
            // slot holds. Publishing the snapshot that was just computed is what makes the
            // deferred pass paint THIS frame instead of the last one the pump happened to leave.
            session.snapshot_slot.publish(
                layout,
                logical_bounds,
                render_input.clone(),
                session.active_attach_tuple.clone(),
                session.last_sequence,
            );
            (layout, logical_bounds, cell_metrics, render_input)
        };

        let mut hosts = self.lock_attached_hosts(session_id)?;
        if tuple.is_some()
            && read_session(&self.sessions, session_id, |session| {
                session.active_attach_tuple.as_ref() == tuple
            }) != Some(true)
        {
            return Err(NativeTerminalError::SessionDetached(session_id.to_string()));
        }
        let label = window.label().to_string();
        let drives_size = is_size_driver(&hosts, session_id, &label);
        if let Some(host) = viewer_host_mut(&mut hosts, session_id, &label) {
            let (layout, logical_bounds) = if drives_size {
                (layout, logical_bounds)
            } else {
                viewer_frame_geometry(host, layout, logical_bounds)
            };
            host.layout = Some(layout);
            host.logical_bounds = Some(logical_bounds);
            host.update_viewport(Some(logical_bounds));
            let receipt = host.render_snapshot(window, layout, &render_input)?;
            drop(hosts);
            if receipt.render_deferred && !render_input.synchronized_output {
                let schedule_info = self.attached_render_target(session_id);
                if let Some((coordinator, slot)) = schedule_info {
                    if coordinator.schedule_render() {
                        let window = window.clone();
                        let hosts = Arc::clone(&self.hosts);
                        let session_id = session_id.to_string();
                        let gpu_worker = Arc::clone(&self.gpu_worker);
                        defer_scheduled_render(
                            window,
                            hosts,
                            slot,
                            session_id,
                            coordinator,
                            gpu_worker,
                        );
                    }
                }
            }
            self.rearm_dropped_direct_frame(window, session_id, receipt);
            Ok(receipt)
        } else {
            Ok(NativeTerminalSurfaceReceipt::from_snapshot(
                layout,
                &render_input.snapshot,
                0,
                0,
                cell_metrics,
                Some(logical_bounds),
            ))
        }
    }

    fn rearm_dropped_direct_frame<R: Runtime>(
        &self,
        window: &Window<R>,
        session_id: &str,
        receipt: NativeTerminalSurfaceReceipt,
    ) {
        if receipt.presented || receipt.render_deferred || receipt.render_suspended {
            return;
        }
        let schedule_info = self.attached_render_target(session_id);
        if let Some((coordinator, slot)) = schedule_info {
            if coordinator.schedule_render() {
                let window = window.clone();
                let hosts = Arc::clone(&self.hosts);
                let session_id = session_id.to_string();
                let gpu_worker = Arc::clone(&self.gpu_worker);
                // All host/session guards are released. Wry can dispatch inline on the
                // main thread, so use the same deferred boundary as scheduled completion.
                defer_scheduled_render(window, hosts, slot, session_id, coordinator, gpu_worker);
            }
        }
    }

    pub fn set_preedit<R: Runtime>(
        &self,
        window: &Window<R>,
        session_id: &str,
        preedit: Option<String>,
    ) -> Result<NativeTerminalSurfaceReceipt, NativeTerminalError> {
        validate_session_id(session_id)?;
        let (render_coordinator, slot) = {
            let handle = self
                .session(session_id)
                .ok_or(NativeTerminalError::NoValue)?;
            let mut session = handle.lock();
            if preedit.as_ref().is_some_and(|p| !p.is_empty()) {
                let _ = session
                    .terminal
                    .scroll_viewport(crate::native_terminal::ScrollViewport::Bottom);
                if let Ok(sb) = session.terminal.scrollbar() {
                    session.scrollbar_overlay.metrics = Some(sb);
                }
            }
            if session.preedit != preedit {
                session.preedit = preedit;
            }
            session.publish_frame();
            (
                Arc::clone(&session.render_coordinator),
                Arc::clone(&session.snapshot_slot),
            )
        };

        if render_coordinator.schedule_render() {
            dispatch_scheduled_render(
                window.clone(),
                Arc::clone(&self.hosts),
                slot,
                session_id.to_string(),
                render_coordinator,
                Arc::clone(&self.gpu_worker),
            );
        }

        self.get_receipt(window, session_id)
    }
}

/// True when a write failure came from the interactive connection being busy
/// (see `DaemonClient::send_interactive_request`), which is worth a bounded retry.
fn is_busy_error(error: &crate::ipc::IpcError) -> bool {
    error
        .details
        .as_ref()
        .and_then(|details| details.get("kind"))
        .and_then(|kind| kind.as_str())
        == Some("busy")
}

struct NativeTerminalSurfaceHost {
    frame_target: HostFrameTarget,
    layout: Option<SurfaceCompositionLayout>,
    logical_bounds: Option<LogicalBounds>,
    presentation_slot: Option<std::sync::Weak<SnapshotSlot>>,
}

// Only the native frame target is substituted in headless host tests. Session ownership,
// host-map guards, direct execution and scheduled completion are not substituted.
enum HostFrameTarget {
    Native(NativeSurfaceFrameTarget),
    #[cfg(test)]
    Injected(tests::InjectedFrameTarget),
}

impl NativeTerminalSurfaceHost {
    fn new<R: Runtime>(window: &Window<R>, scale_factor: f64) -> Result<Self, NativeTerminalError> {
        Ok(Self {
            frame_target: HostFrameTarget::Native(NativeSurfaceFrameTarget::new(
                window,
                scale_factor,
            )?),
            layout: None,
            logical_bounds: None,
            presentation_slot: None,
        })
    }

    fn active_presentation_generation(&self) -> Option<u64> {
        let slot = self.presentation_slot.as_ref()?.upgrade()?;
        let frame = slot.consume()?;
        slot.is_attached_with_epoch(frame.attachment_epoch)
            .then_some(frame.generation)
    }

    fn active_presentation_epoch(&self) -> Option<u64> {
        let slot = self.presentation_slot.as_ref()?.upgrade()?;
        let frame = slot.consume()?;
        slot.is_attached_with_epoch(frame.attachment_epoch)
            .then_some(frame.attachment_epoch)
    }

    /// Presentation geometry of the active frame target; injected test targets use the
    /// default (identity) presentation so headless harnesses keep raw webview density.
    fn active_presentation_geometry(&self) -> SurfacePresentationGeometry {
        match &self.frame_target {
            HostFrameTarget::Native(native) => native.presentation_geometry(),
            #[cfg(test)]
            HostFrameTarget::Injected(_) => SurfacePresentationGeometry::Default,
        }
    }

    fn descriptor(&self) -> PlatformCompositorDescriptor {
        match &self.frame_target {
            HostFrameTarget::Native(target) => target.descriptor(),
            #[cfg(test)]
            HostFrameTarget::Injected(_) => PlatformCompositorDescriptor::active_for_platform(),
        }
    }

    fn update_viewport(&self, bounds: Option<LogicalBounds>) {
        match &self.frame_target {
            HostFrameTarget::Native(target) => target.update_viewport(bounds),
            #[cfg(test)]
            HostFrameTarget::Injected(_) => {}
        }
    }

    fn finish_presentation<R: Runtime>(&mut self, window: &Window<R>) {
        match &mut self.frame_target {
            HostFrameTarget::Native(target) => target.finish_presentation(window),
            #[cfg(test)]
            HostFrameTarget::Injected(_) => {}
        }
    }

    fn update_config(&mut self, config: RendererConfig) -> Result<(), NativeTerminalError> {
        config.validate()?;
        match &mut self.frame_target {
            HostFrameTarget::Native(target) => {
                target.cell_metrics = CellMetrics {
                    width_px: config.cell_width_px,
                    height_px: config.cell_height_px,
                };
                Ok(())
            }
            #[cfg(test)]
            HostFrameTarget::Injected(target) => {
                target.cell_metrics = CellMetrics {
                    width_px: config.cell_width_px,
                    height_px: config.cell_height_px,
                };
                Ok(())
            }
        }
    }

    fn render_snapshot<R: Runtime>(
        &mut self,
        _window: &Window<R>,
        layout: SurfaceCompositionLayout,
        input: &SessionRenderInput,
    ) -> Result<NativeTerminalSurfaceReceipt, NativeTerminalError> {
        let snapshot: &RenderSnapshot = &input.snapshot;
        #[cfg(test)]
        RENDER_SNAPSHOT_CALL_COUNT.fetch_add(1, Ordering::SeqCst);
        if input.synchronized_output {
            let cell_metrics = match &self.frame_target {
                HostFrameTarget::Native(target) => target.cell_metrics,
                #[cfg(test)]
                HostFrameTarget::Injected(target) => target.cell_metrics,
            };
            return Ok(NativeTerminalSurfaceReceipt {
                render_deferred: true,
                ..NativeTerminalSurfaceReceipt::from_snapshot(
                    layout,
                    snapshot,
                    0,
                    0,
                    cell_metrics,
                    self.logical_bounds,
                )
            });
        }
        match &mut self.frame_target {
            HostFrameTarget::Native(target) => {
                let cell_metrics = target.cell_metrics;
                Ok(NativeTerminalSurfaceReceipt {
                    render_deferred: true,
                    ..NativeTerminalSurfaceReceipt::from_snapshot(
                        layout,
                        snapshot,
                        0,
                        0,
                        cell_metrics,
                        self.logical_bounds,
                    )
                })
            }
            #[cfg(test)]
            HostFrameTarget::Injected(target) => {
                if target.defer_direct {
                    let cell_metrics = target.cell_metrics;
                    return Ok(NativeTerminalSurfaceReceipt {
                        render_deferred: true,
                        ..NativeTerminalSurfaceReceipt::from_snapshot(
                            layout,
                            snapshot,
                            0,
                            0,
                            cell_metrics,
                            self.logical_bounds,
                        )
                    });
                }
                target.render_snapshot(layout, snapshot)
            }
        }
    }
}

// v30 test seam: mirrors the native acquisition/reconfigure/drop sequence for injected frame
// targets; the production path classifies the real `wgpu::CurrentSurfaceTexture` inline.
#[cfg(test)]
enum SimulatedAcquisition {
    Frame,
    NeedsReconfigure,
    Dropped,
    Occluded,
    Fatal,
}

#[cfg(test)]
fn acquire_surface_frame(
    mut acquire: impl FnMut() -> SimulatedAcquisition,
    reconfigure: impl FnOnce() -> Result<(), NativeTerminalError>,
) -> Result<(Option<()>, bool), NativeTerminalError> {
    let outcome = match acquire() {
        SimulatedAcquisition::NeedsReconfigure => {
            reconfigure()?;
            acquire()
        }
        outcome => outcome,
    };
    Ok(match outcome {
        SimulatedAcquisition::Frame => (Some(()), false),
        SimulatedAcquisition::Dropped => (None, false),
        SimulatedAcquisition::Occluded => (None, true),
        SimulatedAcquisition::Fatal => return Err(NativeTerminalError::OutOfMemory),
        SimulatedAcquisition::NeedsReconfigure => {
            unreachable!("reconfigure already applied before final acquisition")
        }
    })
}

/// GPU-owned half of a native frame target: exactly the state the render pass touches, and
/// nothing that talks to the window server. Split out so the render pass can move to a GPU worker
/// thread while the child view stays on the UI thread, where the platform requires it.
struct GpuLeg {
    surface: wgpu::Surface<'static>,
    renderer: Option<NativeTerminalRenderer>,
    initial_config: RendererConfig,
    format: wgpu::TextureFormat,
    size: PhysicalSize<u32>,
    /// Set when the renderer was dropped on suspension, so the next build is logged as a rebuild.
    renderer_released: bool,
}

/// Whether an agent-state report reaches the reducer at all.
///
/// A repeat is suppressed so a steady agent does not stream the same state out of every frame, but
/// three things make a report news even when the activity is unchanged: an explicit snapshot, a
/// rotated conversation id (`/new`), and a corrected identity. The last one is the reason this is
/// a function rather than an inline expression - a reloaded pane reports the same idle state under
/// the right name, and suppression there would leave the stale name in place for the session's
/// whole life.
fn agent_state_report_is_news(
    is_snapshot: bool,
    repeats: bool,
    provider_rotated: bool,
    agent_changed: bool,
) -> bool {
    !(!is_snapshot && repeats && !provider_rotated && !agent_changed)
}

/// An occluded (suspended) surface presents nothing until visibility returns, so its renderer's
/// GPU resources are released; a plain dropped frame keeps them because it retries immediately.
fn release_renderer_on_suspend(render_suspended: bool) -> bool {
    render_suspended
}

/// Makes sure a renderer exists for this frame, building it when absent.
///
/// A renderer released on suspension is rebuilt only once `probe_suspended` (one acquisition on
/// the still-configured surface) reports the surface visible again. Otherwise every output frame
/// of an occluded pane would rebuild pipelines and glyph atlas only to drop them again. Returns
/// `true` when the surface is still suspended and no renderer was built.
fn prepare_renderer<R>(
    renderer: &mut Option<R>,
    released_on_suspend: bool,
    probe_suspended: impl FnOnce() -> Result<bool, NativeTerminalError>,
    build: impl FnOnce() -> Result<R, NativeTerminalError>,
) -> Result<bool, NativeTerminalError> {
    if renderer.is_some() {
        return Ok(false);
    }
    if released_on_suspend && probe_suspended()? {
        return Ok(true);
    }
    *renderer = Some(build()?);
    Ok(false)
}

/// Native WGPU surface, platform compositor child view, and renderer.
///
/// # Drop Order Invariant
///
/// In Rust, struct fields are dropped in top-to-bottom declaration order.
/// 1. `leg` (which owns `surface`) MUST drop before `target`: the WGPU `Surface` and its internal
///    Metal layer must be destroyed while the native child NSView (`target`) is still valid and
///    parented.
/// 2. `target` drops after: unparents (`removeFromSuperview`) and releases the child NSView.
/// 3. The renderer inside `leg` drops with it: GPU device, pipelines, and glyph atlas.
///
/// Safe asynchronous retirement discharges this obligation without blocking the UI thread:
/// if `leg` is currently lent to a worker thread, `target` is retained in the retirement slot
/// and dropped strictly after the worker returns and drops `leg`.
type MainThreadDispatcher = Arc<dyn Fn(Box<dyn FnOnce() + Send>) + Send + Sync>;

struct NativeSurfaceFrameTarget {
    leg: LentSlot<GpuLeg>,
    cell_metrics: CellMetrics,
    target: Option<PlatformCompositorTarget>,
    main_dispatcher: MainThreadDispatcher,
}

impl Drop for NativeSurfaceFrameTarget {
    fn drop(&mut self) {
        if let Some(target) = self.target.take() {
            let dispatcher = Arc::clone(&self.main_dispatcher);
            self.leg.retire_with(move || {
                // Leg (and its wgpu::Surface) has dropped on the GPU worker thread.
                // Now drop the native target strictly on the UI main thread.
                dispatcher(Box::new(move || {
                    drop(target);
                }));
            });
        }
    }
}

impl NativeSurfaceFrameTarget {
    fn new<R: Runtime>(window: &Window<R>, scale_factor: f64) -> Result<Self, NativeTerminalError> {
        let target = PlatformCompositorTarget::new(window)?;
        let descriptor = target.descriptor();
        descriptor.validate_desktop_composition()?;

        let window_clone = window.clone();
        let main_dispatcher: MainThreadDispatcher = Arc::new(move |task| {
            if dispatch_render_on_main_thread(&window_clone, task).is_err() {
                tracing::warn!(
                    "Failed to dispatch native target drop to main thread during shutdown"
                );
            }
        });

        let scale = if scale_factor.is_finite() && scale_factor > 0.0 {
            scale_factor as f32
        } else {
            1.0
        };
        let cell_metrics = font_manager::derived_cell_metrics_for_scale(scale as f64);
        let initial_config = RendererConfig {
            cell_width_px: cell_metrics.width_px,
            cell_height_px: cell_metrics.height_px,
            device_scale_factor: scale,
            theme: RendererTheme::from(cached_terminal_preferences().as_ref()),
        };
        initial_config.validate()?;
        // AppKit surface creation inspects the NSView and must remain on the UI thread.
        // Adapter/device requests and all surface configuration happen on the GPU worker.
        let instance = super::renderer::gpu_context::GpuContext::shared_surface_instance();
        let surface = match target.surface_layer_ptr() {
            #[cfg(target_os = "macos")]
            Some(layer_ptr) => unsafe {
                // The layer pointer stays valid for the whole surface lifetime: the target
                // holding it is dropped strictly after this surface (drop-order invariant).
                instance
                    .create_surface_unsafe(wgpu::SurfaceTargetUnsafe::CoreAnimationLayer(layer_ptr))
            },
            #[cfg(not(target_os = "macos"))]
            // `PlatformCompositorTarget::surface_layer_ptr` returns `None` on every non-macOS
            // target (platform/mod.rs:130-137), so this arm cannot be reached. It exists only to
            // keep the match exhaustive; off macOS the `None` arm below is the only live path.
            Some(_) => unreachable!(
                "surface_layer_ptr returns Some only on macOS (platform/mod.rs:130-137)"
            ),
            None => instance.create_surface(target.surface_target()),
        }
        .map_err(|error| {
            NativeTerminalError::GpuPipelineError(format!("Surface create error: {error}"))
        })?;
        Ok(Self {
            leg: LentSlot::new(GpuLeg {
                surface,
                renderer: None,
                initial_config,
                format: wgpu::TextureFormat::Bgra8Unorm,
                size: PhysicalSize::new(0, 0),
                renderer_released: false,
            }),
            cell_metrics: CellMetrics {
                width_px: cell_metrics.width_px,
                height_px: cell_metrics.height_px,
            },
            target: Some(target),
            main_dispatcher,
        })
    }

    fn descriptor(&self) -> PlatformCompositorDescriptor {
        self.target
            .as_ref()
            .map(|t| t.descriptor())
            .unwrap_or_else(PlatformCompositorDescriptor::active_for_platform)
    }

    fn presentation_geometry(&self) -> SurfacePresentationGeometry {
        self.target
            .as_ref()
            .map(|t| t.presentation_geometry())
            .unwrap_or(SurfacePresentationGeometry::Default)
    }

    fn update_viewport(&self, bounds: Option<LogicalBounds>) {
        if let Some(target) = &self.target {
            target.update_viewport(bounds);
        }
    }

    // Runs only when a frame was actually presented: the no-frame path returns a receipt with
    // `presented` unset and must not touch AppKit, or a suspended surface would be revealed.
    fn finish_presentation<R: Runtime>(&mut self, window: &Window<R>) {
        #[cfg(feature = "local-split-qa")]
        if crate::ipc::qa_barrier::active_channel().is_some() {
            let has_target = self.target.is_some();
            let target_kind = self.target.as_ref().map(|t| t.descriptor().target_kind);
            eprintln!(
                "[native_qa_predicates] stage=finish_presentation has_target={has_target} kind={target_kind:?}"
            );
        }
        if let Some(target) = &mut self.target {
            target.reveal_after_present();
            target.restore_first_responder(window);
        }
    }
}

impl GpuLeg {
    fn render_snapshot(
        &mut self,
        _gpu: &GpuThread,
        logical_bounds: Option<LogicalBounds>,
        layout: SurfaceCompositionLayout,
        input: &SessionRenderInput,
        _session_id: &str,
        _frame_generation: u64,
    ) -> Result<NativeTerminalSurfaceReceipt, NativeTerminalError> {
        let snapshot: &RenderSnapshot = &input.snapshot;
        let was_released = self.renderer.is_none() && self.renderer_released;
        let initial_config = self.initial_config;
        let surface = &self.surface;
        let still_suspended = prepare_renderer(
            &mut self.renderer,
            self.renderer_released,
            || match surface.get_current_texture() {
                // A drawable is available: the surface is visible again. The probe frame is
                // discarded unpresented; the rebuilt renderer reconfigures and acquires anew.
                wgpu::CurrentSurfaceTexture::Success(_)
                | wgpu::CurrentSurfaceTexture::Suboptimal(_)
                | wgpu::CurrentSurfaceTexture::Lost
                | wgpu::CurrentSurfaceTexture::Outdated => Ok(false),
                ref other => Ok(classify_surface_error(other)? == SurfaceFrameAction::Suspend),
            },
            || NativeTerminalRenderer::with_shared_surface_gpu(initial_config),
        )?;
        if still_suspended {
            let mut receipt = NativeTerminalSurfaceReceipt::from_snapshot(
                layout,
                snapshot,
                0,
                0,
                CellMetrics {
                    width_px: self.initial_config.cell_width_px,
                    height_px: self.initial_config.cell_height_px,
                },
                logical_bounds,
            );
            receipt.render_suspended = true;
            return Ok(receipt);
        }
        if was_released {
            self.renderer_released = false;
            tracing::debug!(
                session_id = _session_id,
                "native terminal renderer rebuilt after suspension"
            );
        }
        let renderer = self.renderer.as_mut().expect("GPU renderer initialized");
        if let Some(bounds) = logical_bounds {
            let scale_factor = bounds.scale_factor;
            let cell_metrics = font_manager::derived_cell_metrics_for_scale(scale_factor);
            let renderer_config = RendererConfig {
                cell_width_px: cell_metrics.width_px,
                cell_height_px: cell_metrics.height_px,
                device_scale_factor: if scale_factor.is_finite() && scale_factor > 0.0 {
                    scale_factor as f32
                } else {
                    1.0
                },
                theme: RendererTheme::from(cached_terminal_preferences().as_ref()),
            };
            renderer.update_config(renderer_config)?;
        }
        let surface_size =
            PhysicalSize::new(layout.physical_bounds.width, layout.physical_bounds.height);
        if surface_size != self.size {
            self.format = renderer.configure_surface(
                &self.surface,
                surface_size.width,
                surface_size.height,
            )?;
            self.size = surface_size;
        }

        let local_viewport = PhysicalBounds {
            x: 0,
            y: 0,
            width: surface_size.width,
            height: surface_size.height,
        };

        let mut render_suspended = false;
        let (frame, _texture_outcome) = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(frame) => (Some(frame), "Success"),
            wgpu::CurrentSurfaceTexture::Suboptimal(frame) => (Some(frame), "Suboptimal"),
            wgpu::CurrentSurfaceTexture::Lost | wgpu::CurrentSurfaceTexture::Outdated => {
                self.format = renderer.configure_surface(
                    &self.surface,
                    surface_size.width,
                    surface_size.height,
                )?;
                match self.surface.get_current_texture() {
                    wgpu::CurrentSurfaceTexture::Success(frame) => {
                        (Some(frame), "ReconfigureSuccess")
                    }
                    wgpu::CurrentSurfaceTexture::Suboptimal(frame) => {
                        (Some(frame), "ReconfigureSuboptimal")
                    }
                    ref other => match classify_surface_error(other)? {
                        SurfaceFrameAction::Retry => (None, "ReconfigureRetry"),
                        SurfaceFrameAction::Suspend => {
                            render_suspended = true;
                            (None, "ReconfigureSuspend")
                        }
                    },
                }
            }
            ref other => match classify_surface_error(other)? {
                SurfaceFrameAction::Retry => (None, "Retry"),
                SurfaceFrameAction::Suspend => {
                    render_suspended = true;
                    (None, "Suspend")
                }
            },
        };
        let cell_metrics = CellMetrics {
            width_px: renderer.config().cell_width_px,
            height_px: renderer.config().cell_height_px,
        };
        let Some(frame) = frame else {
            #[cfg(feature = "local-split-qa")]
            if crate::ipc::qa_barrier::active_channel().is_some() && _frame_generation <= 5 {
                eprintln!(
                    "[native_qa_predicates] session={_session_id} gen={_frame_generation} stage=gpu_texture outcome={_texture_outcome} presented=false suspended={render_suspended}"
                );
            }
            let mut receipt = NativeTerminalSurfaceReceipt::from_snapshot(
                layout,
                snapshot,
                0,
                0,
                cell_metrics,
                logical_bounds,
            );
            receipt.render_suspended = render_suspended;
            if release_renderer_on_suspend(render_suspended) {
                // Keep the latest config so the rebuilt renderer starts where this one stopped.
                self.initial_config = *renderer.config();
                self.renderer = None;
                // Forces the size check to reconfigure the surface with the rebuilt renderer.
                self.size = PhysicalSize::new(0, 0);
                self.renderer_released = true;
                receipt.renderer_released = true;
                tracing::debug!(
                    session_id = _session_id,
                    "native terminal renderer_released on suspension"
                );
            }
            return Ok(receipt);
        };
        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let (rebuilt_rows, reused_rows) = renderer.render_to_surface_viewport(
            snapshot,
            input.selection.as_ref(),
            super::renderer::implementation::SurfaceViewportOptions {
                view: &view,
                width: surface_size.width,
                height: surface_size.height,
                format: self.format,
                viewport: local_viewport,
                scrollbar_overlay: input.scrollbar_overlay.as_ref(),
                attention_frame: input.attention_frame,
            },
        )?;
        renderer.present(frame);
        #[cfg(feature = "local-split-qa")]
        if crate::ipc::qa_barrier::active_channel().is_some() && _frame_generation <= 5 {
            eprintln!(
                "[native_qa_predicates] session={_session_id} gen={_frame_generation} stage=gpu_texture outcome={_texture_outcome} presented=true suspended=false"
            );
        }
        Ok(NativeTerminalSurfaceReceipt {
            presented: true,
            ..NativeTerminalSurfaceReceipt::from_snapshot(
                layout,
                snapshot,
                rebuilt_rows,
                reused_rows,
                cell_metrics,
                logical_bounds,
            )
        })
    }
}

#[cfg(test)]
impl NativeTerminalSurfaceHostState {
    fn render_snapshot_for_session(
        &self,
        session_id: &str,
    ) -> Result<Option<SessionRenderInput>, NativeTerminalError> {
        validate_session_id(session_id)?;
        let Some(handle) = self.session(session_id) else {
            return Ok(None);
        };
        let render_input = session_render_snapshot(&handle.lock());
        render_input.map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_settled_daemon_identities_are_authoritative() {
        use crate::daemon::protocol::AgentStateOrigin as O;
        assert!(agent_identity_is_authoritative(
            O::ProcessObserved,
            Some("codex")
        ));
        assert!(agent_identity_is_authoritative(
            O::ProcessReleased,
            Some("claude")
        ));
        assert!(agent_identity_is_authoritative(
            O::ProcessDiscovered,
            Some("kimi")
        ));
        assert!(agent_identity_is_authoritative(O::Agent, Some("claude")));
        // An engine names its container, not the agent on top of it.
        assert!(!agent_identity_is_authoritative(O::Agent, Some("omo")));
        assert!(!agent_identity_is_authoritative(
            O::ProcessReleased,
            Some("pi")
        ));
        assert!(agent_identity_is_authoritative(
            O::ProcessObserved,
            Some("omo")
        ));
        // An OSC 7501 app name is the program's own free text.
        assert!(!agent_identity_is_authoritative(
            O::Protocol,
            Some("claude")
        ));
        assert!(!agent_identity_is_authoritative(
            O::ManualReset,
            Some("claude")
        ));
        assert!(!agent_identity_is_authoritative(O::Agent, None));
        assert!(!agent_identity_is_authoritative(O::Agent, Some("  ")));
    }

    #[test]
    fn suspended_surface_releases_the_renderer() {
        assert!(release_renderer_on_suspend(true));
    }

    #[test]
    fn visible_or_dropped_frame_keeps_the_renderer() {
        assert!(!release_renderer_on_suspend(false));
    }

    #[test]
    fn an_identity_correction_is_forwarded_at_unchanged_activity() {
        // The reloaded pane's report: same `idle` as before, new name. Suppression here would keep
        // the stale name for the session's life, so identity alone must count as news.
        assert!(agent_state_report_is_news(false, true, false, true));
    }

    #[test]
    fn a_plain_repeat_stays_suppressed() {
        // Suppression is the narrow case: not a snapshot, the same activity, the same conversation,
        // the same name. Anything else - including a new activity - is news.
        assert!(!agent_state_report_is_news(false, true, false, false));
        assert!(agent_state_report_is_news(false, false, false, false));
    }

    #[test]
    fn a_snapshot_or_a_rotated_conversation_is_always_forwarded() {
        assert!(agent_state_report_is_news(true, true, false, false));
        assert!(agent_state_report_is_news(false, true, true, false));
    }

    #[test]
    fn occluded_output_frames_do_not_rebuild_a_released_renderer() {
        // Mirrors GpuLeg::render_snapshot: prepare the renderer (probing first when it was
        // released on suspension), then acquire; a suspended acquisition releases it.
        // Per output frame: is the surface occluded?
        let frames = [false, true, true, true, true, false, false];
        let mut renderer: Option<()> = None;
        let mut released = false;
        let (mut builds, mut releases, mut presented) = (0, 0, 0);
        for occluded in frames {
            let still_suspended = prepare_renderer(
                &mut renderer,
                released,
                // The probe acquires on the still-configured surface, so it sees the same
                // visibility as this frame's acquisition.
                || Ok(occluded),
                || {
                    builds += 1;
                    Ok(())
                },
            )
            .unwrap();
            if still_suspended {
                assert!(
                    renderer.is_none(),
                    "a suspended probe must not build the renderer"
                );
                continue;
            }
            released = false;
            let (frame, render_suspended) = acquire_surface_frame(
                || {
                    if occluded {
                        SimulatedAcquisition::Occluded
                    } else {
                        SimulatedAcquisition::Frame
                    }
                },
                || Ok(()),
            )
            .unwrap();
            if frame.is_some() {
                presented += 1;
            } else if release_renderer_on_suspend(render_suspended) {
                renderer = None;
                released = true;
                releases += 1;
            }
        }
        assert_eq!(releases, 1, "occlusion releases the renderer once");
        assert_eq!(
            builds, 2,
            "one initial build and one rebuild on unocclusion"
        );
        assert_eq!(presented, 3);
        assert!(renderer.is_some());
    }

    #[test]
    fn dom_overlay_input_ownership_is_shared_across_host_state_clones() {
        // The macOS wheel monitor holds a clone of this state, so a per-clone copy of
        // the flag would never observe the frontend's overlay transitions.
        let state = NativeTerminalSurfaceHostState::default();
        assert!(!state.dom_overlay_owns_input());
        let monitor_clone = state.clone();
        state.set_dom_overlay_owns_input(true);
        assert!(monitor_clone.dom_overlay_owns_input());
        monitor_clone.set_dom_overlay_owns_input(false);
        assert!(!state.dom_overlay_owns_input());
    }

    #[tokio::test]
    async fn retired_replay_bottom_lock_preserves_new_generation_viewport() {
        let state = NativeTerminalSurfaceHostState::default();
        let id = "retired-bottom-lock";
        let (_tx, messages) = tokio::sync::mpsc::channel(1);
        state
            .attach_daemon_attachment::<tauri::Wry>(
                id,
                DaemonAttachment {
                    session_id: id.into(),
                    epoch: 1,
                    start_sequence: Some(1),
                    end_sequence: Some(1),
                    gap: None,
                    history: bytes::Bytes::from("history\r\n".repeat(100)),
                    history_segments: Vec::new(),
                    pty_cols: None,
                    pty_rows: None,
                    remote_generation: None,
                    vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
                    messages,
                    stream_task: tokio::spawn(std::future::pending()),
                },
                None,
            )
            .unwrap();
        let handle = state.test_session(id);
        let mut session = handle.lock();
        let retired = session.pump_generation;
        session.pump_generation += 1;
        let current = session.pump_generation;
        let slot = Arc::clone(&session.snapshot_slot);
        session
            .terminal
            .scroll_viewport(crate::native_terminal::ScrollViewport::Top)
            .unwrap();
        let before = session.terminal.scrollbar().unwrap();
        assert!(before.total > before.len);
        drop(session);
        lock_replay_to_bottom(&state.sessions, id, (retired, &slot));
        assert_eq!(
            handle.lock().terminal.scrollbar().unwrap().offset,
            before.offset
        );
        lock_replay_to_bottom(&state.sessions, id, (current, &slot));
        let after = handle.lock().terminal.scrollbar().unwrap();
        assert_eq!(after.offset, after.total.saturating_sub(after.len));
    }

    #[test]
    fn wheel_sized_scroll_survives_the_render_it_triggers() {
        // One wheel notch is one row (`scroll::macos_wheel_scroll_rows`), and the wheel path
        // renders immediately after scrolling. A layout pass must not read that one-row move
        // as "still at the bottom" and snap it back, or the pane looks deaf to the wheel.
        let state = NativeTerminalSurfaceHostState::default();
        let session_id = "wheel-scroll-survives-render";
        let cell_metrics = font_manager::derived_cell_metrics();
        let request = NativeTerminalBoundsRequest {
            session_id: session_id.to_string(),
            bounds: LogicalBounds {
                x: 0.0,
                y: 0.0,
                width: 400.0,
                height: 240.0,
                scale_factor: 1.0,
            },
        };
        state
            .prepare_session_layout(request.clone(), cell_metrics)
            .expect("create initial grid");
        let history = "history\r\n".repeat(100);
        state
            .with_session_terminal(session_id, |term| term.feed_str(&history))
            .expect("fill scrollback");
        state
            .with_session_terminal(session_id, |term| {
                term.scroll_viewport(crate::native_terminal::ScrollViewport::Bottom)
            })
            .expect("start at the tail");

        // Land exactly one row above the tail: that is the band the tolerance covered.
        let tail = state
            .with_session_terminal(session_id, |term| term.scrollbar())
            .expect("read scrollbar");
        let max_offset = tail.total.saturating_sub(tail.len);
        assert!(
            max_offset > 2,
            "the fixture needs scrollback to scroll within"
        );
        state
            .scroll_attached_terminal(
                session_id,
                crate::native_terminal::ScrollViewport::Row((max_offset - 1) as usize),
            )
            .expect("one row above the tail");
        let scrolled = state
            .with_session_terminal(session_id, |term| term.scrollbar())
            .expect("read scrollbar");
        assert_eq!(
            scrolled.offset,
            max_offset - 1,
            "the fixture must sit one row above the tail"
        );

        state
            .prepare_session_layout(request, cell_metrics)
            .expect("render after the wheel");
        let after = state
            .with_session_terminal(session_id, |term| term.scrollbar())
            .expect("read scrollbar");
        assert_eq!(
            after.offset, scrolled.offset,
            "a same-size render must not move the viewport the user scrolled to"
        );
        state.teardown();
    }

    #[test]
    fn retired_pump_cannot_end_recreated_session_with_same_generation() {
        let state = NativeTerminalSurfaceHostState::default();
        let id = "recreated-pump-owner";
        state.attach_test_session_for_liveness(id, 1, None).unwrap();
        let retired = state.test_session(id);
        let generation = retired.lock().pump_generation;
        let slot = Arc::clone(&retired.lock().snapshot_slot);
        state.close_session(id);
        state.attach_test_session_for_liveness(id, 1, None).unwrap();
        let current = state.test_session(id);
        assert!(!Arc::ptr_eq(&retired, &current));
        assert_eq!(current.lock().pump_generation, generation);

        // Reproduce an old pump that already left its await before close aborted it.
        // Its remaining synchronous branch must not resolve a new lifetime by id.
        let applied = with_session_owned_by(&state.sessions, id, (generation, &slot), |session| {
            session.output_stream_ended = true;
        });
        let ended = current.lock().output_stream_ended;
        state.close_session(id);
        assert!(
            applied.is_none(),
            "retired pump mutated the recreated session"
        );
        assert!(!ended, "new session inherited the retired stream end");
    }

    #[test]
    fn current_pump_can_end_recreated_session_with_same_generation() {
        let state = NativeTerminalSurfaceHostState::default();
        let id = "current-recreated-pump";
        state.attach_test_session_for_liveness(id, 1, None).unwrap();
        state.close_session(id);
        state.attach_test_session_for_liveness(id, 1, None).unwrap();
        let current = state.test_session(id);
        let generation = current.lock().pump_generation;
        let slot = Arc::clone(&current.lock().snapshot_slot);

        let applied = with_session_owned_by(&state.sessions, id, (generation, &slot), |session| {
            session.output_stream_ended = true;
        });
        let ended = current.lock().output_stream_ended;
        state.close_session(id);
        assert!(applied.is_some(), "current pump lost its session ownership");
        assert!(ended, "current stream end was discarded");
    }

    #[test]
    fn input_on_another_session_completes_during_pump_mutation() {
        let state = NativeTerminalSurfaceHostState::default();
        state
            .attach_test_session_for_liveness("pump-a", 1, None)
            .unwrap();
        state
            .attach_test_session_for_liveness("input-b", 1, None)
            .unwrap();
        let handle = state.test_session("pump-a");
        let generation = handle.lock().pump_generation;
        let slot = Arc::clone(&handle.lock().snapshot_slot);
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let pump_state = state.clone();
        let pump = std::thread::spawn(move || {
            with_session_owned_by(
                &pump_state.sessions,
                "pump-a",
                (generation, &slot),
                |session| {
                    entered_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    session.terminal.feed(b"output").unwrap();
                },
            )
        });
        let bound = std::time::Duration::from_secs(5);
        let entered = entered_rx.recv_timeout(bound);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let input_state = state.clone();
        let input = std::thread::spawn(move || {
            let result = input_state
                .encode_attached_input("input-b", &NativeTerminalInput::Text { text: "b".into() });
            done_tx.send(result).unwrap();
        });
        let result = done_rx.recv_timeout(bound);
        // Release and join both workers before asserting, including the failing mutation.
        let released = release_tx.send(());
        let pumped = pump.join();
        let encoded = input.join();
        entered.expect("pump must enter its session mutation");
        released.unwrap();
        assert_eq!(pumped.unwrap(), Some(()));
        encoded.unwrap();
        assert_eq!(
            result
                .expect("input must not wait on another session's pump")
                .unwrap(),
            b"b"
        );
    }

    #[test]
    fn input_on_session_b_completes_while_session_a_lock_is_held() {
        let state = NativeTerminalSurfaceHostState::default();
        state
            .attach_test_session_for_liveness("lock-a", 1, None)
            .unwrap();
        state
            .attach_test_session_for_liveness("lock-b", 1, None)
            .unwrap();
        let session_a = state.test_session("lock-a");
        let held_a = session_a.lock();

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker = state.clone();
        let input = std::thread::spawn(move || {
            let bytes = worker
                .encode_attached_input("lock-b", &NativeTerminalInput::Text { text: "b".into() });
            done_tx.send(bytes).unwrap();
        });

        // A stays locked until B's result arrives, so B can only answer if it never waits on A.
        let bytes = done_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("input on session B must not wait on session A's lock")
            .expect("encode input for session B");
        assert_eq!(bytes, b"b");
        drop(held_a);
        input.join().unwrap();
    }

    #[test]
    fn session_a_lock_does_not_hold_the_sessions_map() {
        let state = NativeTerminalSurfaceHostState::default();
        state
            .attach_test_session_for_liveness("map-a", 1, None)
            .unwrap();
        let session_a = state.test_session("map-a");
        let _held_a = session_a.lock();
        assert!(
            state.sessions.try_lock().is_some(),
            "session A's lock must not hold the map"
        );
        state
            .attach_test_session_for_liveness("map-b", 1, None)
            .unwrap();
        assert_eq!(state.session_attempt_generation("map-b"), Some(0));
    }

    #[test]
    fn idle_pump_blocks_without_pending_timed_work() {
        assert_eq!(pump_idle_wakeup(None, None), None);
        let absorb = std::time::Duration::from_millis(40);
        assert_eq!(pump_idle_wakeup(Some(absorb), None), Some(absorb));
    }

    #[test]
    fn idle_pump_waits_for_the_soonest_armed_compression_or_absorb_end() {
        let compression = crate::native_terminal::compression::COMPRESSION_IDLE_DELAY;
        assert_eq!(pump_idle_wakeup(None, Some(compression)), Some(compression));
        let absorb = std::time::Duration::from_millis(40);
        assert_eq!(
            pump_idle_wakeup(Some(absorb), Some(compression)),
            Some(absorb)
        );
        let overdue = std::time::Duration::ZERO;
        assert_eq!(pump_idle_wakeup(Some(absorb), Some(overdue)), Some(overdue));
    }

    #[test]
    fn replay_absorb_wakes_when_its_window_closes() {
        let ms = std::time::Duration::from_millis;
        // A quiet gap ends the window first, unless the cap is nearer.
        assert_eq!(
            replay_absorb_remaining(ms(10), ms(30), ms(3000)),
            REPLAY_ABSORB_IDLE - ms(30)
        );
        assert_eq!(replay_absorb_remaining(ms(2990), ms(0), ms(3000)), ms(10));
        let remaining = replay_absorb_remaining(ms(10), ms(30), ms(3000));
        assert!(replay_absorb_continues(ms(10), ms(30), ms(3000)));
        assert!(!replay_absorb_continues(
            ms(10) + remaining,
            ms(30) + remaining,
            ms(3000)
        ));
    }

    fn output_message(sequence: u64, data: &'static [u8]) -> DaemonStreamMessage<'static> {
        DaemonStreamMessage::Output {
            session_id: "batch".into(),
            sequence,
            data: data.into(),
            metrics_read_unix_micros: None,
        }
    }

    #[test]
    fn queued_output_drains_into_one_batch_and_stops_at_other_messages() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        tx.try_send(output_message(2, b"b")).unwrap();
        tx.try_send(output_message(3, b"c")).unwrap();
        tx.try_send(DaemonStreamMessage::Exit {
            session_id: "batch".into(),
            exit_code: Some(0),
            incarnation: None,
        })
        .unwrap();
        tx.try_send(output_message(4, b"d")).unwrap();

        let (batch, next) = drain_output_batch(1, b"a".as_slice().into(), &mut rx);
        let sequences: Vec<u64> = batch.iter().map(|(sequence, _)| *sequence).collect();
        assert_eq!(sequences, vec![1, 2, 3]);
        assert!(matches!(next, Some(DaemonStreamMessage::Exit { .. })));
        assert!(matches!(
            rx.try_recv(),
            Ok(DaemonStreamMessage::Output { sequence: 4, .. })
        ));
    }

    #[test]
    fn queued_output_batch_is_bounded() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(OUTPUT_BATCH_MAX * 2);
        for sequence in 2..=(OUTPUT_BATCH_MAX as u64 + 1) {
            tx.try_send(output_message(sequence, b"x")).unwrap();
        }
        let (batch, next) = drain_output_batch(1, b"x".as_slice().into(), &mut rx);
        assert_eq!(batch.len(), OUTPUT_BATCH_MAX);
        assert!(next.is_none());
        assert!(matches!(
            rx.try_recv(),
            Ok(DaemonStreamMessage::Output { .. })
        ));
    }

    #[test]
    fn output_batch_feeds_only_past_the_watermark_without_publishing_per_chunk() {
        let state = NativeTerminalSurfaceHostState::default();
        state
            .attach_test_session_for_liveness("batch-feed", 1, Some(1))
            .unwrap();
        let handle = state.test_session("batch-feed");
        let mut session = handle.lock();
        session.layout = Some(
            NativeTerminalBoundsRequest {
                session_id: "batch-feed".into(),
                bounds: LogicalBounds {
                    x: 0.0,
                    y: 0.0,
                    width: 640.0,
                    height: 384.0,
                    scale_factor: 1.0,
                },
            }
            .layout(font_manager::derived_cell_metrics())
            .unwrap(),
        );
        session.logical_bounds = Some(LogicalBounds {
            x: 0.0,
            y: 0.0,
            width: 640.0,
            height: 384.0,
            scale_factor: 1.0,
        });
        let batch: Vec<OutputChunk> = vec![
            (1, b"stale".as_slice().into()),
            (2, b"first ".as_slice().into()),
            (3, b"second".as_slice().into()),
        ];
        let generation_before = session.snapshot_slot.generation();

        assert_eq!(
            feed_output_batch(&mut session, "batch-feed", &batch),
            Some(3)
        );
        assert_eq!(session.snapshot_slot.generation(), generation_before);
        session.publish_frame();
        assert_eq!(session.snapshot_slot.generation(), generation_before + 1);
        assert_eq!(session.last_sequence, Some(3));
        assert!(session
            .terminal
            .search_grid("stale", false)
            .unwrap()
            .is_empty());
        assert!(!session
            .terminal
            .search_grid("first second", false)
            .unwrap()
            .is_empty());
        assert_eq!(feed_output_batch(&mut session, "batch-feed", &batch), None);
    }

    #[tokio::test]
    async fn a_replay_fetched_against_a_superseded_token_is_refused() {
        let state = NativeTerminalSurfaceHostState::default();
        let session_id = "token-ownership-session";
        let (_tx, messages) = tokio::sync::mpsc::channel(1);
        state
            .attach_daemon_attachment::<tauri::Wry>(
                session_id,
                DaemonAttachment {
                    session_id: session_id.to_string(),
                    epoch: 1,
                    start_sequence: Some(1),
                    end_sequence: Some(4),
                    gap: None,
                    history: bytes::Bytes::from_static(b"token-resident-line\r\n"),
                    history_segments: Vec::new(),
                    pty_cols: None,
                    pty_rows: None,
                    remote_generation: None,
                    vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
                    messages,
                    stream_task: tokio::spawn(std::future::pending()),
                },
                None,
            )
            .expect("initial attach");

        // Two attaches race: the first mints a token, the second supersedes it while the first
        // is still awaiting the daemon. The first must not install its stream afterwards.
        let stale_token = state
            .begin_replay_request(session_id)
            .expect("session exists");
        let winner_token = state
            .begin_replay_request(session_id)
            .expect("session still exists");
        assert_ne!(stale_token.generation, winner_token.generation);

        let (_stale_tx, stale_messages) = tokio::sync::mpsc::channel(1);
        let stale_stream = tokio::spawn(std::future::pending());
        let result = state.attach_daemon_attachment_with_client_and_token::<tauri::Wry>(
            session_id,
            DaemonAttachment {
                session_id: session_id.to_string(),
                epoch: 1,
                start_sequence: Some(5),
                end_sequence: Some(6),
                gap: None,
                history: bytes::Bytes::from_static(b"stale-token-line\r\n"),
                history_segments: Vec::new(),
                pty_cols: None,
                pty_rows: None,
                remote_generation: None,
                vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
                messages: stale_messages,
                stream_task: stale_stream,
            },
            None,
            None,
            Some(stale_token),
        );

        assert!(
            matches!(result, Err(NativeTerminalError::SessionDetached(_))),
            "a replay whose token was superseded must be refused"
        );
        let text: String = state
            .snapshot_for_session(session_id)
            .unwrap()
            .unwrap()
            .grid
            .iter()
            .flat_map(|row| row.iter().map(|cell| cell.text.as_str()))
            .collect();
        assert!(
            !text.contains("stale-token-line"),
            "a refused replay must not reach the resident grid"
        );
        assert_eq!(state.session_last_sequence(session_id), Some(4));

        // A closed pane is a rejection, not an invitation to recreate the session: the user
        // already dismissed it, and `is_none_or` would have resurrected it here.
        let orphan_token = state
            .begin_replay_request(session_id)
            .expect("session still exists");
        state.close_session(session_id);
        let (_orphan_tx, orphan_messages) = tokio::sync::mpsc::channel(1);
        let orphan_result = state.attach_daemon_attachment_with_client_and_token::<tauri::Wry>(
            session_id,
            DaemonAttachment {
                session_id: session_id.to_string(),
                epoch: 1,
                start_sequence: Some(5),
                end_sequence: Some(6),
                gap: None,
                history: bytes::Bytes::from_static(b"orphan-line\r\n"),
                history_segments: Vec::new(),
                pty_cols: None,
                pty_rows: None,
                remote_generation: None,
                vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
                messages: orphan_messages,
                stream_task: tokio::spawn(std::future::pending()),
            },
            None,
            None,
            Some(orphan_token),
        );
        assert!(
            matches!(orphan_result, Err(NativeTerminalError::SessionDetached(_))),
            "a token attach against a closed session must be refused, not resurrect it"
        );
        assert!(
            state.snapshot_for_session(session_id).unwrap().is_none(),
            "a refused token attach must not recreate the closed session"
        );

        state.teardown();
    }

    #[test]
    fn classify_replay_requires_the_producer_marker_and_tolerates_resize_holes() {
        // A fresh grid has nothing to protect.
        assert_eq!(
            classify_replay(None, Some(1), Some(5), Some(true)),
            ReplayVerdict::Rebuild
        );

        // Sequence arithmetic alone never authorises a delta: an unmarked or gap-marked offer
        // rebuilds even though 6..=7 continues 5 by inspection.
        for marker in [None, Some(false)] {
            assert_eq!(
                classify_replay(Some(5), Some(6), Some(7), marker),
                ReplayVerdict::Rebuild,
                "marker {marker:?} must not be read as proving a delta"
            );
        }

        assert_eq!(
            classify_replay(Some(5), Some(6), Some(7), Some(true)),
            ReplayVerdict::Delta
        );

        // record_resize allocates a sequence without publishing, so 6 after applied 4 is a
        // structural hole, not loss. A `start == last + 1` test would misread this as a gap.
        assert_eq!(
            classify_replay(Some(4), Some(6), Some(7), Some(true)),
            ReplayVerdict::Delta
        );

        // Fully applied, and the stale-end case that must never rewind the cursor.
        assert_eq!(
            classify_replay(Some(10), Some(1), Some(10), Some(true)),
            ReplayVerdict::NoOp
        );
        assert_eq!(
            classify_replay(Some(10), Some(1), Some(6), Some(true)),
            ReplayVerdict::NoOp
        );

        // Straddling the applied boundary: segments carry no per-sequence offsets, so the
        // unapplied tail cannot be isolated and the whole offer must be rebuilt.
        assert_eq!(
            classify_replay(Some(5), Some(3), Some(7), Some(true)),
            ReplayVerdict::Rebuild
        );

        // An unknown start is the same unproven case.
        assert_eq!(
            classify_replay(Some(5), None, Some(9), Some(true)),
            ReplayVerdict::Rebuild
        );
    }

    #[test]
    fn replay_absorb_spans_the_burst_and_closes_on_idle_or_cap() {
        // Frames still arriving inside both bounds: the pane must not paint the scroll-through.
        assert!(replay_absorb_continues(
            std::time::Duration::from_millis(500),
            std::time::Duration::from_millis(10),
            REPLAY_ABSORB_MAX,
        ));
        // The burst drained, so the next wakeup paints once at the bottom.
        assert!(!replay_absorb_continues(
            std::time::Duration::from_millis(500),
            REPLAY_ABSORB_IDLE,
            REPLAY_ABSORB_MAX,
        ));
        // A session that never goes idle still paints at the cap instead of staying blank.
        assert!(!replay_absorb_continues(
            REPLAY_ABSORB_MAX,
            std::time::Duration::from_millis(10),
            REPLAY_ABSORB_MAX,
        ));
    }

    #[test]
    fn p06_initial_layout_sets_ghostty_pixel_reply() {
        p06_assert_pixel_reply(false);
    }

    #[test]
    fn p06_dpi_only_layout_updates_ghostty_pixel_reply() {
        p06_assert_pixel_reply(true);
    }

    fn p06_assert_pixel_reply(change_dpi: bool) {
        let state = NativeTerminalSurfaceHostState::default();
        let session_id = "p06-pixel-geometry";
        for scale in 1..=if change_dpi { 2 } else { 1 } {
            let metrics = CellMetrics {
                width_px: 8 * scale,
                height_px: 16 * scale,
            };
            let layout = state
                .prepare_session_layout(
                    NativeTerminalBoundsRequest {
                        session_id: session_id.into(),
                        bounds: LogicalBounds {
                            x: 0.0,
                            y: 0.0,
                            width: 640.0,
                            height: 384.0,
                            scale_factor: f64::from(scale),
                        },
                    },
                    metrics,
                )
                .expect("prepare unchanged 80x24 grid");
            assert_eq!((layout.cols, layout.rows), (80, 24));
        }
        let handle = state.test_session(session_id);
        let mut session = handle.lock();
        let terminal = &mut session.terminal;
        terminal.discard_buffered_pty_writes();
        terminal
            .feed(b"\x1b[16t")
            .expect("query actual Ghostty cell pixel size");
        let reply: Vec<u8> = terminal
            .buffered_pty_writes()
            .into_iter()
            .flat_map(|record| record.data)
            .collect();
        assert_eq!(
            reply,
            if change_dpi {
                b"\x1b[6;32;16t".as_slice()
            } else {
                b"\x1b[6;16;8t".as_slice()
            }
        );
    }

    type RenderTask = Box<dyn FnOnce() + Send>;
    pub(super) struct RenderDispatch {
        sender: tokio::sync::mpsc::UnboundedSender<RenderTask>,
        owner_thread: std::thread::ThreadId,
        require_deferred: std::sync::atomic::AtomicBool,
        pub submissions: Mutex<Vec<tauri::async_runtime::JoinHandle<()>>>,
        /// Label of the window each main-thread render was dispatched on.
        pub dispatch_windows: Mutex<Vec<String>>,
    }

    impl RenderDispatch {
        pub fn submit(&self, task: RenderTask) {
            if self.require_deferred.load(Ordering::SeqCst) {
                assert_ne!(std::thread::current().id(), self.owner_thread,
                    "retry dispatch must cross the production off-thread boundary, not recurse inline");
            }
            self.sender.send(task).expect("dispatch receiver alive");
        }

        pub fn submit_receipt(&self, task: RenderTask) {
            self.sender.send(task).expect("dispatch receiver alive");
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum FrameEvent {
        Acquire,
        Reconfigure,
        Dropped,
        Presented,
        Destroyed,
    }

    pub(super) struct InjectedFrameTarget {
        acquisitions: std::collections::VecDeque<SimulatedAcquisition>,
        pub cell_metrics: CellMetrics,
        events: Arc<Mutex<Vec<FrameEvent>>>,
        assert_host_locked: Box<dyn Fn() + Send>,
        /// Mirrors the production native target, which never paints inline: the direct render
        /// call only reports `render_deferred` and the frame is painted by the scheduled GPU
        /// pass. Off by default so the existing direct-path tests keep their inline semantics.
        pub defer_direct: bool,
    }

    impl InjectedFrameTarget {
        pub fn render_snapshot(
            &mut self,
            layout: SurfaceCompositionLayout,
            snapshot: &RenderSnapshot,
        ) -> Result<NativeTerminalSurfaceReceipt, NativeTerminalError> {
            RENDER_SNAPSHOT_CALL_COUNT.fetch_add(1, Ordering::SeqCst);
            (self.assert_host_locked)();
            let (frame, render_suspended) = acquire_surface_frame(
                || {
                    self.events.lock().push(FrameEvent::Acquire);
                    self.acquisitions
                        .pop_front()
                        .expect("unexpected acquisition / retry loop")
                },
                || {
                    self.events.lock().push(FrameEvent::Reconfigure);
                    Ok(())
                },
            )?;
            let presented = frame.is_some();
            self.events.lock().push(if presented {
                FrameEvent::Presented
            } else {
                FrameEvent::Dropped
            });
            Ok(NativeTerminalSurfaceReceipt {
                presented,
                render_suspended,
                ..NativeTerminalSurfaceReceipt::from_snapshot(
                    layout,
                    snapshot,
                    0,
                    0,
                    self.cell_metrics,
                    None,
                )
            })
        }
    }

    impl Drop for InjectedFrameTarget {
        fn drop(&mut self) {
            self.events.lock().push(FrameEvent::Destroyed);
        }
    }

    struct DirectRenderHarness {
        state: NativeTerminalSurfaceHostState,
        window: Window<tauri::test::MockRuntime>,
        _app: tauri::App<tauri::test::MockRuntime>,
        _output: tokio::sync::mpsc::Sender<DaemonStreamMessage<'static>>,
        request: NativeTerminalBoundsRequest,
        dispatched: tokio::sync::mpsc::UnboundedReceiver<RenderTask>,
        events: Arc<Mutex<Vec<FrameEvent>>>,
    }

    impl DirectRenderHarness {
        fn new(acquisitions: Vec<SimulatedAcquisition>) -> Self {
            // Subscribe before attaching/triggering any direct operation.
            let (dispatch, dispatched) = tokio::sync::mpsc::unbounded_channel();
            let app = tauri::test::mock_builder()
                .manage(RenderDispatch {
                    sender: dispatch,
                    owner_thread: std::thread::current().id(),
                    require_deferred: std::sync::atomic::AtomicBool::new(true),
                    submissions: Mutex::new(Vec::new()),
                    dispatch_windows: Mutex::new(Vec::new()),
                })
                .build(tauri::test::mock_context(tauri::test::noop_assets()))
                .unwrap();
            let window =
                tauri::WebviewWindowBuilder::new(&app, "main", tauri::WebviewUrl::default())
                    .build()
                    .unwrap();
            let state = NativeTerminalSurfaceHostState::default();
            let request = NativeTerminalBoundsRequest {
                session_id: "direct-retry".into(),
                bounds: LogicalBounds {
                    x: 0.0,
                    y: 0.0,
                    width: 800.0,
                    height: 480.0,
                    scale_factor: 1.0,
                },
            };
            let (output, messages) = tokio::sync::mpsc::channel(1);
            state
                .attach_daemon_attachment_with_bounds::<tauri::test::MockRuntime>(
                    &request.session_id,
                    DaemonAttachment {
                        session_id: request.session_id.clone(),
                        epoch: 1,
                        start_sequence: Some(1),
                        end_sequence: Some(1),
                        gap: None,
                        history: bytes::Bytes::from(
                            (0..100)
                                .map(|line| format!("line {line}\r\n"))
                                .collect::<String>()
                                .into_bytes(),
                        ),
                        history_segments: Vec::new(),
                        pty_cols: Some(80),
                        pty_rows: Some(24),
                        remote_generation: None,
                        vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
                        messages,
                        stream_task: tokio::spawn(std::future::pending()),
                    },
                    Some(app.handle().clone()),
                    Some(request.bounds),
                )
                .unwrap();
            let events = Arc::new(Mutex::new(Vec::new()));
            let hosts = Arc::downgrade(&state.hosts);
            let session = Arc::downgrade(&state.test_session(&request.session_id));
            let host = NativeTerminalSurfaceHost {
                frame_target: HostFrameTarget::Injected(InjectedFrameTarget {
                    acquisitions: acquisitions.into(),
                    cell_metrics: font_manager::derived_cell_metrics(),
                    events: Arc::clone(&events),
                    defer_direct: false,
                    assert_host_locked: Box::new(move || {
                        assert!(
                            hosts.upgrade().unwrap().try_lock().is_none(),
                            "presentation must hold host ownership"
                        );
                        assert!(
                            session.upgrade().unwrap().try_lock().is_some(),
                            "snapshot session guard must be released"
                        );
                    }),
                }),
                layout: state.session_layout(&request.session_id),
                logical_bounds: Some(request.bounds),
                presentation_slot: state
                    .session_snapshot_slot(&request.session_id)
                    .map(|slot| Arc::downgrade(&slot)),
            };
            insert_viewer_host(&mut state.hosts.lock(), &request.session_id, "main", host);
            assert!(!state.is_session_render_pending(&request.session_id));
            Self {
                state,
                window: window.as_ref().window(),
                _app: app,
                _output: output,
                request,
                dispatched,
                events,
            }
        }

        /// Harness whose injected target defers the direct render exactly like the production
        /// native target: nothing is painted inline, and the only paint comes from the scheduled
        /// GPU pass.
        fn with_deferred_direct_frames(acquisitions: Vec<SimulatedAcquisition>) -> Self {
            let harness = Self::new(acquisitions);
            {
                let mut hosts = harness.state.hosts.lock();
                let host = viewer_host_mut(&mut hosts, &harness.request.session_id, "main")
                    .expect("harness installs an injected host");
                match &mut host.frame_target {
                    HostFrameTarget::Injected(target) => target.defer_direct = true,
                    HostFrameTarget::Native(_) => {
                        unreachable!("harness installs an injected frame target")
                    }
                }
            }
            harness
        }

        fn scroll_once(&self) -> Result<NativeTerminalSurfaceReceipt, NativeTerminalError> {
            let before = self
                .state
                .with_session_terminal(&self.request.session_id, |term| term.scrollbar())?;
            crate::ipc::native_terminal::scroll_attached_native_terminal(
                &self.state,
                &self.request.session_id,
                super::super::ScrollViewport::Top,
            )?;
            let after = self
                .state
                .with_session_terminal(&self.request.session_id, |term| term.scrollbar())?;
            assert_ne!(
                before.offset, after.offset,
                "one-shot input must actually change VT scroll position"
            );
            self.state.render(&self.window, self.request.clone())
        }

        async fn await_submissions(&self) {
            let tasks =
                std::mem::take(&mut *self.window.state::<RenderDispatch>().submissions.lock());
            for task in tasks {
                tokio::time::timeout(std::time::Duration::from_secs(5), task)
                    .await
                    .expect("deferred dispatch task must complete")
                    .expect("dispatch task must not panic");
            }
        }

        async fn execute_dispatched(&mut self) {
            self.await_submissions().await;
            let task =
                tokio::time::timeout(std::time::Duration::from_secs(5), self.dispatched.recv())
                    .await
                    .expect("production completion must dispatch a retry")
                    .expect("dispatch channel open");
            assert!(
                self.state.hosts.try_lock().is_some(),
                "dispatch after host guard release"
            );
            assert!(
                self.state.sessions.try_lock().is_some()
                    && self
                        .state
                        .session(&self.request.session_id)
                        .is_none_or(|session| !session.is_locked()),
                "dispatch after session guard release"
            );
            task(); // Execute the submitted main-thread task; never schedule another render here.
            self.await_submissions().await;
        }
    }

    impl Drop for DirectRenderHarness {
        fn drop(&mut self) {
            self.state.teardown();
        }
    }

    #[tokio::test]
    async fn pane_liveness_native_binding_real_render_emits_only_after_completion() {
        use tauri::Listener;
        let mut harness =
            DirectRenderHarness::with_deferred_direct_frames(vec![SimulatedAcquisition::Frame]);
        let tuple = crate::daemon::protocol::PaneAttachTuple {
            backend_session_id: harness.request.session_id.clone(),
            incarnation: Some("incarnation".into()),
            daemon_epoch: "1".into(),
            frontend_session_id: "frontend".into(),
            pane_identity: "pane".into(),
            binding_key: "binding".into(),
            attempt_generation: 1,
        };
        harness
            .state
            .test_session(&harness.request.session_id)
            .lock()
            .active_attach_tuple = Some(tuple.clone());
        let (sender, mut receipts) = tokio::sync::mpsc::unbounded_channel();
        let listener = harness._app.listen(
            crate::ipc::native_terminal::NATIVE_TERMINAL_PRESENTATION_RECEIPT_EVENT,
            move |event| {
                sender.send(event.payload().to_string()).unwrap();
            },
        );
        let submitted = harness
            .state
            .render(&harness.window, harness.request.clone())
            .unwrap();
        assert!(!submitted.presented);
        assert!(submitted.render_deferred);
        assert!(matches!(
            receipts.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
        harness.execute_dispatched().await;
        let payload = tokio::time::timeout(std::time::Duration::from_secs(5), receipts.recv())
            .await
            .unwrap()
            .unwrap();
        let receipt: crate::daemon::protocol::PanePresentationReceipt =
            serde_json::from_str(&payload).unwrap();
        assert!(receipt.presented);
        assert_eq!(receipt.attach_tuple, tuple);
        assert_eq!(
            *harness.events.lock(),
            vec![FrameEvent::Acquire, FrameEvent::Presented]
        );
        harness._app.unlisten(listener);
    }

    #[tokio::test]
    async fn presentation_receipt_is_emitted_only_when_the_pane_waits_for_one() {
        use tauri::Listener;
        let mut harness = DirectRenderHarness::with_deferred_direct_frames(vec![
            SimulatedAcquisition::Frame,
            SimulatedAcquisition::Frame,
            SimulatedAcquisition::Frame,
            SimulatedAcquisition::Frame,
            SimulatedAcquisition::Frame,
        ]);
        let session_id = harness.request.session_id.clone();
        let tuple = crate::daemon::protocol::PaneAttachTuple {
            backend_session_id: session_id.clone(),
            incarnation: Some("incarnation".into()),
            daemon_epoch: "1".into(),
            frontend_session_id: "frontend".into(),
            pane_identity: "pane".into(),
            binding_key: "binding".into(),
            attempt_generation: 1,
        };
        harness
            .state
            .test_session(&session_id)
            .lock()
            .active_attach_tuple = Some(tuple);
        let (sender, mut receipts) = tokio::sync::mpsc::unbounded_channel();
        let listener = harness._app.listen(
            crate::ipc::native_terminal::NATIVE_TERMINAL_PRESENTATION_RECEIPT_EVENT,
            move |event| {
                sender.send(event.payload().to_string()).unwrap();
            },
        );
        let no_more_receipts = |receipts: &mut tokio::sync::mpsc::UnboundedReceiver<String>| {
            matches!(
                receipts.try_recv(),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty)
            )
        };

        // A deferred set_bounds: the pane waits for the receipt of the frame painted later.
        let submitted = harness
            .state
            .render(&harness.window, harness.request.clone())
            .unwrap();
        assert!(submitted.render_deferred);
        harness.execute_dispatched().await;
        tokio::time::timeout(std::time::Duration::from_secs(5), receipts.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(no_more_receipts(&mut receipts));

        // Output frames of the same attachment present without anybody waiting for them.
        harness
            .window
            .state::<RenderDispatch>()
            .require_deferred
            .store(false, Ordering::SeqCst);
        harness
            .state
            .test_session(&session_id)
            .lock()
            .pty_resized_at = None;
        for (sequence, text) in [(2, "first-output"), (3, "second-output")] {
            send_applied_batch(&harness, sequence, text).await;
            harness
                .dispatched
                .try_recv()
                .expect("output scheduled a render")();
        }
        assert_eq!(
            harness
                .events
                .lock()
                .iter()
                .filter(|event| **event == FrameEvent::Presented)
                .count(),
            3,
            "every output frame was presented"
        );
        assert!(
            no_more_receipts(&mut receipts),
            "frames nobody waits for emit no receipt"
        );

        // A deferred direct render and a later set_bounds each ask for exactly one more.
        let current = harness
            .state
            .render_current(&harness.window, &session_id)
            .unwrap();
        assert!(current.render_deferred);
        harness.execute_dispatched().await;
        tokio::time::timeout(std::time::Duration::from_secs(5), receipts.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(no_more_receipts(&mut receipts));
        let resubmitted = harness
            .state
            .render(&harness.window, harness.request.clone())
            .unwrap();
        assert!(resubmitted.render_deferred);
        harness.execute_dispatched().await;
        tokio::time::timeout(std::time::Duration::from_secs(5), receipts.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(no_more_receipts(&mut receipts));
        harness._app.unlisten(listener);
    }

    #[tokio::test]
    async fn pane_liveness_native_binding_host_accessors_discard_detached_presentation() {
        // The direct path paints inline here (`DirectRenderHarness::new` leaves `defer_direct`
        // off), so one render acquires exactly one drawable. A presented frame neither re-arms
        // the coordinator nor re-enters the retry loop, so the scripted queue holds the real
        // production sequence and nothing more: acquire once, present once. The injected target's
        // `expect` is the retry-loop guard, so an extra acquisition fails loudly here instead of
        // being absorbed by a longer queue.
        let mut harness = DirectRenderHarness::new(vec![SimulatedAcquisition::Frame]);
        let receipt = harness
            .state
            .render(&harness.window, harness.request.clone())
            .unwrap();
        assert!(receipt.presented, "the inline frame must actually present");
        assert!(!receipt.render_deferred);
        assert_eq!(
            *harness.events.lock(),
            vec![FrameEvent::Acquire, FrameEvent::Presented],
            "a presented frame acquires once and must not retry"
        );
        assert!(
            !harness
                .state
                .is_session_render_pending(&harness.request.session_id),
            "a presented frame must leave no retry armed"
        );
        assert!(
            harness.dispatched.try_recv().is_err(),
            "a presented frame must dispatch no retry"
        );
        let slot = harness
            .state
            .session_snapshot_slot(&harness.request.session_id)
            .unwrap();
        let frame = slot.consume().unwrap();
        {
            let hosts = harness.state.hosts.lock();
            let host = viewer_host(&hosts, &harness.request.session_id, "main").unwrap();
            assert_eq!(
                host.active_presentation_generation(),
                Some(frame.generation)
            );
            assert_eq!(
                host.active_presentation_epoch(),
                Some(frame.attachment_epoch)
            );
        }
        slot.set_attached(false);
        let hosts = harness.state.hosts.lock();
        let host = viewer_host(&hosts, &harness.request.session_id, "main").unwrap();
        assert_eq!(host.active_presentation_generation(), None);
        assert_eq!(host.active_presentation_epoch(), None);
    }

    #[tokio::test]
    async fn agent_state_snapshot_reaches_desktop_even_when_native_state_is_unchanged() {
        use tauri::Listener;
        let harness = DirectRenderHarness::new(vec![]);
        let (sender, mut received) = tokio::sync::mpsc::unbounded_channel();
        let listener = harness
            ._app
            .listen(NATIVE_TERMINAL_AGENT_STATE_EVENT, move |event| {
                sender.send(event.payload().to_string()).unwrap();
            });

        // Subscribe before driving the real native pump. Repeated snapshots must
        // reach a newly mounted frontend even when the native state is unchanged.
        for (state, is_snapshot) in [
            ("idle", true),
            ("idle", true),
            ("working", false),
            ("idle", false),
        ] {
            let message = serde_json::from_value(serde_json::json!({
                "type": "agentState",
                "sessionId": harness.request.session_id,
                "state": state,
                "agent": "omo",
                "isSnapshot": is_snapshot,
            }))
            .unwrap();
            harness._output.send(message).await.unwrap();
            let payload = tokio::time::timeout(std::time::Duration::from_secs(3), received.recv())
                .await
                .expect("snapshot or live edge must reach the frontend")
                .unwrap();
            let payload: serde_json::Value = serde_json::from_str(&payload).unwrap();
            assert_eq!(payload["sessionId"], harness.request.session_id);
            assert_eq!(payload["state"], state);
            assert_eq!(
                payload["isSnapshot"].as_bool().unwrap_or(false),
                is_snapshot
            );
        }
        harness._app.unlisten(listener);
    }

    #[tokio::test]
    async fn bounds_ipc_resolves_on_the_deferred_gpu_presentation() {
        // The blank-screen regression: a native surface defers EVERY direct render, so a bounds
        // IPC that only re-rendered while `render_deferred` stayed true never resolved, and the
        // frontend never marked the pane presented. The GPU completion is the only presentation
        // evidence, so it must be what ends the wait.
        let mut harness =
            DirectRenderHarness::with_deferred_direct_frames(vec![SimulatedAcquisition::Frame]);
        harness._app.manage(harness.state.clone());
        harness
            .window
            .state::<RenderDispatch>()
            .require_deferred
            .store(false, Ordering::SeqCst);
        let bounds = harness.request.bounds;

        let app_handle = harness._app.handle().clone();
        let mut command = Box::pin(crate::ipc::native_terminal::cmd_native_terminal_set_bounds(
            harness.window.clone(),
            app_handle.state::<NativeTerminalSurfaceHostState>(),
            harness.request.session_id.clone(),
            crate::ipc::native_terminal::NativeTerminalLogicalRect {
                x: bounds.x,
                y: bounds.y,
                width: bounds.width,
                height: bounds.height,
            },
            bounds.scale_factor,
            None,
            None,
        ));
        assert!(
            futures_util::poll!(command.as_mut()).is_pending(),
            "a deferred frame has not reached the screen yet"
        );
        assert!(
            harness.events.lock().is_empty(),
            "the direct path must not paint inline; the GPU pass owns presentation"
        );

        // The deferred GPU pass is the only paint, and its completion is the signal.
        harness.execute_dispatched().await;

        let receipt = tokio::time::timeout(std::time::Duration::from_secs(5), command)
            .await
            .expect("a deferred bounds render must be acknowledged by its GPU presentation")
            .expect("bounds IPC must succeed once the frame is presented");

        assert!(
            receipt.presented,
            "the acknowledged receipt must carry the actual presentation"
        );
        assert!(!receipt.render_deferred);
        assert_eq!(
            *harness.events.lock(),
            vec![FrameEvent::Acquire, FrameEvent::Presented]
        );
    }

    #[tokio::test]
    async fn detached_presentation_cannot_acknowledge_a_later_attachment() {
        // A completion that belongs to a retired attachment must never mark the live one
        // presented: the slot rejects it on epoch, so the pending bounds wait stays open.
        let harness = DirectRenderHarness::new(vec![]);
        let slot = harness
            .state
            .session_snapshot_slot(&harness.request.session_id)
            .expect("attached session owns a snapshot slot");
        let stale_epoch = slot.current_epoch();
        let mut presentations = slot.subscribe_presentations();
        presentations.borrow_and_update();

        let stale_receipt = NativeTerminalSurfaceReceipt {
            presented: true,
            ..NativeTerminalSurfaceReceipt::from_snapshot(
                harness
                    .state
                    .session_layout(&harness.request.session_id)
                    .expect("prepared layout"),
                &harness
                    .state
                    .snapshot_for_session(&harness.request.session_id)
                    .unwrap()
                    .unwrap(),
                0,
                0,
                font_manager::derived_cell_metrics(),
                Some(harness.request.bounds),
            )
        };

        // Reattaching rotates the epoch, retiring the in-flight frame above.
        let live_epoch = slot.set_attached(true);
        assert_ne!(stale_epoch, live_epoch);

        assert!(
            !slot.publish_presentation(1, stale_epoch, None, stale_receipt),
            "a completion from a retired attachment must be rejected"
        );
        assert!(
            presentations.borrow_and_update().is_none(),
            "no waiter may observe a presentation for an attachment that is gone"
        );

        harness
            .state
            .test_session(&harness.request.session_id)
            .lock()
            .publish_frame();
        let live_generation = slot.generation();
        assert!(
            slot.publish_presentation(live_generation, live_epoch, None, stale_receipt),
            "the live attachment's own completion must be accepted"
        );
        let observed =
            (*presentations.borrow_and_update()).expect("live completion reaches the waiter");
        assert_eq!(observed.attachment_epoch, live_epoch);
        assert_eq!(observed.generation, live_generation);
    }

    #[tokio::test]
    async fn ssh_reconnect_safety_native_status_reaches_desktop() {
        use tauri::Listener;
        let harness = DirectRenderHarness::new(vec![]);
        let (sender, mut received) = tokio::sync::mpsc::unbounded_channel();
        let listener = harness._app.listen("terminal_remote_status", move |event| {
            sender.send(event.payload().to_string()).unwrap();
        });
        harness
            ._output
            .send(DaemonStreamMessage::RemoteStatus {
                session_id: harness.request.session_id.clone().into(),
                state: crate::terminal::remote::RemoteConnectionState::Reconnecting,
                generation: 9,
                failure: None,
                replay_gap: None,
                descriptor: None,
            })
            .await
            .unwrap();
        let payload = tokio::time::timeout(std::time::Duration::from_secs(3), received.recv())
            .await
            .expect("native pump must forward remote state")
            .unwrap();
        let payload: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(payload["sessionId"], harness.request.session_id);
        assert_eq!(payload["state"], "reconnecting");
        assert_eq!(payload["generation"], 9);
        assert!(payload["descriptor"].is_null());
        harness._app.unlisten(listener);
    }

    async fn stream_end_cause(
        harness: &DirectRenderHarness,
        end: impl std::future::Future,
    ) -> String {
        use tauri::Listener;
        let (sender, mut received) = tokio::sync::mpsc::unbounded_channel();
        let listener = harness
            ._app
            .listen("native_terminal_stream_ended", move |event| {
                sender.send(event.payload().to_string()).unwrap();
            });
        end.await;
        let payload = tokio::time::timeout(std::time::Duration::from_secs(3), received.recv())
            .await
            .expect("the pump reports the end of the stream")
            .unwrap();
        harness._app.unlisten(listener);
        let payload: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(payload["sessionId"], harness.request.session_id);
        payload["cause"].as_str().expect("a typed cause").to_owned()
    }

    #[tokio::test]
    async fn a_stream_closed_without_an_exit_reports_the_daemon_disconnected() {
        let mut harness = DirectRenderHarness::new(vec![]);
        // A killed daemon sends nothing; its end of the attach stream just closes.
        let (closed, _) = tokio::sync::mpsc::channel(1);
        let original = std::mem::replace(&mut harness._output, closed);
        let close = async move { drop(original) };
        assert_eq!(
            stream_end_cause(&harness, close).await,
            "daemonDisconnected"
        );
    }

    #[tokio::test]
    async fn an_exit_frame_ends_the_stream_with_the_exited_cause() {
        let harness = DirectRenderHarness::new(vec![]);
        let exit = DaemonStreamMessage::Exit {
            session_id: harness.request.session_id.clone().into(),
            exit_code: Some(0),
            incarnation: None,
        };
        let output = harness._output.clone();
        let send = async move { output.send(exit).await.unwrap() };
        assert_eq!(stream_end_cause(&harness, send).await, "exited");
    }

    #[tokio::test]
    async fn paired_native_status_forwards_exact_descriptor_to_desktop() {
        use tauri::Listener;
        let harness = DirectRenderHarness::new(vec![]);
        let descriptor = serde_json::json!({
            "backendSessionId": harness.request.session_id,
            "hostId": "paired-host",
            "target": {
                "machineId": "paired-host",
                "daemonEpoch": "paired-epoch",
                "sessionId": "paired-owner-session",
            },
            "daemonEpoch": "client-epoch",
            "incarnation": "paired-incarnation",
        });
        let (sender, mut received) = tokio::sync::mpsc::unbounded_channel();
        let listener = harness._app.listen("terminal_remote_status", move |event| {
            sender.send(event.payload().to_string()).unwrap();
        });
        harness
            ._output
            .send(DaemonStreamMessage::RemoteStatus {
                session_id: harness.request.session_id.clone().into(),
                state: crate::terminal::remote::RemoteConnectionState::Connected,
                generation: 11,
                failure: None,
                replay_gap: None,
                descriptor: Some(descriptor.clone()),
            })
            .await
            .unwrap();
        let payload = tokio::time::timeout(std::time::Duration::from_secs(3), received.recv())
            .await
            .expect("native pump must forward paired descriptor")
            .unwrap();
        let payload: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(payload["sessionId"], harness.request.session_id);
        assert_eq!(payload["state"], "connected");
        assert_eq!(payload["generation"], 11);
        assert_eq!(payload["descriptor"], descriptor);
        harness._app.unlisten(listener);
    }

    #[tokio::test]
    async fn remote_status_key_native_pump_emits_each_change_once() {
        use tauri::Listener;
        let harness = DirectRenderHarness::new(vec![]);
        let (sender, mut received) = tokio::sync::mpsc::unbounded_channel();
        let listener = harness._app.listen("terminal_remote_status", move |event| {
            sender.send(event.payload().to_string()).unwrap();
        });
        let status = |generation: u64, cursor: &str| DaemonStreamMessage::RemoteStatus {
            session_id: harness.request.session_id.clone().into(),
            state: crate::terminal::remote::RemoteConnectionState::Connected,
            generation,
            failure: None,
            replay_gap: None,
            descriptor: Some(serde_json::json!({ "hostId": "h", "remoteCursor": cursor })),
        };
        for frame in [
            status(4, "1"),
            status(4, "1"),
            status(4, "2"),
            status(5, "2"),
        ] {
            harness._output.send(frame).await.unwrap();
        }
        for expected in [4, 5] {
            let payload = tokio::time::timeout(std::time::Duration::from_secs(3), received.recv())
                .await
                .expect("native pump must forward each changed status")
                .unwrap();
            let payload: serde_json::Value = serde_json::from_str(&payload).unwrap();
            assert_eq!(
                payload["generation"], expected,
                "repeats of generation 4 must not be emitted"
            );
        }
        harness._app.unlisten(listener);
    }

    #[tokio::test]
    async fn bounds_ipc_presents_when_browser_child_is_open() {
        // Given: the shell and an embedded browser share the main native window, and the native
        // target defers the direct render to the scheduled GPU pass exactly like production.
        let mut harness =
            DirectRenderHarness::with_deferred_direct_frames(vec![SimulatedAcquisition::Frame]);
        harness._app.manage(harness.state.clone());
        harness
            .window
            .state::<RenderDispatch>()
            .require_deferred
            .store(false, Ordering::SeqCst);
        let _browser = harness
            ._app
            .get_window("main")
            .unwrap()
            .add_child(
                tauri::webview::WebviewBuilder::new(
                    "browser-regression",
                    tauri::WebviewUrl::default(),
                ),
                tauri::LogicalPosition::new(0.0, 0.0),
                tauri::LogicalSize::new(400.0, 300.0),
            )
            .unwrap();
        assert!(harness._app.get_webview_window("main").is_none());
        let bounds = harness.request.bounds;

        // When: the frontend updates an attached terminal's bounds.
        let app_handle = harness._app.handle().clone();
        let mut command = Box::pin(crate::ipc::native_terminal::cmd_native_terminal_set_bounds(
            harness.window.clone(),
            app_handle.state::<NativeTerminalSurfaceHostState>(),
            harness.request.session_id.clone(),
            crate::ipc::native_terminal::NativeTerminalLogicalRect {
                x: bounds.x,
                y: bounds.y,
                width: bounds.width,
                height: bounds.height,
            },
            bounds.scale_factor,
            None,
            None,
        ));
        assert!(
            futures_util::poll!(command.as_mut()).is_pending(),
            "the direct call only defers; nothing has reached the screen yet"
        );
        assert!(
            harness.events.lock().is_empty(),
            "the direct path must not paint inline; the GPU pass owns presentation"
        );

        // The scheduled GPU pass is the only paint, and its presentation ends the wait.
        harness.execute_dispatched().await;
        let receipt = tokio::time::timeout(std::time::Duration::from_secs(5), command)
            .await
            .expect("browser child must not make the main terminal window unavailable")
            .expect("browser child must not make the main terminal window unavailable");

        // Then: the normal surface host presents the frame and acknowledges it.
        assert!(receipt.presented);
        assert!(!receipt.render_deferred);
        assert_eq!(
            *harness.events.lock(),
            vec![FrameEvent::Acquire, FrameEvent::Presented]
        );
    }

    /// Adds a managed window registry and a second app window `ws-test` to the harness app.
    fn add_secondary_owner_window(
        harness: &DirectRenderHarness,
    ) -> Window<tauri::test::MockRuntime> {
        harness
            ._app
            .manage(crate::window_registry::WindowRegistry::default());
        let secondary = tauri::WebviewWindowBuilder::new(
            &harness._app,
            "ws-test",
            tauri::WebviewUrl::default(),
        )
        .build()
        .unwrap();
        // Only dispatches after this point belong to the test.
        harness
            .window
            .state::<RenderDispatch>()
            .dispatch_windows
            .lock()
            .clear();
        secondary.as_ref().window()
    }

    fn injected_viewer_host(
        state: &NativeTerminalSurfaceHostState,
        session_id: &str,
        frames: usize,
        events: Arc<Mutex<Vec<FrameEvent>>>,
    ) -> NativeTerminalSurfaceHost {
        NativeTerminalSurfaceHost {
            frame_target: HostFrameTarget::Injected(InjectedFrameTarget {
                acquisitions: (0..frames).map(|_| SimulatedAcquisition::Frame).collect(),
                cell_metrics: font_manager::derived_cell_metrics(),
                events,
                defer_direct: false,
                assert_host_locked: Box::new(|| {}),
            }),
            layout: None,
            logical_bounds: None,
            presentation_slot: state
                .session_snapshot_slot(session_id)
                .map(|slot| Arc::downgrade(&slot)),
        }
    }

    /// Second window joins the harness session as a viewer through the production registration.
    fn join_as_viewer(
        harness: &DirectRenderHarness,
        secondary: &Window<tauri::test::MockRuntime>,
        bounds: Option<LogicalBounds>,
        events: Arc<Mutex<Vec<FrameEvent>>>,
    ) -> Option<crate::daemon::protocol::PaneAttachTuple> {
        let state = &harness.state;
        let session_id = harness.request.session_id.clone();
        state
            .register_viewer_with(secondary, &session_id, bounds, |_, _| {
                Ok(injected_viewer_host(state, &session_id, 16, events))
            })
            .expect("viewer registration")
            .expect("a live session is shareable")
    }

    /// Runs every queued main-thread task (and the tasks they queue) until none is left.
    async fn drain_dispatched(harness: &mut DirectRenderHarness) {
        for _ in 0..32 {
            harness.await_submissions().await;
            match harness.dispatched.try_recv() {
                Ok(task) => task(),
                Err(_) => return,
            }
        }
    }

    fn presented_count(events: &Arc<Mutex<Vec<FrameEvent>>>) -> usize {
        events
            .lock()
            .iter()
            .filter(|event| **event == FrameEvent::Presented)
            .count()
    }

    fn viewer_test_harness() -> (DirectRenderHarness, Window<tauri::test::MockRuntime>) {
        let harness =
            DirectRenderHarness::new((0..16).map(|_| SimulatedAcquisition::Frame).collect());
        harness
            .window
            .state::<RenderDispatch>()
            .require_deferred
            .store(false, Ordering::SeqCst);
        let secondary = add_secondary_owner_window(&harness);
        crate::window_registry::record_viewer(
            harness._app.handle(),
            &harness.request.session_id,
            "main",
        );
        (harness, secondary)
    }

    #[tokio::test]
    async fn two_viewers_of_one_session_both_receive_frames_without_a_new_attempt() {
        let (mut harness, secondary) = viewer_test_harness();
        let session_id = harness.request.session_id.clone();
        let generation_before = harness.state.session_attempt_generation(&session_id);
        let tuple_before = harness.state.session_attach_tuple(&session_id);
        let viewer_events = Arc::new(Mutex::new(Vec::new()));

        let adopted = join_as_viewer(&harness, &secondary, None, Arc::clone(&viewer_events));

        assert_eq!(
            adopted, tuple_before,
            "the viewer adopts the active tuple verbatim"
        );
        assert_eq!(
            harness.state.session_attempt_generation(&session_id),
            generation_before
        );
        assert_eq!(
            harness.state.session_attach_tuple(&session_id),
            tuple_before
        );
        assert!(
            harness.state.session_is_shareable(&session_id),
            "pump and stream stay live"
        );
        assert_eq!(
            harness.state.viewer_windows(&session_id),
            vec!["main", "ws-test"]
        );
        // `register_viewer_with` schedules an initial paint for `ws-test`; drain it before
        // sending output so `execute_dispatched` below awaits the output frame rather than
        // consuming the initial viewer paint before the stream pump runs.
        drain_dispatched(&mut harness).await;
        harness.events.lock().clear();
        viewer_events.lock().clear();
        harness
            .window
            .state::<RenderDispatch>()
            .dispatch_windows
            .lock()
            .clear();

        harness
            ._output
            .send(DaemonStreamMessage::Output {
                session_id: session_id.clone().into(),
                sequence: 2,
                data: b"shared output\r\n".to_vec().into(),
                metrics_read_unix_micros: None,
            })
            .await
            .unwrap();
        // The output publish schedules exactly one coordinator dispatch; await it.
        harness.execute_dispatched().await;
        drain_dispatched(&mut harness).await;

        assert!(
            presented_count(&harness.events) >= 1,
            "the original window presents"
        );
        assert!(
            presented_count(&viewer_events) >= 1,
            "the viewer window presents too"
        );
        let windows = harness
            .window
            .state::<RenderDispatch>()
            .dispatch_windows
            .lock()
            .clone();
        assert!(windows.iter().any(|label| label == "main"), "{windows:?}");
        assert!(
            windows.iter().any(|label| label == "ws-test"),
            "{windows:?}"
        );
    }

    #[tokio::test]
    async fn viewer_detach_leaves_the_other_window_presenting() {
        let (mut harness, secondary) = viewer_test_harness();
        let session_id = harness.request.session_id.clone();
        join_as_viewer(&harness, &secondary, None, Arc::new(Mutex::new(Vec::new())));
        drain_dispatched(&mut harness).await;
        let tuple = harness.state.session_attach_tuple(&session_id);

        assert!(harness
            .state
            .detach_viewer_fenced(&session_id, tuple.as_ref(), "ws-test"));
        assert_eq!(harness.state.viewer_windows(&session_id), vec!["main"]);
        assert!(
            harness.state.ensure_surface_attached(&session_id).is_ok(),
            "main keeps its surface"
        );
        assert!(harness.state.session_is_shareable(&session_id));

        harness
            ._output
            .send(DaemonStreamMessage::Output {
                session_id: session_id.clone().into(),
                sequence: 2,
                data: b"after viewer detach\r\n".to_vec().into(),
                metrics_read_unix_micros: None,
            })
            .await
            .unwrap();
        harness.execute_dispatched().await;
        assert!(presented_count(&harness.events) >= 1);

        // The last viewer's detach is the ordinary background detach.
        assert!(harness
            .state
            .detach_viewer_fenced(&session_id, tuple.as_ref(), "main"));
        assert!(!harness.state.has_session_host(&session_id));
        assert!(harness.state.ensure_surface_attached(&session_id).is_err());
    }

    #[tokio::test]
    async fn pty_size_follows_the_most_recently_focused_viewer() {
        let (mut harness, secondary) = viewer_test_harness();
        let session_id = harness.request.session_id.clone();
        let original = harness.state.session_layout(&session_id).unwrap();
        let small = LogicalBounds {
            x: 0.0,
            y: 0.0,
            width: 400.0,
            height: 240.0,
            scale_factor: 1.0,
        };
        join_as_viewer(
            &harness,
            &secondary,
            Some(small),
            Arc::new(Mutex::new(Vec::new())),
        );
        drain_dispatched(&mut harness).await;

        // Joining never resizes the shared PTY: main still drives it.
        assert_eq!(
            harness.state.size_driver(&session_id).as_deref(),
            Some("main")
        );
        let after_join = harness.state.session_layout(&session_id).unwrap();
        assert_eq!(
            (after_join.cols, after_join.rows),
            (original.cols, original.rows)
        );

        assert!(harness.state.note_viewer_focused(&session_id, "ws-test"));
        assert_eq!(
            harness.state.size_driver(&session_id).as_deref(),
            Some("ws-test")
        );
        let driven = harness.state.session_layout(&session_id).unwrap();
        assert!(
            driven.cols < original.cols && driven.rows < original.rows,
            "{driven:?} vs {original:?}"
        );
        // Re-focusing the current driver is a no-op, so focus churn cannot ping-pong the PTY.
        assert!(!harness.state.note_viewer_focused(&session_id, "ws-test"));

        assert!(harness.state.note_viewer_focused(&session_id, "main"));
        let back = harness.state.session_layout(&session_id).unwrap();
        assert_eq!((back.cols, back.rows), (original.cols, original.rows));
    }

    #[tokio::test]
    async fn closing_the_size_driving_window_resizes_to_the_survivor_bounds() {
        let (mut harness, secondary) = viewer_test_harness();
        let session_id = harness.request.session_id.clone();
        let original = harness.state.session_layout(&session_id).unwrap();
        let small = LogicalBounds {
            x: 0.0,
            y: 0.0,
            width: 400.0,
            height: 240.0,
            scale_factor: 1.0,
        };
        join_as_viewer(
            &harness,
            &secondary,
            Some(small),
            Arc::new(Mutex::new(Vec::new())),
        );
        drain_dispatched(&mut harness).await;
        assert_eq!(
            harness.state.size_driver(&session_id).as_deref(),
            Some("main")
        );
        let survivor_bounds = {
            let hosts = harness.state.hosts.lock();
            viewer_host(&hosts, &session_id, "ws-test").and_then(|host| host.logical_bounds)
        }
        .expect("viewer keeps its own bounds");

        harness.state.forget_window_viewers("main");

        // The survivor now drives the PTY with its own geometry, not the closed window's.
        assert_eq!(
            harness.state.size_driver(&session_id).as_deref(),
            Some("ws-test")
        );
        assert_eq!(
            harness.state.session_logical_bounds(&session_id),
            Some(survivor_bounds)
        );
        let resized = harness.state.session_layout(&session_id).unwrap();
        assert!(
            resized.cols < original.cols && resized.rows < original.rows,
            "{resized:?} vs {original:?}"
        );
    }

    #[tokio::test]
    async fn closing_the_original_window_keeps_the_viewer_presenting() {
        let (mut harness, secondary) = viewer_test_harness();
        let session_id = harness.request.session_id.clone();
        let viewer_events = Arc::new(Mutex::new(Vec::new()));
        join_as_viewer(&harness, &secondary, None, Arc::clone(&viewer_events));
        drain_dispatched(&mut harness).await;
        let presented_before = presented_count(&viewer_events);

        assert_eq!(
            harness.state.forget_window_viewers("main"),
            vec![session_id.clone()]
        );
        let registry = harness
            ._app
            .state::<crate::window_registry::WindowRegistry>();
        assert!(
            registry.forget_window("main").is_empty(),
            "a still-presented session is not orphaned"
        );
        assert_eq!(registry.owner(&session_id).as_deref(), Some("ws-test"));
        assert_eq!(harness.state.viewer_windows(&session_id), vec!["ws-test"]);
        assert_eq!(
            harness.state.size_driver(&session_id).as_deref(),
            Some("ws-test")
        );
        assert!(
            harness.state.session_is_shareable(&session_id),
            "session and pump survive"
        );

        harness
            ._output
            .send(DaemonStreamMessage::Output {
                session_id: session_id.clone().into(),
                sequence: 2,
                data: b"after close\r\n".to_vec().into(),
                metrics_read_unix_micros: None,
            })
            .await
            .unwrap();
        // The output publish schedules exactly one coordinator dispatch, now on ws-test; await it.
        harness.execute_dispatched().await;
        drain_dispatched(&mut harness).await;
        assert!(
            presented_count(&viewer_events) > presented_before,
            "the clone keeps presenting"
        );
    }

    #[tokio::test]
    async fn output_for_a_session_owned_by_a_secondary_window_renders_on_that_window() {
        let mut harness = DirectRenderHarness::new(vec![SimulatedAcquisition::Frame]);
        harness
            .window
            .state::<RenderDispatch>()
            .require_deferred
            .store(false, Ordering::SeqCst);
        let _secondary = add_secondary_owner_window(&harness);
        harness
            ._app
            .state::<crate::window_registry::WindowRegistry>()
            .set_owner(&harness.request.session_id, "ws-test");
        // The surface lives in the owning window: renders follow the window presenting it.
        {
            let mut hosts = harness.state.hosts.lock();
            let viewers = hosts.get_mut(&harness.request.session_id).unwrap();
            let host = viewers.hosts.remove("main").unwrap();
            viewers.hosts.insert("ws-test".into(), host);
            viewers.size_driver = Some("ws-test".into());
        }

        harness
            ._output
            .send(DaemonStreamMessage::Output {
                session_id: harness.request.session_id.clone().into(),
                sequence: 2,
                data: b"owned by ws-test\r\n".to_vec().into(),
                metrics_read_unix_micros: None,
            })
            .await
            .unwrap();
        harness.execute_dispatched().await;

        let dispatched = harness
            .window
            .state::<RenderDispatch>()
            .dispatch_windows
            .lock()
            .clone();
        assert!(!dispatched.is_empty(), "output must schedule a render");
        assert!(
            dispatched.iter().all(|label| label == "ws-test"),
            "renders for a ws-test session must run on ws-test, got {dispatched:?}"
        );
    }

    #[tokio::test]
    async fn session_events_for_a_secondary_window_session_reach_only_that_window() {
        use tauri::Listener;
        let harness = DirectRenderHarness::new(vec![]);
        let secondary = add_secondary_owner_window(&harness);
        harness
            ._app
            .state::<crate::window_registry::WindowRegistry>()
            .set_owner(&harness.request.session_id, "ws-test");
        let (main_sender, mut main_received) = tokio::sync::mpsc::unbounded_channel();
        let (ws_sender, mut ws_received) = tokio::sync::mpsc::unbounded_channel();
        let main_listener =
            harness
                .window
                .listen(NATIVE_TERMINAL_AGENT_STATE_EVENT, move |event| {
                    let _ = main_sender.send(event.payload().to_string());
                });
        let ws_listener = secondary.listen(NATIVE_TERMINAL_AGENT_STATE_EVENT, move |event| {
            let _ = ws_sender.send(event.payload().to_string());
        });

        let message = serde_json::from_value(serde_json::json!({
            "type": "agentState",
            "sessionId": harness.request.session_id,
            "state": "working",
            "agent": "omo",
            "isSnapshot": false,
        }))
        .unwrap();
        harness._output.send(message).await.unwrap();
        let payload = tokio::time::timeout(std::time::Duration::from_secs(3), ws_received.recv())
            .await
            .expect("the owner window must receive its session's agent state")
            .unwrap();
        let payload: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(payload["sessionId"], harness.request.session_id);
        assert!(
            main_received.try_recv().is_err(),
            "main must not receive a ws-test session's agent state"
        );
        harness.window.unlisten(main_listener);
        secondary.unlisten(ws_listener);
    }

    #[tokio::test]
    async fn input_receipt_for_a_secondary_window_session_dispatches_on_that_window() {
        let mut harness = DirectRenderHarness::new(vec![]);
        let _secondary = add_secondary_owner_window(&harness);
        harness
            ._app
            .state::<crate::window_registry::WindowRegistry>()
            .set_owner(&harness.request.session_id, "ws-test");
        let app_handle = harness._app.handle().clone();
        let state = harness.state.clone();
        let session_id = harness.request.session_id.clone();
        let receipt = tokio::spawn(async move {
            crate::ipc::native_terminal::dispatch_native_terminal_receipt(
                &app_handle,
                &state,
                &session_id,
            )
            .await
        });
        let task =
            tokio::time::timeout(std::time::Duration::from_secs(5), harness.dispatched.recv())
                .await
                .expect("the receipt must be dispatched to a window main thread")
                .expect("dispatch channel open");
        task();
        let receipt = tokio::time::timeout(std::time::Duration::from_secs(5), receipt)
            .await
            .expect("the receipt must resolve once its main-thread task ran")
            .unwrap();
        assert!(
            receipt.is_ok(),
            "receipt for an attached session: {receipt:?}"
        );
        let dispatched = harness
            .window
            .state::<RenderDispatch>()
            .dispatch_windows
            .lock()
            .clone();
        assert_eq!(dispatched, vec!["ws-test".to_string()]);
    }

    #[tokio::test]
    async fn bounds_ipc_from_a_secondary_window_renders_on_that_window() {
        let mut harness =
            DirectRenderHarness::with_deferred_direct_frames(vec![SimulatedAcquisition::Frame]);
        harness._app.manage(harness.state.clone());
        harness
            .window
            .state::<RenderDispatch>()
            .require_deferred
            .store(false, Ordering::SeqCst);
        let secondary = add_secondary_owner_window(&harness);
        let bounds = harness.request.bounds;
        // The tab moved to ws-test: main no longer presents it and ws-test's surface does. Hosts
        // are per window, so the moved surface lives under ws-test's label.
        {
            let mut hosts = harness.state.hosts.lock();
            let session_id = harness.request.session_id.as_str();
            let viewers = hosts.get_mut(session_id).expect("harness installs a host");
            let host = viewers
                .hosts
                .remove("main")
                .expect("harness host is main's");
            viewers.size_driver = None;
            insert_viewer_host(&mut hosts, session_id, "ws-test", host);
        }

        let app_handle = harness._app.handle().clone();
        let command = crate::ipc::native_terminal::cmd_native_terminal_set_bounds(
            secondary.clone(),
            app_handle.state::<NativeTerminalSurfaceHostState>(),
            harness.request.session_id.clone(),
            crate::ipc::native_terminal::NativeTerminalLogicalRect {
                x: bounds.x,
                y: bounds.y,
                width: bounds.width,
                height: bounds.height,
            },
            bounds.scale_factor,
            None,
            None,
        );
        let mut command = Box::pin(command);
        assert!(futures_util::poll!(command.as_mut()).is_pending());
        harness.execute_dispatched().await;
        let receipt = tokio::time::timeout(std::time::Duration::from_secs(5), command)
            .await
            .expect("bounds IPC from ws-test must resolve on its presentation")
            .expect("bounds IPC from ws-test must succeed");
        assert!(receipt.presented);

        let dispatched = harness
            .window
            .state::<RenderDispatch>()
            .dispatch_windows
            .lock()
            .clone();
        assert!(
            !dispatched.is_empty(),
            "the deferred frame must be dispatched"
        );
        assert!(
            dispatched.iter().all(|label| label == "ws-test"),
            "bounds IPC from ws-test must render on ws-test, got {dispatched:?}"
        );
    }

    #[test]
    fn hit_testing_skips_sessions_the_filter_rejects() {
        let state = NativeTerminalSurfaceHostState::default();
        let bounds = LogicalBounds {
            x: 0.0,
            y: 0.0,
            width: 100.0,
            height: 100.0,
            scale_factor: 1.0,
        };
        for session_id in ["hit-a", "hit-b"] {
            state
                .prepare_session_layout(
                    NativeTerminalBoundsRequest {
                        session_id: session_id.into(),
                        bounds,
                    },
                    font_manager::derived_cell_metrics(),
                )
                .unwrap();
            let session = state.test_session(session_id);
            let mut session = session.lock();
            session.surface_attached = true;
            session.logical_bounds = Some(bounds);
        }
        assert_eq!(
            state.session_at_logical_point_matching(10.0, 10.0, |id| id == "hit-b"),
            Some("hit-b".to_string())
        );
        assert_eq!(
            state.session_at_logical_point_matching(10.0, 10.0, |_| false),
            None
        );
        assert_eq!(
            state.session_at_logical_point_matching(500.0, 10.0, |_| true),
            None
        );
        state.teardown();
    }

    #[tokio::test]
    async fn output_presents_when_browser_child_is_open() {
        // Given: dispatch is subscribed before output and the browser is already open.
        let mut harness = DirectRenderHarness::new(vec![SimulatedAcquisition::Frame]);
        harness
            .window
            .state::<RenderDispatch>()
            .require_deferred
            .store(false, Ordering::SeqCst);
        let _browser = harness
            ._app
            .get_window("main")
            .unwrap()
            .add_child(
                tauri::webview::WebviewBuilder::new(
                    "browser-regression",
                    tauri::WebviewUrl::default(),
                ),
                tauri::LogicalPosition::new(0.0, 0.0),
                tauri::LogicalSize::new(400.0, 300.0),
            )
            .unwrap();
        assert!(harness._app.get_webview_window("main").is_none());

        // When: the existing daemon attachment receives another output chunk.
        harness
            ._output
            .send(DaemonStreamMessage::Output {
                session_id: harness.request.session_id.clone().into(),
                sequence: 2,
                data: b"browser coexistence\r\n".to_vec().into(),
                metrics_read_unix_micros: None,
            })
            .await
            .unwrap();
        harness.execute_dispatched().await;

        // Then: the output pump still schedules and presents a terminal frame.
        assert_eq!(
            *harness.events.lock(),
            vec![FrameEvent::Acquire, FrameEvent::Presented]
        );
    }

    #[tokio::test]
    async fn synchronized_output_bounds_ipc_waits_for_actual_presentation() {
        // The native target defers every direct render, so the acknowledgement can only come from
        // the GPU pass that paints the frame the transaction releases.
        let mut harness = DirectRenderHarness::with_deferred_direct_frames(vec![
            SimulatedAcquisition::Frame,
            SimulatedAcquisition::Frame,
        ]);
        harness._app.manage(harness.state.clone());
        harness
            .window
            .state::<RenderDispatch>()
            .require_deferred
            .store(false, Ordering::SeqCst);
        // Settle the surface's first frame before the transaction opens, so the only paint left to
        // observe is the replacement frame the transaction releases.
        harness
            .state
            .render(&harness.window, harness.request.clone())
            .unwrap();
        harness.execute_dispatched().await;
        harness.events.lock().clear();
        harness
            .state
            .with_session_terminal(&harness.request.session_id, |terminal| {
                terminal.feed_str("\x1b[?2026hpartial")
            })
            .unwrap();
        let bounds = harness.request.bounds;
        let app_handle = harness._app.handle().clone();
        let mut command = Box::pin(crate::ipc::native_terminal::cmd_native_terminal_set_bounds(
            harness.window.clone(),
            app_handle.state::<NativeTerminalSurfaceHostState>(),
            harness.request.session_id.clone(),
            crate::ipc::native_terminal::NativeTerminalLogicalRect {
                x: bounds.x,
                y: bounds.y,
                width: bounds.width,
                height: bounds.height,
            },
            bounds.scale_factor,
            None,
            None,
        ));

        assert!(
            futures_util::poll!(command.as_mut()).is_pending(),
            "bounds IPC must not acknowledge an unpresented replacement surface"
        );
        assert!(harness.events.lock().is_empty());

        harness
            ._output
            .send(DaemonStreamMessage::Output {
                session_id: harness.request.session_id.clone().into(),
                sequence: 2,
                data: b"\rcomplete\x1b[?2026l".to_vec().into(),
                metrics_read_unix_micros: None,
            })
            .await
            .unwrap();
        // The transaction has ended: the pump's frame is presented by its GPU pass, and that
        // presentation is the only signal the bounds IPC accepts.
        harness.execute_dispatched().await;
        let receipt = tokio::time::timeout(std::time::Duration::from_secs(5), command)
            .await
            .unwrap()
            .unwrap();
        assert!(receipt.presented);
        assert!(!receipt.render_deferred);
        assert_eq!(
            *harness.events.lock(),
            vec![FrameEvent::Acquire, FrameEvent::Presented]
        );
    }

    #[tokio::test]
    async fn deferred_bounds_retry_does_not_restore_obsolete_width() {
        for newest_finishes_first in [false, true] {
            let mut harness = DirectRenderHarness::with_deferred_direct_frames(vec![
                SimulatedAcquisition::Frame,
                SimulatedAcquisition::Frame,
                SimulatedAcquisition::Frame,
            ]);
            harness._app.manage(harness.state.clone());
            harness
                .window
                .state::<RenderDispatch>()
                .require_deferred
                .store(false, Ordering::SeqCst);
            // Settle the surface's first frame before the transaction opens, so the only paint
            // left to observe is the replacement frame the transaction releases.
            harness
                .state
                .render(&harness.window, harness.request.clone())
                .unwrap();
            harness.execute_dispatched().await;
            let resizes = Arc::new(Mutex::new(Vec::new()));
            let recorded = Arc::clone(&resizes);
            assert!(harness
                .state
                .set_pty_resize_sink_if_absent(Arc::new(move |_, cols, rows| {
                    recorded.lock().push((cols, rows));
                })));
            harness
                .state
                .with_session_terminal(&harness.request.session_id, |terminal| {
                    terminal.feed_str("\x1b[?2026hpartial")
                })
                .unwrap();
            let app_handle = harness._app.handle().clone();
            let mut old_command =
                Box::pin(crate::ipc::native_terminal::cmd_native_terminal_set_bounds(
                    harness.window.clone(),
                    app_handle.state::<NativeTerminalSurfaceHostState>(),
                    harness.request.session_id.clone(),
                    crate::ipc::native_terminal::NativeTerminalLogicalRect {
                        x: 0.0,
                        y: 0.0,
                        width: 640.0,
                        height: 480.0,
                    },
                    1.0,
                    None,
                    None,
                ));
            assert!(futures_util::poll!(old_command.as_mut()).is_pending());
            let mut latest_command =
                Box::pin(crate::ipc::native_terminal::cmd_native_terminal_set_bounds(
                    harness.window.clone(),
                    app_handle.state::<NativeTerminalSurfaceHostState>(),
                    harness.request.session_id.clone(),
                    crate::ipc::native_terminal::NativeTerminalLogicalRect {
                        x: 0.0,
                        y: 0.0,
                        width: 900.0,
                        height: 480.0,
                    },
                    1.0,
                    None,
                    None,
                ));
            assert!(futures_util::poll!(latest_command.as_mut()).is_pending());

            let mut updates = harness
                .state
                .subscribe_session_update(&harness.request.session_id)
                .unwrap();
            harness
                ._output
                .send(DaemonStreamMessage::Output {
                    session_id: harness.request.session_id.clone().into(),
                    sequence: 2,
                    data: b"\rcomplete\x1b[?2026l".to_vec().into(),
                    metrics_read_unix_micros: None,
                })
                .await
                .unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(5), updates.changed())
                .await
                .unwrap()
                .unwrap();
            // The transaction has ended: the pump's frame is presented by its GPU pass, and that
            // presentation resolves both outstanding bounds requests.
            harness.execute_dispatched().await;
            let (old_receipt, latest) =
                tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    if newest_finishes_first {
                        let latest = latest_command.await.unwrap();
                        (old_command.await.unwrap(), latest)
                    } else {
                        let old_receipt = old_command.await.unwrap();
                        assert_eq!(
                            harness
                                .state
                                .session_logical_bounds(&harness.request.session_id)
                                .unwrap()
                                .width,
                            900.0
                        );
                        (old_receipt, latest_command.await.unwrap())
                    }
                })
                .await
                .unwrap();

            assert!(latest.presented);
            assert!(old_receipt.presented);
            assert_eq!(
                harness
                    .state
                    .session_logical_bounds(&harness.request.session_id)
                    .unwrap()
                    .width,
                900.0
            );
            assert_eq!(
                viewer_host(
                    &harness.state.hosts.lock(),
                    &harness.request.session_id,
                    "main"
                )
                .unwrap()
                .logical_bounds
                .unwrap()
                .width,
                900.0
            );
            assert_eq!(
                harness
                    .state
                    .with_session_terminal(&harness.request.session_id, |terminal| {
                        terminal.dimensions()
                    })
                    .unwrap(),
                (latest.cols, latest.rows)
            );
            assert_eq!(
                resizes.lock().last().copied(),
                Some((latest.cols, latest.rows))
            );
        }
    }

    #[tokio::test]
    async fn synchronized_output_bounds_ipc_finishes_on_detach_or_stream_end() {
        for detach in [false, true] {
            let mut harness =
                DirectRenderHarness::with_deferred_direct_frames(vec![SimulatedAcquisition::Frame]);
            harness._app.manage(harness.state.clone());
            harness
                .window
                .state::<RenderDispatch>()
                .require_deferred
                .store(false, Ordering::SeqCst);
            harness
                .state
                .with_session_terminal(&harness.request.session_id, |terminal| {
                    terminal.feed_str("\x1b[?2026hpartial")
                })
                .unwrap();
            let bounds = harness.request.bounds;
            let app_handle = harness._app.handle().clone();
            let mut command =
                Box::pin(crate::ipc::native_terminal::cmd_native_terminal_set_bounds(
                    harness.window.clone(),
                    app_handle.state::<NativeTerminalSurfaceHostState>(),
                    harness.request.session_id.clone(),
                    crate::ipc::native_terminal::NativeTerminalLogicalRect {
                        x: bounds.x,
                        y: bounds.y,
                        width: bounds.width,
                        height: bounds.height,
                    },
                    bounds.scale_factor,
                    None,
                    None,
                ));
            assert!(futures_util::poll!(command.as_mut()).is_pending());

            if detach {
                harness.state.detach_session(&harness.request.session_id);
            } else {
                let (replacement, _) = tokio::sync::mpsc::channel(1);
                drop(std::mem::replace(&mut harness._output, replacement));
                // The stream ends with the transaction still open: the pump's own frame is the
                // paint that finishes the request, so run its GPU pass before awaiting it.
                harness.execute_dispatched().await;
            }
            let result = tokio::time::timeout(std::time::Duration::from_secs(5), command)
                .await
                .expect("termination must wake the outstanding bounds request");

            if detach {
                assert!(result.is_err());
                assert_eq!(*harness.events.lock(), vec![FrameEvent::Destroyed]);
            } else {
                assert!(result.unwrap().presented);
                assert_eq!(
                    *harness.events.lock(),
                    vec![FrameEvent::Acquire, FrameEvent::Presented]
                );
            }
        }
    }

    #[tokio::test]
    async fn unpresented_bounds_ipc_returns_after_wait_bound_with_geometry_applied() {
        let harness = DirectRenderHarness::new(vec![SimulatedAcquisition::Frame]);
        harness._app.manage(harness.state.clone());
        harness
            .window
            .state::<RenderDispatch>()
            .require_deferred
            .store(false, Ordering::SeqCst);
        // An open synchronized-output transaction drops every frame without a presentation and,
        // with no further output, nothing else would ever wake the request.
        harness
            .state
            .with_session_terminal(&harness.request.session_id, |terminal| {
                terminal.feed_str("\x1b[?2026hpartial")
            })
            .unwrap();
        let narrowed_width = harness.request.bounds.width / 2.0;
        let command = crate::ipc::native_terminal::cmd_native_terminal_set_bounds(
            harness.window.clone(),
            harness._app.state::<NativeTerminalSurfaceHostState>(),
            harness.request.session_id.clone(),
            crate::ipc::native_terminal::NativeTerminalLogicalRect {
                x: harness.request.bounds.x,
                y: harness.request.bounds.y,
                width: narrowed_width,
                height: harness.request.bounds.height,
            },
            harness.request.bounds.scale_factor,
            None,
            None,
        );

        let receipt = tokio::time::timeout(std::time::Duration::from_secs(5), command)
            .await
            .expect("an unpresentable frame must not hold the bounds request open")
            .unwrap();

        assert!(!receipt.presented);
        assert!(receipt.render_deferred);
        assert_eq!(
            harness
                .state
                .session_logical_bounds(&harness.request.session_id)
                .unwrap()
                .width,
            narrowed_width
        );
        assert_eq!(
            harness
                .state
                .with_session_terminal(&harness.request.session_id, |terminal| {
                    terminal.dimensions()
                })
                .unwrap(),
            (receipt.cols, receipt.rows)
        );
    }

    #[tokio::test]
    async fn synchronized_output_pump_presents_only_the_completed_redraw() {
        let mut harness = DirectRenderHarness::new(vec![SimulatedAcquisition::Frame]);
        harness
            .window
            .state::<RenderDispatch>()
            .require_deferred
            .store(false, Ordering::SeqCst);
        let mut updates = harness
            .state
            .subscribe_session_update(&harness.request.session_id)
            .unwrap();
        for (sequence, data) in [
            (2, b"\x1b[?2026h\x1b[2J\x1b[Hpartial".as_slice()),
            (3, b"\rcomplete\x1b[?2026l".as_slice()),
        ] {
            harness
                ._output
                .send(DaemonStreamMessage::Output {
                    session_id: harness.request.session_id.clone().into(),
                    sequence,
                    data: data.to_vec().into(),
                    metrics_read_unix_micros: None,
                })
                .await
                .unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(5), updates.changed())
                .await
                .unwrap()
                .unwrap();
            harness.execute_dispatched().await;
            if sequence == 2 {
                assert!(
                    harness.events.lock().is_empty(),
                    "the output pump must retain the last complete frame"
                );
                assert!(!harness
                    .state
                    .is_session_render_pending(&harness.request.session_id));
                assert!(
                    harness.dispatched.try_recv().is_err(),
                    "no retry spin during synchronized output"
                );
            }
        }
        assert_eq!(
            *harness.events.lock(),
            vec![FrameEvent::Acquire, FrameEvent::Presented]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn synchronized_output_pump_recovers_a_missing_end_without_more_output() {
        let mut harness = DirectRenderHarness::new(vec![SimulatedAcquisition::Frame]);
        harness
            .window
            .state::<RenderDispatch>()
            .require_deferred
            .store(false, Ordering::SeqCst);
        let mut updates = harness
            .state
            .subscribe_session_update(&harness.request.session_id)
            .unwrap();
        harness
            ._output
            .send(DaemonStreamMessage::Output {
                session_id: harness.request.session_id.clone().into(),
                sequence: 2,
                data: b"\x1b[?2026hpartial".to_vec().into(),
                metrics_read_unix_micros: None,
            })
            .await
            .unwrap();
        updates.changed().await.unwrap();
        harness.execute_dispatched().await;
        assert!(harness.events.lock().is_empty());

        tokio::time::advance(std::time::Duration::from_secs(1)).await;
        harness.execute_dispatched().await;

        assert!(!harness
            .state
            .with_session_terminal(&harness.request.session_id, |terminal| terminal
                .synchronized_output_enabled())
            .unwrap());
        assert_eq!(
            *harness.events.lock(),
            vec![FrameEvent::Acquire, FrameEvent::Presented]
        );
    }

    #[tokio::test]
    async fn synchronized_output_does_not_present_partial_redraw() {
        let harness = DirectRenderHarness::new(vec![
            SimulatedAcquisition::Frame,
            SimulatedAcquisition::Frame,
        ]);
        // Establish the resized grid before the application starts its redraw.
        assert!(
            harness
                .state
                .render(&harness.window, harness.request.clone())
                .unwrap()
                .presented
        );
        harness.events.lock().clear();
        harness
            .state
            .with_session_terminal(&harness.request.session_id, |terminal| {
                terminal.feed_str("\x1b[?2026h\x1b[2J\x1b[Hpartial redraw")
            })
            .unwrap();

        let receipt = harness
            .state
            .render(&harness.window, harness.request.clone())
            .unwrap();

        assert!(
            !receipt.presented,
            "an unfinished synchronized redraw must not reach presentation"
        );
        assert!(
            harness.events.lock().is_empty(),
            "keep the previous drawable without acquiring another"
        );
        assert!(
            !harness
                .state
                .is_session_render_pending(&harness.request.session_id),
            "a protocol-deferred frame must not enter the dropped-frame retry loop"
        );

        harness
            .state
            .with_session_terminal(&harness.request.session_id, |terminal| {
                terminal.feed_str("\rcomplete redraw\x1b[?2026l")
            })
            .unwrap();
        assert!(
            harness
                .state
                .render(&harness.window, harness.request.clone())
                .unwrap()
                .presented
        );
        assert_eq!(
            *harness.events.lock(),
            vec![FrameEvent::Acquire, FrameEvent::Presented]
        );
    }

    #[tokio::test]
    async fn direct_execution_characterization() {
        let harness = DirectRenderHarness::new(vec![
            SimulatedAcquisition::Frame,
            SimulatedAcquisition::Frame,
        ]);
        let receipt = harness.scroll_once().unwrap();
        assert!(receipt.presented);
        assert!(receipt.cols > 0 && receipt.rows > 0);
        let focused = harness
            .state
            .set_focus(&harness.window, &harness.request.session_id, true)
            .unwrap();
        assert!(focused.presented);
        assert!(
            harness
                .state
                .test_session(&harness.request.session_id)
                .lock()
                .focused
        );
        assert!(!harness
            .state
            .is_session_render_pending(&harness.request.session_id));
        assert_eq!(
            *harness.events.lock(),
            vec![
                FrameEvent::Acquire,
                FrameEvent::Presented,
                FrameEvent::Acquire,
                FrameEvent::Presented
            ]
        );
        harness.state.detach_session(&harness.request.session_id);
        assert!(matches!(
            harness
                .state
                .render(&harness.window, harness.request.clone()),
            Err(NativeTerminalError::SessionDetached(_))
        ));
    }

    #[tokio::test]
    async fn one_shot_render_requeues_when_frame_is_dropped() {
        let mut harness = DirectRenderHarness::new(vec![
            SimulatedAcquisition::Dropped,
            SimulatedAcquisition::Frame,
        ]);
        let receipt = harness.scroll_once().unwrap();
        assert!(
            !receipt.presented,
            "original direct receipt must remain dropped"
        );
        assert_eq!(
            *harness.events.lock(),
            vec![FrameEvent::Acquire, FrameEvent::Dropped]
        );
        assert!(
            harness
                .state
                .is_session_render_pending(&harness.request.session_id),
            "dropped direct frame must rearm the attached session coordinator"
        );
        harness.execute_dispatched().await;
        assert_eq!(
            *harness.events.lock(),
            vec![
                FrameEvent::Acquire,
                FrameEvent::Dropped,
                FrameEvent::Acquire,
                FrameEvent::Presented
            ]
        );
        assert!(!harness
            .state
            .is_session_render_pending(&harness.request.session_id));
        assert!(harness.dispatched.try_recv().is_err());
        eprintln!("D5_ENTRY: attached daemon history -> scroll_attached_native_terminal -> public render -> Timeout -> original presented=false -> deferred dispatch -> begin_render -> ownership/snapshot -> acquisition success -> presented -> finish_render idle; events={:?}", *harness.events.lock());
    }

    #[tokio::test]
    async fn direct_retry_recovers_lost_then_timeout() {
        let mut harness = DirectRenderHarness::new(vec![
            SimulatedAcquisition::NeedsReconfigure,
            SimulatedAcquisition::Dropped,
            SimulatedAcquisition::Frame,
        ]);
        assert!(!harness.scroll_once().unwrap().presented);
        harness.execute_dispatched().await;
        assert_eq!(
            *harness.events.lock(),
            vec![
                FrameEvent::Acquire,
                FrameEvent::Reconfigure,
                FrameEvent::Acquire,
                FrameEvent::Dropped,
                FrameEvent::Acquire,
                FrameEvent::Presented
            ]
        );
        assert!(!harness
            .state
            .is_session_render_pending(&harness.request.session_id));
        assert!(harness.dispatched.try_recv().is_err());
    }

    #[tokio::test]
    async fn persistent_drop_must_not_immediately_redispatch() {
        // A surface that keeps refusing a drawable (Metal `Timeout`, or an occluded window)
        // must re-arm on the frame clock. Enqueueing the retry inline turns a transient
        // compositor stall into an unbounded main-thread spin.
        let harness = DirectRenderHarness::new(
            (0..8)
                .map(|_| SimulatedAcquisition::Dropped)
                .collect::<Vec<_>>(),
        );
        // Timed from before the frame, because the clock measures the budget from frame START:
        // the frame's own cost counts toward the interval, which is the point of a frame clock.
        // An earlier revision timed only the post-frame window, which was correct against a fixed
        // post-frame sleep but contradicts clock-based pacing.
        let started = std::time::Instant::now();
        assert!(!harness.scroll_once().unwrap().presented);
        harness.await_submissions().await;
        let waited = started.elapsed();
        assert!(
            waited >= RETRY_FRAME_INTERVAL,
            "a dropped frame must not retry before one frame interval has passed since the frame began, never re-dispatch inline; waited {waited:?}"
        );
        // No assertion that the queue is empty: eight drops are scripted, so a further retry is
        // legitimately pending here. The deterministic proof of the pacing policy itself lives in
        // frame_clock_tests; this test pins that the dispatch path actually consults the clock.
    }

    #[tokio::test]
    async fn occluded_surface_suspends_instead_of_retrying() {
        // Only ONE acquisition is scripted: a retry would drain the deque and panic, so this
        // fails loudly if occlusion is treated as a transient drop.
        let mut harness = DirectRenderHarness::new(vec![SimulatedAcquisition::Occluded]);
        let receipt = harness.scroll_once().unwrap();
        assert!(!receipt.presented);
        assert!(
            receipt.render_suspended,
            "an occluded surface must report suspension, not a plain dropped frame"
        );
        assert!(
            !harness
                .state
                .is_session_render_pending(&harness.request.session_id),
            "an occluded surface must not arm a retry; it wakes on a visibility command"
        );
        harness.await_submissions().await;
        assert!(
            harness.dispatched.try_recv().is_err(),
            "occlusion must cost zero further dispatches until visibility returns"
        );
    }

    #[tokio::test]
    async fn a_suspended_surface_renders_again_when_output_returns() {
        // Suspension must not be a one-way door. The test above proves occlusion arms no retry,
        // which is only half the contract: if suspending also latched the coordinator, the pane
        // would go dark permanently instead of waking, which is worse than the spin it replaced.
        let harness = DirectRenderHarness::new(vec![
            SimulatedAcquisition::Occluded,
            SimulatedAcquisition::Frame,
        ]);

        let suspended = harness.scroll_once().unwrap();
        assert!(suspended.render_suspended);
        assert!(!suspended.presented);

        // Not scroll_once again: it asserts the VT offset moved, and we are already at Top.
        // Driving render directly is what a visibility command ultimately does anyway.
        let resumed = harness
            .state
            .render(&harness.window, harness.request.clone())
            .unwrap();
        assert!(
            resumed.presented,
            "output arriving after an occluded frame must present, not stay suspended"
        );
        assert!(
            !resumed.render_suspended,
            "a surface that presented is no longer suspended"
        );
    }

    #[tokio::test]
    async fn direct_retry_scheduled_timeout_rearms_without_inline_recursion() {
        let mut harness = DirectRenderHarness::new(vec![
            SimulatedAcquisition::Dropped,
            SimulatedAcquisition::Dropped,
            SimulatedAcquisition::Frame,
        ]);
        assert!(!harness.scroll_once().unwrap().presented);
        harness.execute_dispatched().await;
        assert!(harness
            .state
            .is_session_render_pending(&harness.request.session_id));
        harness.execute_dispatched().await;
        assert_eq!(
            *harness.events.lock(),
            vec![
                FrameEvent::Acquire,
                FrameEvent::Dropped,
                FrameEvent::Acquire,
                FrameEvent::Dropped,
                FrameEvent::Acquire,
                FrameEvent::Presented
            ]
        );
        assert!(!harness
            .state
            .is_session_render_pending(&harness.request.session_id));
        assert!(harness.dispatched.try_recv().is_err());
    }

    #[tokio::test]
    async fn direct_retry_focus_preserves_dropped_receipt() {
        let mut harness = DirectRenderHarness::new(vec![
            SimulatedAcquisition::Dropped,
            SimulatedAcquisition::Frame,
        ]);
        let receipt = harness
            .state
            .set_focus(&harness.window, &harness.request.session_id, true)
            .unwrap();
        assert!(!receipt.presented);
        assert!(
            harness
                .state
                .test_session(&harness.request.session_id)
                .lock()
                .focused
        );
        harness.execute_dispatched().await;
        assert_eq!(
            *harness.events.lock(),
            vec![
                FrameEvent::Acquire,
                FrameEvent::Dropped,
                FrameEvent::Acquire,
                FrameEvent::Presented
            ]
        );
        assert!(!harness
            .state
            .is_session_render_pending(&harness.request.session_id));
    }

    #[tokio::test]
    async fn direct_retry_detach_or_close_before_dispatch_cannot_reveal_or_resurrect() {
        for close in [false, true] {
            let mut harness = DirectRenderHarness::new(vec![
                SimulatedAcquisition::Dropped,
                SimulatedAcquisition::Frame,
            ]);
            let coordinator = harness
                .state
                .session_render_coordinator(&harness.request.session_id)
                .unwrap();
            assert!(!harness.scroll_once().unwrap().presented);
            if close {
                harness.state.close_session(&harness.request.session_id);
            } else {
                harness.state.detach_session(&harness.request.session_id);
            }
            harness.execute_dispatched().await;
            assert_eq!(
                *harness.events.lock(),
                vec![
                    FrameEvent::Acquire,
                    FrameEvent::Dropped,
                    FrameEvent::Destroyed
                ]
            );
            assert!(!harness.state.has_session_host(&harness.request.session_id));
            assert!(matches!(
                harness
                    .state
                    .ensure_surface_attached(&harness.request.session_id),
                Err(NativeTerminalError::SessionDetached(_))
            ));
            assert!(!coordinator.is_render_pending());
            assert!(harness.dispatched.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn direct_retry_fatal_errors_do_not_loop() {
        for focus in [false, true] {
            let mut harness = DirectRenderHarness::new(vec![SimulatedAcquisition::Fatal]);
            let result = if focus {
                harness
                    .state
                    .set_focus(&harness.window, &harness.request.session_id, true)
            } else {
                harness.scroll_once()
            };
            assert!(matches!(result, Err(NativeTerminalError::OutOfMemory)));
            assert_eq!(*harness.events.lock(), vec![FrameEvent::Acquire]);
            assert!(!harness
                .state
                .is_session_render_pending(&harness.request.session_id));
            assert!(harness.dispatched.try_recv().is_err());
        }
        let mut harness = DirectRenderHarness::new(vec![
            SimulatedAcquisition::Dropped,
            SimulatedAcquisition::Fatal,
        ]);
        assert!(!harness.scroll_once().unwrap().presented);
        harness.execute_dispatched().await;
        assert_eq!(
            *harness.events.lock(),
            vec![
                FrameEvent::Acquire,
                FrameEvent::Dropped,
                FrameEvent::Acquire
            ]
        );
        assert!(!harness
            .state
            .is_session_render_pending(&harness.request.session_id));
        assert!(harness.dispatched.try_recv().is_err());
    }

    #[tokio::test]
    async fn direct_retry_coalesces_with_existing_pending_render() {
        let mut harness = DirectRenderHarness::new(vec![
            SimulatedAcquisition::Dropped,
            SimulatedAcquisition::Frame,
        ]);
        // A real independent preedit request supplies the already-pending frame, not the missing retry.
        harness
            .window
            .state::<RenderDispatch>()
            .require_deferred
            .store(false, Ordering::SeqCst);
        harness
            .state
            .set_preedit(
                &harness.window,
                &harness.request.session_id,
                Some("x".into()),
            )
            .unwrap();
        harness
            .window
            .state::<RenderDispatch>()
            .require_deferred
            .store(true, Ordering::SeqCst);
        assert!(harness
            .state
            .is_session_render_pending(&harness.request.session_id));
        assert!(!harness.scroll_once().unwrap().presented);
        harness.execute_dispatched().await;
        assert_eq!(
            *harness.events.lock(),
            vec![
                FrameEvent::Acquire,
                FrameEvent::Dropped,
                FrameEvent::Acquire,
                FrameEvent::Presented
            ]
        );
        assert!(!harness
            .state
            .is_session_render_pending(&harness.request.session_id));
        assert!(
            harness.dispatched.try_recv().is_err(),
            "the direct drop must not submit duplicate work"
        );
    }

    fn redraw_test_attachment(session_id: &str, epoch: u64) -> DaemonAttachment {
        let (_tx, messages) = tokio::sync::mpsc::channel(1);
        DaemonAttachment {
            session_id: session_id.into(),
            epoch,
            start_sequence: Some(1),
            end_sequence: Some(1),
            gap: None,
            history: bytes::Bytes::from(b"retained screen".to_vec()),
            history_segments: Vec::new(),
            pty_cols: Some(80),
            pty_rows: Some(24),
            remote_generation: None,
            vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
            messages,
            stream_task: tokio::spawn(std::future::pending()),
        }
    }

    #[tokio::test]
    async fn rebuilt_attach_asks_the_program_to_repaint_but_fresh_startup_does_not() {
        let state = NativeTerminalSurfaceHostState::default();
        let redraws = Arc::new(Mutex::new(Vec::new()));
        let observed = Arc::clone(&redraws);
        assert!(
            state.set_pty_redraw_sink_if_absent(Arc::new(move |id, cols, rows| {
                observed.lock().push((id.to_string(), cols, rows));
            }))
        );

        state.mark_pending_startup("fresh");
        state
            .attach_daemon_attachment::<tauri::Wry>(
                "fresh",
                redraw_test_attachment("fresh", 1),
                None,
            )
            .expect("fresh attach");
        assert!(
            redraws.lock().is_empty(),
            "a freshly spawned program paints on its own"
        );

        // Window restart: no resident grid, history replayed into a new one.
        state
            .attach_daemon_attachment::<tauri::Wry>("cold", redraw_test_attachment("cold", 1), None)
            .expect("cold attach");
        assert_eq!(*redraws.lock(), vec![("cold".to_string(), 80, 24)]);

        // Resident grid rebuilt because the PTY lifetime changed (new epoch).
        redraws.lock().clear();
        state.detach_session("cold");
        state
            .attach_daemon_attachment::<tauri::Wry>("cold", redraw_test_attachment("cold", 2), None)
            .expect("rebuild attach");
        assert_eq!(*redraws.lock(), vec![("cold".to_string(), 80, 24)]);
        state.teardown();
    }

    #[tokio::test]
    async fn warm_return_reasserts_pty_size_without_replaying_terminal() {
        let state = NativeTerminalSurfaceHostState::default();
        let session_id = "warm-return-size";
        let bounds = LogicalBounds {
            x: 0.0,
            y: 0.0,
            width: 800.0,
            height: 480.0,
            scale_factor: 1.0,
        };
        let (_tx, messages) = tokio::sync::mpsc::channel(1);
        state
            .attach_daemon_attachment_with_bounds::<tauri::Wry>(
                session_id,
                DaemonAttachment {
                    session_id: session_id.into(),
                    epoch: 1,
                    start_sequence: Some(1),
                    end_sequence: Some(1),
                    gap: None,
                    history: bytes::Bytes::from(b"retained screen".to_vec()),
                    history_segments: Vec::new(),
                    pty_cols: Some(80),
                    pty_rows: Some(24),
                    remote_generation: None,
                    vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
                    messages,
                    stream_task: tokio::spawn(std::future::pending()),
                },
                None,
                Some(bounds),
            )
            .expect("attach");
        let before = state.snapshot_for_session(session_id).unwrap().unwrap();
        state.detach_session(session_id);
        let resizes = Arc::new(Mutex::new(Vec::new()));
        let observed = Arc::clone(&resizes);
        state.set_pty_resize_sink_if_absent(Arc::new(move |_, cols, rows| {
            observed.lock().push((cols, rows));
        }));

        assert!(state
            .reattach_existing_session_with_bounds(session_id, Some(bounds))
            .unwrap());

        let after = state.snapshot_for_session(session_id).unwrap().unwrap();
        assert_eq!(*resizes.lock(), vec![(before.cols, before.rows)]);
        assert_eq!(before, after);
        state.teardown();
    }

    #[test]
    fn hibernated_scrollback_rebuilds_every_row_of_the_dropped_terminal() {
        let mut terminal = NativeTerminal::new(80, 24).unwrap();
        terminal.set_scrollback_limit_lines(Some(50_000)).unwrap();
        let output: String = (1..=6_000)
            .map(|n| format!("kept line {n:05}\r\n"))
            .collect();
        terminal.feed(output.as_bytes()).unwrap();
        terminal.feed(b"\x1b[1mprompt$ ").unwrap();

        let scrollback = HibernatedScrollback::capture(&terminal).unwrap();
        assert!(scrollback.compressed_bytes() < output.len());
        let rebuilt = scrollback.terminal().unwrap();

        let rows = terminal.scrollback_rows().unwrap() + 24;
        assert!(rows > 6_000, "more rows than the daemon retains: {rows}");
        assert_eq!(rebuilt.scrollback_rows().unwrap() + 24, rows);
        let first_row = rebuilt.screen_row_text(0).unwrap();
        assert!(first_row.starts_with("kept line 00001"), "{first_row:?}");
        for row in 0..rows {
            assert_eq!(
                rebuilt.screen_row_text(row).unwrap(),
                terminal.screen_row_text(row).unwrap(),
                "row {row}"
            );
        }
    }

    #[test]
    fn an_alternate_screen_is_left_to_the_daemon_replay() {
        let mut terminal = NativeTerminal::new(80, 24).unwrap();
        terminal
            .feed(b"primary\r\n\x1b[?1049hfull-screen app")
            .unwrap();
        assert_eq!(HibernatedScrollback::capture(&terminal), None);
    }

    #[test]
    fn a_hibernated_reattach_reserves_the_kept_scrollback_and_its_cursor() {
        let state = NativeTerminalSurfaceHostState::default();
        let metrics = font_manager::derived_cell_metrics();
        let request = |session_id: &str| NativeTerminalBoundsRequest {
            session_id: session_id.into(),
            bounds: LogicalBounds {
                x: 0.0,
                y: 0.0,
                width: 800.0,
                height: 480.0,
                scale_factor: 1.0,
            },
        };
        let mut terminal = NativeTerminal::new(80, 24).unwrap();
        terminal.feed(b"kept before hibernation\r\n").unwrap();
        let record = |session_id: &str, scrollback| HibernatedSessionRecord {
            session_id: session_id.into(),
            backend_session_id: session_id.into(),
            daemon_epoch: 9,
            last_sequence: Some(42),
            hibernated_at: std::time::Instant::now(),
            scrollback,
        };
        let kept = HibernatedScrollback::capture(&terminal).map(Arc::new);
        assert!(kept.is_some());

        let resumed = record("resumed", kept);
        state
            .prepare_hibernated_session_layout(request("resumed"), metrics, &resumed)
            .unwrap();
        let token = state
            .begin_replay_request_with_tuple("resumed", None)
            .unwrap();
        // The attach asks only for what the daemon produced after the kept grid.
        assert_eq!((token.last_sequence, token.epoch), (Some(42), 9));
        let first_row = state
            .with_session_history("resumed", |terminal| terminal.screen_row_text(0))
            .unwrap();
        assert!(
            first_row.starts_with("kept before hibernation"),
            "{first_row:?}"
        );

        // Without kept scrollback the reservation is empty and the attach replays in full.
        let replayed = record("replayed", None);
        state
            .prepare_hibernated_session_layout(request("replayed"), metrics, &replayed)
            .unwrap();
        let token = state
            .begin_replay_request_with_tuple("replayed", None)
            .unwrap();
        assert_eq!((token.last_sequence, token.epoch), (None, 0));
        state.teardown();
    }

    #[tokio::test]
    async fn hibernated_reattach_with_gap_preserves_active_rows_across_clear_and_seed() {
        let state = NativeTerminalSurfaceHostState::default();
        let metrics = font_manager::derived_cell_metrics();
        let request = |session_id: &str| NativeTerminalBoundsRequest {
            session_id: session_id.into(),
            bounds: LogicalBounds {
                x: 0.0,
                y: 0.0,
                width: 800.0,
                height: 480.0,
                scale_factor: 1.0,
            },
        };

        let mut source = NativeTerminal::new(80, 24).unwrap();
        source.set_scrollback_limit_lines(Some(50_000)).unwrap();
        let kept_output: String = (1..=100).map(|n| format!("kept line {n:04}\r\n")).collect();
        source.feed(kept_output.as_bytes()).unwrap();
        let kept = HibernatedScrollback::capture(&source)
            .map(Arc::new)
            .unwrap();

        // Case 1: ConPTY-style `\x1b[2J\x1b[1;1H` replay across a same-epoch ReplayGap.
        let record_conpty = HibernatedSessionRecord {
            session_id: "hib-gap-conpty".into(),
            backend_session_id: "hib-gap-conpty".into(),
            daemon_epoch: 7,
            last_sequence: Some(100),
            hibernated_at: std::time::Instant::now(),
            scrollback: Some(Arc::clone(&kept)),
        };
        state
            .prepare_hibernated_session_layout(request("hib-gap-conpty"), metrics, &record_conpty)
            .unwrap();
        let token = state
            .begin_replay_request_with_tuple("hib-gap-conpty", None)
            .unwrap();
        let (_tx1, messages1) = tokio::sync::mpsc::channel(4);
        let offer_conpty = DaemonAttachment {
            session_id: "hib-gap-conpty".into(),
            epoch: 7,
            start_sequence: Some(500),
            end_sequence: Some(505),
            gap: Some(crate::terminal::ReplayGap {
                requested_after_sequence: 100,
                available_from_sequence: 500,
            }),
            history: bytes::Bytes::from_static(b"\x1b[2J\x1b[1;1Hafter-gap-conpty\r\n"),
            history_segments: Vec::new(),
            pty_cols: Some(80),
            pty_rows: Some(24),
            remote_generation: None,
            vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
            messages: messages1,
            stream_task: tokio::spawn(std::future::pending()),
        };
        state
            .attach_daemon_attachment_with_client_and_token::<tauri::Wry>(
                "hib-gap-conpty",
                offer_conpty,
                None,
                None,
                Some(token),
            )
            .unwrap();
        state
            .with_session_history("hib-gap-conpty", |terminal| {
                assert_eq!(
                    terminal.search_grid("kept line 0001", true)?.len(),
                    1,
                    "first scrollback line must survive gap replay"
                );
                assert_eq!(
                    terminal.search_grid("kept line 0100", true)?.len(),
                    1,
                    "active-viewport line must survive ConPTY \\x1b[2J\\x1b[1;1H gap replay"
                );
                assert_eq!(
                    terminal.search_grid("output stream resynced", false)?.len(),
                    1,
                    "resync notice must survive ConPTY gap replay"
                );
                assert_eq!(
                    terminal.search_grid("after-gap-conpty", true)?.len(),
                    1,
                    "post-gap output must land after the resync"
                );
                Ok(())
            })
            .unwrap();

        // Case 2: ScreenMirror `reconstruction_bytes()` seed (which begins with `\x1b[3g...\x1b[H`)
        // replayed at a taller segment height (100x36 > 80x24) across a same-epoch ReplayGap.
        let mut mirror = NativeTerminal::new(100, 36).unwrap();
        mirror.feed(b"post-gap-mirror-seed\r\n").unwrap();
        let seed_bytes = mirror.reconstruction_bytes().unwrap();

        let record_seed = HibernatedSessionRecord {
            session_id: "hib-gap-seed".into(),
            backend_session_id: "hib-gap-seed".into(),
            daemon_epoch: 7,
            last_sequence: Some(100),
            hibernated_at: std::time::Instant::now(),
            scrollback: Some(Arc::clone(&kept)),
        };
        state
            .prepare_hibernated_session_layout(request("hib-gap-seed"), metrics, &record_seed)
            .unwrap();
        let token = state
            .begin_replay_request_with_tuple("hib-gap-seed", None)
            .unwrap();
        let (_tx2, messages2) = tokio::sync::mpsc::channel(4);
        let offer_seed = DaemonAttachment {
            session_id: "hib-gap-seed".into(),
            epoch: 7,
            start_sequence: Some(600),
            end_sequence: Some(610),
            gap: Some(crate::terminal::ReplayGap {
                requested_after_sequence: 100,
                available_from_sequence: 600,
            }),
            history: bytes::Bytes::from(seed_bytes.clone()),
            history_segments: vec![HistorySegment {
                cols: Some(100),
                rows: Some(36),
                bytes: seed_bytes.clone(),
            }],
            pty_cols: Some(100),
            pty_rows: Some(36),
            remote_generation: None,
            vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
            messages: messages2,
            stream_task: tokio::spawn(std::future::pending()),
        };
        state
            .attach_daemon_attachment_with_client_and_token::<tauri::Wry>(
                "hib-gap-seed",
                offer_seed,
                None,
                None,
                Some(token),
            )
            .unwrap();
        state
            .with_session_history("hib-gap-seed", |terminal| {
                assert_eq!(
                    terminal.search_grid("kept line 0001", true)?.len(),
                    1,
                    "first scrollback line must survive screen-seed gap replay"
                );
                assert_eq!(
                    terminal.search_grid("kept line 0100", true)?.len(),
                    1,
                    "active-viewport line must survive taller screen-seed \\x1b[H gap replay"
                );
                assert_eq!(
                    terminal.search_grid("output stream resynced", false)?.len(),
                    1,
                    "resync notice must survive screen-seed gap replay"
                );
                assert_eq!(
                    terminal.search_grid("post-gap-mirror-seed", true)?.len(),
                    1,
                    "post-gap screen seed must land after the resync"
                );
                Ok(())
            })
            .unwrap();

        // Case 3: Ephemeral hibernated search helper across a same-epoch gap with ConPTY clear
        // and taller ScreenMirror seed.
        let ephemeral_conpty = terminal_from_hibernated_scrollback(
            &kept,
            b"\x1b[2J\x1b[1;1Hephemeral-post-gap\r\n",
            &[],
            true,
            Some((100, 36)),
        )
        .unwrap();
        assert_eq!(
            ephemeral_conpty
                .search_grid("kept line 0001", true)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            ephemeral_conpty
                .search_grid("kept line 0100", true)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            ephemeral_conpty
                .search_grid("ephemeral-post-gap", true)
                .unwrap()
                .len(),
            1
        );

        let ephemeral_seed = terminal_from_hibernated_scrollback(
            &kept,
            &seed_bytes,
            &[HistorySegment {
                cols: Some(100),
                rows: Some(36),
                bytes: seed_bytes.clone(),
            }],
            true,
            Some((100, 36)),
        )
        .unwrap();
        assert_eq!(
            ephemeral_seed
                .search_grid("kept line 0001", true)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            ephemeral_seed
                .search_grid("kept line 0100", true)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            ephemeral_seed
                .search_grid("post-gap-mirror-seed", true)
                .unwrap()
                .len(),
            1
        );

        state.teardown();
    }

    #[test]
    fn detached_layout_cannot_restore_obsolete_geometry() {
        let state = NativeTerminalSurfaceHostState::default();
        let metrics = font_manager::derived_cell_metrics();
        let request = NativeTerminalBoundsRequest {
            session_id: "detached-layout".into(),
            bounds: LogicalBounds {
                x: 0.0,
                y: 0.0,
                width: 800.0,
                height: 480.0,
                scale_factor: 1.0,
            },
        };
        state
            .prepare_session_layout(request.clone(), metrics)
            .unwrap();
        state.ensure_surface_attached("detached-layout").unwrap();
        state.detach_session("detached-layout");

        let result = state.prepare_session_layout(request, metrics);

        assert!(matches!(
            result,
            Err(NativeTerminalError::SessionDetached(_))
        ));
        assert!(state.session_layout("detached-layout").is_none());
        state.teardown();
    }

    #[test]
    fn presentation_ownership_stays_attached_until_host_guard_is_released() {
        let state = NativeTerminalSurfaceHostState::default();
        let metrics = font_manager::derived_cell_metrics();
        state
            .prepare_session_layout(
                NativeTerminalBoundsRequest {
                    session_id: "presentation-owner".into(),
                    bounds: LogicalBounds {
                        x: 0.0,
                        y: 0.0,
                        width: 800.0,
                        height: 480.0,
                        scale_factor: 1.0,
                    },
                },
                metrics,
            )
            .unwrap();
        let hosts = state.lock_attached_hosts("presentation-owner").unwrap();
        assert!(state.hosts.try_lock().is_none());
        let detached = state.clone();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let detach = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            detached.detach_session("presentation-owner");
        });
        started_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        state.ensure_surface_attached("presentation-owner").unwrap();

        drop(hosts);
        detach.join().unwrap();

        assert!(matches!(
            state.lock_attached_hosts("presentation-owner"),
            Err(NativeTerminalError::SessionDetached(_))
        ));
        assert!(state.session_layout("presentation-owner").is_none());
        state.teardown();
    }

    struct DropRecorder {
        name: &'static str,
        log: Arc<Mutex<Vec<&'static str>>>,
    }

    impl Drop for DropRecorder {
        fn drop(&mut self) {
            self.log.lock().push(self.name);
        }
    }

    /// Mirrors the field order of `NativeSurfaceFrameTarget` to statically and
    /// dynamically prove the drop sequence: `surface` -> `target` -> `renderer`.
    struct SurfaceHostDropOrderSeam {
        _surface: DropRecorder,
        _target: DropRecorder,
        _renderer: DropRecorder,
    }

    #[tokio::test]
    async fn attach_replayed_history_emits_title_for_new_and_existing_sessions() {
        let state = NativeTerminalSurfaceHostState::default();
        let session_id = "replayed-title-session";
        let observed = Arc::new(Mutex::new(Vec::new()));
        let observed_for_sink = Arc::clone(&observed);
        state.set_event_sink(Arc::new(move |event| {
            if let NativeTerminalEvent::Title(payload) = event {
                observed_for_sink.lock().push(payload);
            }
        }));

        for (sequence, title) in [(1, "new-session-title"), (2, "existing-session-title")] {
            let (_tx, messages) = tokio::sync::mpsc::channel(1);
            let attachment = DaemonAttachment {
                session_id: session_id.to_string(),
                epoch: 1,
                start_sequence: Some(sequence),
                end_sequence: Some(sequence),
                gap: None,
                history: bytes::Bytes::from(format!("\x1b]2;{title}\x07").into_bytes()),
                history_segments: Vec::new(),
                pty_cols: None,
                pty_rows: None,
                remote_generation: None,
                vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
                messages,
                stream_task: tokio::spawn(std::future::pending()),
            };

            state
                .attach_daemon_attachment::<tauri::Wry>(session_id, attachment, None)
                .expect("attach replayed daemon history");
        }

        assert_eq!(
            *observed.lock(),
            vec![
                NativeTerminalTitlePayload {
                    session_id: session_id.to_string(),
                    title: "new-session-title".to_string(),
                },
                NativeTerminalTitlePayload {
                    session_id: session_id.to_string(),
                    title: "existing-session-title".to_string(),
                },
            ]
        );
        state.teardown();
    }

    #[test]
    fn surface_host_drop_order_guarantees_surface_drops_before_target() {
        let log = Arc::new(Mutex::new(Vec::new()));
        {
            let _seam = SurfaceHostDropOrderSeam {
                _surface: DropRecorder {
                    name: "surface",
                    log: Arc::clone(&log),
                },
                _target: DropRecorder {
                    name: "target",
                    log: Arc::clone(&log),
                },
                _renderer: DropRecorder {
                    name: "renderer",
                    log: Arc::clone(&log),
                },
            };
        }
        let events = log.lock().clone();
        assert_eq!(
            events,
            vec!["surface", "target", "renderer"],
            "Surface must drop before target child view to prevent unparenting NSView while WGPU Surface is active"
        );
    }

    #[test]
    fn safe_async_target_retirement_retains_target_and_drops_surface_first() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let leg_slot = LentSlot::new(DropRecorder {
            name: "surface",
            log: Arc::clone(&log),
        });
        let target = DropRecorder {
            name: "target",
            log: Arc::clone(&log),
        };

        let loan = leg_slot.lend_loan().expect("value starts present");
        let (worker_ready_tx, worker_ready_rx) = std::sync::mpsc::channel();
        let (retire_done_tx, retire_done_rx) = std::sync::mpsc::channel();
        let (worker_done_tx, worker_done_rx) = std::sync::mpsc::channel();

        let worker_handle = std::thread::spawn(move || {
            worker_ready_tx.send(()).unwrap();
            retire_done_rx.recv().unwrap();
            loan.return_to_slot();
            worker_done_tx.send(()).unwrap();
        });

        worker_ready_rx.recv().unwrap();

        let mut frame_target_option = Some(target);
        if let Some(target) = frame_target_option.take() {
            // UI thread retires slot: returns without waiting for borrower.
            // If retire_with blocked on the worker, this would deadlock because
            // the worker is blocked on retire_done_rx.
            leg_slot.retire_with(move || drop(target));
        }

        assert!(
            log.lock().is_empty(),
            "target must be retained while GPU leg is in flight"
        );

        retire_done_tx.send(()).unwrap();
        worker_done_rx.recv().unwrap();
        worker_handle.join().unwrap();

        let events = log.lock().clone();
        assert_eq!(
            events,
            vec!["surface", "target"],
            "Surface must drop before target child view even during asynchronous retirement"
        );
    }

    #[test]
    fn no_global_hosts_mutex_held_during_gpu_work() {
        let state = NativeTerminalSurfaceHostState::default();
        let session_id = "hosts-lock-free-gpu";
        let cell_metrics = font_manager::derived_cell_metrics();
        let _ = state.prepare_session_layout(
            NativeTerminalBoundsRequest {
                session_id: session_id.into(),
                bounds: LogicalBounds {
                    x: 0.0,
                    y: 0.0,
                    width: 640.0,
                    height: 384.0,
                    scale_factor: 1.0,
                },
            },
            cell_metrics,
        );

        let (gpu_started_tx, gpu_started_rx) = std::sync::mpsc::channel();
        let (gpu_continue_tx, gpu_continue_rx) = std::sync::mpsc::channel();

        let worker = state.gpu_worker();
        worker.enqueue(move |_gpu| {
            gpu_started_tx.send(()).unwrap();
            gpu_continue_rx.recv().unwrap();
        });

        gpu_started_rx.recv().unwrap();
        let hosts_guard = state.hosts.try_lock();
        assert!(
            hosts_guard.is_some(),
            "hosts lock must not be held across GPU worker execution"
        );
        drop(hosts_guard);

        gpu_continue_tx.send(()).unwrap();
    }

    #[test]
    fn retired_completion_preserves_reattached_frame_reservation() {
        let coordinator = RenderScheduleCoordinator::new();
        let slot = LentSlot::new(());
        assert!(coordinator.schedule_render());
        assert!(coordinator.begin_render());
        let loan = slot.lend_loan().unwrap();
        coordinator.consume_render();
        slot.retire_with(|| {});
        assert!(coordinator.schedule_render());
        loan.return_to_slot();
        assert!(discard_retired_completion(&slot));
        assert!(
            coordinator.begin_render(),
            "old completion cancelled replacement frame"
        );
    }

    #[test]
    fn fatal_gpu_completion_does_not_rearm_without_new_input() {
        let coordinator = RenderScheduleCoordinator::new();
        assert!(coordinator.schedule_render());
        assert!(coordinator.begin_render());
        let result = Err(NativeTerminalError::GpuPipelineError(
            "surface recovery failed".into(),
        ));
        if gpu_completion_requires_retry(&result) {
            coordinator.schedule_render();
        }
        assert!(
            !coordinator.finish_render(),
            "fatal error created another GPU job"
        );
        assert!(!coordinator.is_render_pending());
    }

    #[test]
    fn panicking_frame_returns_error_and_worker_accepts_next_frame() {
        let worker = GpuWorker::new("ferryx-panic-frame").unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let first = tx.clone();
        assert!(worker.enqueue(move |_| {
            let result = run_gpu_frame::<()>(|| panic!("injected frame panic"));
            first.send(result.is_err()).unwrap();
        }));
        assert!(worker.enqueue(move |_| {
            tx.send(run_gpu_frame(|| Ok(())).is_ok()).unwrap();
        }));
        for _ in 0..2 {
            assert!(rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap());
        }
    }

    #[tokio::test]
    async fn one_panes_vt_work_cannot_block_another_panes_render_preparation() {
        let (dispatch, mut dispatched) = tokio::sync::mpsc::unbounded_channel();
        let app = tauri::test::mock_builder()
            .manage(RenderDispatch {
                sender: dispatch,
                owner_thread: std::thread::current().id(),
                require_deferred: std::sync::atomic::AtomicBool::new(false),
                submissions: Mutex::new(Vec::new()),
                dispatch_windows: Mutex::new(Vec::new()),
            })
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let _window = tauri::WebviewWindowBuilder::new(&app, "main", tauri::WebviewUrl::default())
            .build()
            .unwrap();
        let window = _window.as_ref().window();

        let state = NativeTerminalSurfaceHostState::default();
        let session_a = "pane-a";
        let session_b = "pane-b";
        let cell_metrics = font_manager::derived_cell_metrics();

        let _ = state.prepare_session_layout(
            NativeTerminalBoundsRequest {
                session_id: session_a.into(),
                bounds: LogicalBounds {
                    x: 0.0,
                    y: 0.0,
                    width: 640.0,
                    height: 384.0,
                    scale_factor: 1.0,
                },
            },
            cell_metrics,
        );
        let _ = state.prepare_session_layout(
            NativeTerminalBoundsRequest {
                session_id: session_b.into(),
                bounds: LogicalBounds {
                    x: 0.0,
                    y: 0.0,
                    width: 640.0,
                    height: 384.0,
                    scale_factor: 1.0,
                },
            },
            cell_metrics,
        );

        let injected_host = NativeTerminalSurfaceHost {
            frame_target: HostFrameTarget::Injected(InjectedFrameTarget {
                acquisitions: vec![SimulatedAcquisition::Frame].into(),
                cell_metrics,
                events: Arc::new(Mutex::new(Vec::new())),
                defer_direct: false,
                assert_host_locked: Box::new(|| {}),
            }),
            layout: state.session_layout(session_b),
            presentation_slot: state
                .session_snapshot_slot(session_b)
                .map(|slot| Arc::downgrade(&slot)),
            logical_bounds: Some(LogicalBounds {
                x: 0.0,
                y: 0.0,
                width: 640.0,
                height: 384.0,
                scale_factor: 1.0,
            }),
        };
        insert_viewer_host(&mut state.hosts.lock(), session_b, "main", injected_host);

        // Pane B has its own render coordinator and snapshot slot obtained before Pane A's lock
        let coordinator = state.session_render_coordinator(session_b).unwrap();
        let slot = state.session_snapshot_slot(session_b).unwrap();
        coordinator.schedule_render();

        // Thread A holds pane A's session lock (simulating VT feed or agent detect on pane A)
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let session_a_handle = state.test_session(session_a);
        std::thread::spawn(move || {
            let guard = session_a_handle.lock();
            held_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            drop(guard);
        });
        held_rx.recv().unwrap();
        dispatch_scheduled_render(
            window,
            Arc::clone(&state.hosts),
            slot,
            session_b.to_string(),
            coordinator,
            Arc::clone(state.gpu_worker()),
        );

        let task = tokio::time::timeout(std::time::Duration::from_secs(2), dispatched.recv())
            .await
            .expect("timeout waiting for dispatched task")
            .expect("dispatched channel closed");
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            task();
            let _ = done_tx.send(());
        });

        let completed = done_rx.recv_timeout(std::time::Duration::from_millis(200));
        let _ = release_tx.send(());
        let _ = handle.join();
        assert!(
            completed.is_ok(),
            "Pane B's render preparation must not block on Pane A's sessions lock"
        );
    }

    #[tokio::test]
    async fn stale_completion_does_not_reveal_detached_target() {
        let (dispatch, mut dispatched) = tokio::sync::mpsc::unbounded_channel();
        let app = tauri::test::mock_builder()
            .manage(RenderDispatch {
                sender: dispatch,
                owner_thread: std::thread::current().id(),
                require_deferred: std::sync::atomic::AtomicBool::new(false),
                submissions: Mutex::new(Vec::new()),
                dispatch_windows: Mutex::new(Vec::new()),
            })
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let _window = tauri::WebviewWindowBuilder::new(&app, "main", tauri::WebviewUrl::default())
            .build()
            .unwrap();

        let state = NativeTerminalSurfaceHostState::default();
        let session_id = "stale-completion-detached";
        let bounds = LogicalBounds {
            x: 0.0,
            y: 0.0,
            width: 800.0,
            height: 480.0,
            scale_factor: 1.0,
        };

        let (_output, messages) = tokio::sync::mpsc::channel(1);
        state
            .attach_daemon_attachment_with_bounds::<tauri::test::MockRuntime>(
                session_id,
                DaemonAttachment {
                    session_id: session_id.into(),
                    epoch: 1,
                    start_sequence: Some(1),
                    end_sequence: Some(1),
                    gap: None,
                    history: b"test output\r\n".to_vec().into(),
                    history_segments: Vec::new(),
                    pty_cols: Some(80),
                    pty_rows: Some(24),
                    remote_generation: None,
                    vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
                    messages,
                    stream_task: tokio::spawn(std::future::pending()),
                },
                Some(app.handle().clone()),
                Some(bounds),
            )
            .unwrap();

        assert!(state.ensure_surface_attached(session_id).is_ok());

        // Detach session while pipeline is active
        state.detach_session(session_id);

        assert!(!state.has_session_host(session_id));
        assert!(matches!(
            state.ensure_surface_attached(session_id),
            Err(NativeTerminalError::SessionDetached(_))
        ));

        // Process any queued dispatches
        while let Ok(task) = dispatched.try_recv() {
            task();
        }

        // Host must not be resurrected and target must remain detached
        assert!(!state.has_session_host(session_id));
        assert!(matches!(
            state.ensure_surface_attached(session_id),
            Err(NativeTerminalError::SessionDetached(_))
        ));
    }

    #[tokio::test]
    async fn ended_output_pump_rejects_input_until_reattached() {
        let state = NativeTerminalSurfaceHostState::default();
        let session_id = "ended-output-pump";
        let (output, messages) = tokio::sync::mpsc::channel(1);
        state
            .attach_daemon_attachment_with_bounds::<tauri::test::MockRuntime>(
                session_id,
                DaemonAttachment {
                    session_id: session_id.into(),
                    epoch: 1,
                    start_sequence: None,
                    end_sequence: None,
                    gap: None,
                    history: Vec::new().into(),
                    history_segments: Vec::new(),
                    pty_cols: Some(80),
                    pty_rows: Some(24),
                    remote_generation: None,
                    vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
                    messages,
                    stream_task: tokio::spawn(std::future::pending()),
                },
                None,
                None,
            )
            .unwrap();
        let pump = state
            .test_session(session_id)
            .lock()
            .pump_task
            .take()
            .unwrap();
        drop(output);
        tokio::time::timeout(std::time::Duration::from_secs(3), pump)
            .await
            .unwrap()
            .unwrap();
        let result = state
            .encode_attached_input(session_id, &NativeTerminalInput::Text { text: "x".into() });
        assert!(matches!(
            result,
            Err(NativeTerminalError::SessionDetached(_))
        ));
        state.teardown();
    }

    #[test]
    fn ghostty_grid_resize_notifies_pty_with_matching_dimensions() {
        let state = NativeTerminalSurfaceHostState::default();
        let session_id = "pty-resize-contract";
        let cell_metrics = font_manager::derived_cell_metrics();
        let request = |width| NativeTerminalBoundsRequest {
            session_id: session_id.to_string(),
            bounds: LogicalBounds {
                x: 0.0,
                y: 0.0,
                width,
                height: 480.0,
                scale_factor: 1.0,
            },
        };
        state
            .prepare_session_layout(request(400.0), cell_metrics)
            .expect("create initial grid");

        let observed = Arc::new(Mutex::new(Vec::new()));
        let observed_for_sink = Arc::clone(&observed);
        assert!(state.set_pty_resize_sink_if_absent(Arc::new(
            move |resized_session_id, cols, rows| {
                observed_for_sink
                    .lock()
                    .push((resized_session_id.to_string(), cols, rows));
            },
        )));

        let layout = state
            .prepare_session_layout(request(800.0), cell_metrics)
            .expect("resize grid");

        assert_eq!(
            observed.lock().as_slice(),
            &[(session_id.to_string(), layout.cols, layout.rows)],
            "the PTY resize path must receive the exact ghostty grid dimensions"
        );
        state.teardown();
    }

    #[tokio::test]
    async fn warm_reattach_activates_snapshot_slot_and_consumes_frame() {
        let state = NativeTerminalSurfaceHostState::default();
        let session_id = "warm-reattach-slot-test";
        let bounds = LogicalBounds {
            x: 0.0,
            y: 0.0,
            width: 800.0,
            height: 480.0,
            scale_factor: 1.0,
        };

        let (_output, messages) = tokio::sync::mpsc::channel(1);
        state
            .attach_daemon_attachment_with_bounds::<tauri::test::MockRuntime>(
                session_id,
                DaemonAttachment {
                    session_id: session_id.into(),
                    epoch: 1,
                    start_sequence: Some(1),
                    end_sequence: Some(1),
                    gap: None,
                    history: b"test\r\n".to_vec().into(),
                    history_segments: Vec::new(),
                    pty_cols: Some(80),
                    pty_rows: Some(24),
                    remote_generation: None,
                    vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
                    messages,
                    stream_task: tokio::spawn(std::future::pending()),
                },
                None,
                Some(bounds),
            )
            .unwrap();

        let slot = state
            .session_snapshot_slot(session_id)
            .expect("slot exists");
        assert!(slot.is_attached(), "slot must be attached initially");

        // Detach
        state.detach_session(session_id);
        assert!(!slot.is_attached(), "slot must be inactive after detach");
        assert!(
            slot.consume().is_none(),
            "detached slot cannot consume frame"
        );

        // Warm reattach
        let reattached = state
            .reattach_existing_session_with_bounds(session_id, Some(bounds))
            .expect("reattach succeeds");
        assert!(reattached, "session reattached");
        assert!(
            slot.is_attached(),
            "warm reattach must restore slot attached state"
        );
        assert!(
            slot.consume().is_some(),
            "warm reattach must allow consuming newly published frame"
        );

        state.teardown();
    }

    #[tokio::test]
    async fn detached_session_scheduled_render_cannot_resurrect_host() {
        let (dispatch, mut dispatched) = tokio::sync::mpsc::unbounded_channel();
        let app = tauri::test::mock_builder()
            .manage(RenderDispatch {
                sender: dispatch,
                owner_thread: std::thread::current().id(),
                require_deferred: std::sync::atomic::AtomicBool::new(false),
                submissions: Mutex::new(Vec::new()),
                dispatch_windows: Mutex::new(Vec::new()),
            })
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let webview_window =
            tauri::WebviewWindowBuilder::new(&app, "main", tauri::WebviewUrl::default())
                .build()
                .unwrap();
        let window = webview_window.as_ref().window().clone();

        let state = NativeTerminalSurfaceHostState::default();
        let session_id = "resurrection-prevention-test";
        let bounds = LogicalBounds {
            x: 0.0,
            y: 0.0,
            width: 800.0,
            height: 480.0,
            scale_factor: 1.0,
        };

        let (_output, messages) = tokio::sync::mpsc::channel(1);
        state
            .attach_daemon_attachment_with_bounds::<tauri::test::MockRuntime>(
                session_id,
                DaemonAttachment {
                    session_id: session_id.into(),
                    epoch: 1,
                    start_sequence: Some(1),
                    end_sequence: Some(1),
                    gap: None,
                    history: b"test\r\n".to_vec().into(),
                    history_segments: Vec::new(),
                    pty_cols: Some(80),
                    pty_rows: Some(24),
                    remote_generation: None,
                    vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
                    messages,
                    stream_task: tokio::spawn(std::future::pending()),
                },
                None,
                Some(bounds),
            )
            .unwrap();

        let slot = state
            .session_snapshot_slot(session_id)
            .expect("slot exists");
        let coordinator = state.session_render_coordinator(session_id).expect("coord");

        // Schedule a render before detach
        assert!(coordinator.schedule_render());
        dispatch_scheduled_render(
            window.clone(),
            Arc::clone(&state.hosts),
            Arc::clone(&slot),
            session_id.to_string(),
            Arc::clone(&coordinator),
            Arc::clone(state.gpu_worker()),
        );

        // Receive the dispatched main-thread closure
        let task = tokio::time::timeout(std::time::Duration::from_secs(2), dispatched.recv())
            .await
            .expect("timeout waiting for task")
            .expect("task received");

        // Now detach the session BEFORE task executes
        state.detach_session(session_id);
        assert!(!state.has_session_host(session_id));
        assert!(!slot.is_attached());

        // Re-arm coordinator so begin_render() returns true and enters slot.consume() + hosts.lock().
        // This forces the dispatched closure to execute down to the production slot.is_attached_with_epoch(frame_epoch) guard!
        coordinator.schedule_render();

        // Execute the dispatched task
        task();

        // Verify that executing the stale task did NOT resurrect the host!
        assert!(
            !state.has_session_host(session_id),
            "stale scheduled dispatch must not resurrect host after detach"
        );

        state.teardown();
    }

    #[tokio::test]
    async fn output_for_a_detached_session_schedules_no_render_until_reattach() {
        let mut harness = pump_driven_harness(vec![]);
        let session_id = harness.request.session_id.clone();
        let slot = harness.state.session_snapshot_slot(&session_id).unwrap();
        harness.state.detach_session(&session_id);

        send_applied_batch(&harness, 2, "while-detached").await;
        assert!(
            harness.dispatched.try_recv().is_err(),
            "a detached session must not hop to the main thread for a render"
        );
        assert!(!harness.state.is_session_render_pending(&session_id));
        assert!(slot.is_stale(), "the output stays marked for the reattach");

        let reattached = harness
            .state
            .reattach_existing_session_with_bounds(&session_id, Some(harness.request.bounds))
            .unwrap();
        assert!(reattached);
        assert!(frame_contains(&slot.consume().unwrap(), "while-detached"));
    }

    #[tokio::test]
    async fn toctou_resurrection_race_is_prevented_by_epoch_check() {
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let webview_window =
            tauri::WebviewWindowBuilder::new(&app, "main", tauri::WebviewUrl::default())
                .build()
                .unwrap();
        let window = webview_window.as_ref().window().clone();

        let state = NativeTerminalSurfaceHostState::default();
        let session_id = "toctou-resurrection-race-test";
        let bounds = LogicalBounds {
            x: 0.0,
            y: 0.0,
            width: 800.0,
            height: 480.0,
            scale_factor: 1.0,
        };

        let (_output, messages) = tokio::sync::mpsc::channel(1);
        state
            .attach_daemon_attachment_with_bounds::<tauri::test::MockRuntime>(
                session_id,
                DaemonAttachment {
                    session_id: session_id.into(),
                    epoch: 1,
                    start_sequence: Some(1),
                    end_sequence: Some(1),
                    gap: None,
                    history: b"test\r\n".to_vec().into(),
                    history_segments: Vec::new(),
                    pty_cols: Some(80),
                    pty_rows: Some(24),
                    remote_generation: None,
                    vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
                    messages,
                    stream_task: tokio::spawn(std::future::pending()),
                },
                None,
                Some(bounds),
            )
            .unwrap();

        let slot = state
            .session_snapshot_slot(session_id)
            .expect("slot exists");

        // Step 1: Consume a frame before detach (simulating Thread 1 having reached line 434)
        let frame = slot.consume().expect("frame available initially");
        let frame_epoch = frame.attachment_epoch;
        assert_eq!(frame_epoch, slot.current_epoch());

        // Step 2: Detach session (simulating Thread 2 running detach_session while Thread 1 waits for hosts.lock)
        state.detach_session(session_id);
        assert!(!state.has_session_host(session_id));
        assert!(!slot.is_attached());

        // Step 3: Now Thread 1 acquires hosts.lock() and attempts to process the pre-detach consumed frame.
        // With the Blocker 1 guard, slot.is_attached_with_epoch(frame_epoch) is false!
        assert!(
            !slot.is_attached_with_epoch(frame_epoch),
            "stale frame epoch must be rejected after detach"
        );

        let mut hosts_guard = state.hosts.lock();
        let resurrected = if !slot.is_attached_with_epoch(frame_epoch) {
            false
        } else if viewer_host(&hosts_guard, session_id, window.label()).is_none() {
            if let Ok(new_host) = NativeTerminalSurfaceHost::new(&window, bounds.scale_factor) {
                insert_viewer_host(&mut hosts_guard, session_id, window.label(), new_host);
                true
            } else {
                false
            }
        } else {
            false
        };
        drop(hosts_guard);

        assert!(
            !resurrected,
            "Blocker 1 check must prevent lazy host resurrection"
        );
        assert!(
            !state.has_session_host(session_id),
            "host must remain vacant"
        );

        state.teardown();
    }

    #[tokio::test]
    async fn inflight_gpu_frame_cancelled_when_session_detached_or_reattached() {
        let state = NativeTerminalSurfaceHostState::default();
        let session_id = "inflight-gpu-cancel-test";
        let bounds = LogicalBounds {
            x: 0.0,
            y: 0.0,
            width: 800.0,
            height: 480.0,
            scale_factor: 1.0,
        };

        let (_output, messages) = tokio::sync::mpsc::channel(1);
        state
            .attach_daemon_attachment_with_bounds::<tauri::test::MockRuntime>(
                session_id,
                DaemonAttachment {
                    session_id: session_id.into(),
                    epoch: 1,
                    start_sequence: Some(1),
                    end_sequence: Some(1),
                    gap: None,
                    history: b"test\r\n".to_vec().into(),
                    history_segments: Vec::new(),
                    pty_cols: Some(80),
                    pty_rows: Some(24),
                    remote_generation: None,
                    vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
                    messages,
                    stream_task: tokio::spawn(std::future::pending()),
                },
                None,
                Some(bounds),
            )
            .unwrap();

        let slot = state
            .session_snapshot_slot(session_id)
            .expect("slot exists");
        let initial_frame = slot.consume().expect("initial frame exists");
        let initial_epoch = initial_frame.attachment_epoch;

        // While frame is in flight to GPU worker, session detaches
        state.detach_session(session_id);
        assert!(!slot.is_attached_with_epoch(initial_epoch));

        // Warm reattach bumps epoch again
        state
            .reattach_existing_session_with_bounds(session_id, Some(bounds))
            .expect("reattach succeeds");
        assert!(slot.is_attached());
        assert_ne!(slot.current_epoch(), initial_epoch);
        // Stale in-flight frame is STILL rejected because epoch does not match
        assert!(
            !slot.is_attached_with_epoch(initial_epoch),
            "in-flight GPU frame from previous attachment must be rejected on new attachment"
        );

        state.teardown();
    }

    fn preedit_test_snapshot(cols: u16, rows: u16, cursor_x: u16, cursor_y: u16) -> RenderSnapshot {
        RenderSnapshot {
            images: Vec::new(),
            cols,
            rows,
            cursor: super::super::cursor::CursorSnapshot {
                x: cursor_x,
                y: cursor_y,
                visible: true,
                blinking: false,
                wide_tail: false,
                visual_style: super::super::cursor::CursorVisualStyle::Block,
            },
            grid: vec![vec![CellSnapshot::default(); cols as usize]; rows as usize],
        }
    }

    #[test]
    fn preedit_narrow_ascii_overwrites_cells_with_underlines_without_moving_cursor() {
        let mut snapshot = preedit_test_snapshot(5, 2, 1, 1);
        let original_cursor = snapshot.cursor.clone();

        apply_preedit_to_snapshot(&mut snapshot, "ab");

        assert_eq!(snapshot.cursor, original_cursor);
        assert_eq!(snapshot.grid[1][1].text, "a");
        assert_eq!(snapshot.grid[1][1].wide, CellWide::Narrow);
        assert!(snapshot.grid[1][1].underline);
        assert_eq!(snapshot.grid[1][2].text, "b");
        assert_eq!(snapshot.grid[1][2].wide, CellWide::Narrow);
        assert!(snapshot.grid[1][2].underline);
    }

    #[test]
    fn preedit_hangul_syllable_writes_wide_cell_and_underlined_spacer_tail() {
        let mut snapshot = preedit_test_snapshot(4, 1, 1, 0);

        apply_preedit_to_snapshot(&mut snapshot, "한");

        assert_eq!(snapshot.grid[0][1].text, "한");
        assert_eq!(snapshot.grid[0][1].wide, CellWide::Wide);
        assert!(snapshot.grid[0][1].underline);
        assert_eq!(snapshot.grid[0][2].text, "");
        assert_eq!(snapshot.grid[0][2].wide, CellWide::SpacerTail);
        assert!(snapshot.grid[0][2].underline);
    }

    #[test]
    fn preedit_clamps_at_row_end_without_writing_out_of_bounds() {
        let mut snapshot = preedit_test_snapshot(3, 1, 2, 0);

        apply_preedit_to_snapshot(&mut snapshot, "abc");

        assert_eq!(snapshot.grid[0].len(), 3);
        assert_eq!(snapshot.grid[0][2].text, "a");
        assert!(snapshot.grid[0][2].underline);
    }

    #[test]
    fn empty_preedit_leaves_snapshot_grid_unchanged() {
        let mut snapshot = preedit_test_snapshot(3, 1, 1, 0);
        snapshot.grid[0][1].text = "existing".into();
        snapshot.grid[0][1].bold = true;
        let original_grid = snapshot.grid.clone();

        apply_preedit_to_snapshot(&mut snapshot, "");

        assert_eq!(snapshot.grid, original_grid);
    }

    #[test]
    fn preedit_fully_replaces_existing_cell_text_colors_and_attributes() {
        let mut snapshot = preedit_test_snapshot(2, 1, 0, 0);
        snapshot.grid[0][0] = CellSnapshot {
            text: "old".into(),
            wide: CellWide::SpacerHead,
            fg: Some(super::super::color::ColorRgb { r: 1, g: 2, b: 3 }),
            bg: Some(super::super::color::ColorRgb { r: 4, g: 5, b: 6 }),
            fg_ident: None,
            underline_ident: None,
            bold: true,
            italic: true,
            underline: false,
            inverse: true,
            faint: true,
            blink: true,
            invisible: true,
            strikethrough: true,
            overline: true,
        };

        apply_preedit_to_snapshot(&mut snapshot, "x");

        assert_eq!(
            snapshot.grid[0][0],
            CellSnapshot {
                text: "x".into(),
                underline: true,
                ..Default::default()
            }
        );
    }

    #[test]
    fn surface_receipt_carries_render_snapshot_cursor_geometry() {
        let cell_metrics = font_manager::derived_cell_metrics();
        let layout = SurfaceCompositionLayout::compute(
            &LogicalBounds {
                x: 0.0,
                y: 0.0,
                width: 800.0,
                height: 480.0,
                scale_factor: 1.0,
            },
            &cell_metrics,
        )
        .expect("valid surface bounds");
        let (snapshot, _) = snapshot_for_layout(layout);

        let receipt = NativeTerminalSurfaceReceipt::from_snapshot(
            layout,
            &snapshot,
            4,
            20,
            cell_metrics,
            None,
        );

        assert_eq!(receipt.cursor_col, snapshot.cursor.x);
        assert_eq!(receipt.cursor_row, snapshot.cursor.y);
        assert_eq!(receipt.cell_width_px, cell_metrics.width_px);
        assert_eq!(receipt.cell_height_px, cell_metrics.height_px);
        assert_eq!(receipt.rebuilt_rows, 4);
        assert_eq!(receipt.reused_rows, 20);
        assert!(!receipt.presented);
        assert_eq!(receipt.effective_scale_factor, None);
    }

    #[test]
    fn receipt_reports_effective_presentation_scale() {
        let state = NativeTerminalSurfaceHostState::default();
        let bounds = SurfacePresentationGeometry::WaylandSubsurface
            .resolve(LogicalBounds {
                x: 0.0,
                y: 0.0,
                width: 800.0,
                height: 480.0,
                scale_factor: 1.5,
            })
            .expect("resolved presentation bounds");
        let cell_metrics = CellMetrics {
            width_px: 16,
            height_px: 32,
        };
        state
            .prepare_session_layout(
                NativeTerminalBoundsRequest {
                    session_id: "receipt-scale".into(),
                    bounds,
                },
                cell_metrics,
            )
            .expect("stored layout");
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let window = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .unwrap();
        let receipt = state
            .get_receipt(&window.as_ref().window(), "receipt-scale")
            .expect("session receipt");
        assert_eq!(
            state
                .test_session("receipt-scale")
                .lock()
                .logical_bounds
                .unwrap()
                .scale_factor,
            2.0,
        );
        assert_eq!(receipt.effective_scale_factor, Some(2.0));
        assert_eq!((receipt.cell_width_px, receipt.cell_height_px), (16, 32));
        state.teardown();
    }

    #[test]
    fn render_schedule_coordinator_stays_pending_until_frame_completion() {
        let coordinator = RenderScheduleCoordinator::new();

        assert!(coordinator.schedule_render());
        assert!(coordinator.begin_render());
        assert!(
            coordinator.is_render_pending(),
            "starting a frame must not clear the pending marker before presentation completes"
        );

        assert!(
            !coordinator.schedule_render(),
            "output arriving during the frame must coalesce into one follow-up"
        );
        assert!(coordinator.is_render_pending());
        assert!(
            coordinator.finish_render(),
            "frame completion must report the coalesced follow-up"
        );
        assert!(
            coordinator.is_render_pending(),
            "the coalesced follow-up must remain pending until its frame completes"
        );

        assert!(coordinator.begin_render());
        assert!(
            !coordinator.finish_render(),
            "a clean frame completion must not request another frame"
        );
        assert!(!coordinator.is_render_pending());
    }

    #[test]
    fn render_schedule_coordinator_burst_coalescing_and_consumption_lifecycle() {
        let coordinator = RenderScheduleCoordinator::new();
        assert!(!coordinator.is_render_pending());
        assert!(!coordinator.consume_render());

        // First schedule succeeds
        assert!(coordinator.schedule_render());
        assert!(coordinator.is_render_pending());

        // Burst is coalesced
        for _ in 0..100 {
            assert!(!coordinator.schedule_render());
        }
        assert!(coordinator.is_render_pending());

        // Consume work resets pending
        assert!(coordinator.consume_render());
        assert!(!coordinator.is_render_pending());

        // Second render is now schedulable
        assert!(coordinator.schedule_render());
        assert!(coordinator.is_render_pending());
        assert!(coordinator.consume_render());
    }

    fn screen_test_attachment(
        session_id: &str,
        history: &'static [u8],
        messages: tokio::sync::mpsc::Receiver<DaemonStreamMessage<'static>>,
    ) -> DaemonAttachment {
        DaemonAttachment {
            session_id: session_id.to_string(),
            epoch: 1,
            start_sequence: Some(1),
            end_sequence: Some(1),
            gap: None,
            history: bytes::Bytes::from_static(history),
            history_segments: Vec::new(),
            pty_cols: None,
            pty_rows: None,
            remote_generation: None,
            vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
            messages,
            stream_task: tokio::spawn(std::future::pending()),
        }
    }

    /// The daemon's screen reading for a session (`AgentScreen`).
    fn screen_reading(
        session_id: &str,
        state: Option<&'static str>,
        agent: Option<&'static str>,
    ) -> DaemonStreamMessage<'static> {
        DaemonStreamMessage::AgentScreen {
            session_id: session_id.to_string().into(),
            state: state.map(Into::into),
            agent: agent.map(Into::into),
            rule_id: state.map(|_| "test-rule".into()),
        }
    }

    /// Sends one output frame and waits until the pump applied it: the pump handles messages in
    /// order, so every frame sent before it has been handled too.
    async fn output_barrier(
        state: &NativeTerminalSurfaceHostState,
        session_id: &str,
        tx: &tokio::sync::mpsc::Sender<DaemonStreamMessage<'static>>,
        sequence: u64,
    ) {
        let mut updates = state
            .test_session(session_id)
            .lock()
            .update_sender
            .subscribe();
        tx.send(DaemonStreamMessage::Output {
            session_id: session_id.to_string().into(),
            sequence,
            data: b"barrier\r\n".to_vec().into(),
            metrics_read_unix_micros: None,
        })
        .await
        .expect("send barrier output");
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if state.test_session(session_id).lock().last_sequence == Some(sequence) {
                    break;
                }
                updates.changed().await.expect("native pump alive");
            }
        })
        .await
        .expect("barrier output applied");
    }

    #[tokio::test]
    async fn daemon_screen_readings_reach_the_pane_only_on_a_changed_activity() {
        let state = NativeTerminalSurfaceHostState::default();
        let session_id = "edge-triggered-session";
        let observed = Arc::new(Mutex::new(Vec::new()));
        let observed_for_sink = Arc::clone(&observed);
        state.set_event_sink(Arc::new(move |event| {
            if let NativeTerminalEvent::AgentState(payload) = event {
                observed_for_sink.lock().push((
                    payload.state,
                    payload.manifest_id,
                    payload.rule_id,
                ));
            }
        }));
        let (tx, messages) = tokio::sync::mpsc::channel(8);
        // An agent-looking history: the pane infers nothing from its own grid any more.
        state
            .attach_daemon_attachment::<tauri::Wry>(
                session_id,
                screen_test_attachment(session_id, b"Working (esc to interrupt)\r\n", messages),
                None,
            )
            .expect("attach");
        output_barrier(&state, session_id, &tx, 2).await;
        assert!(
            observed.lock().is_empty(),
            "the pane runs no screen detection of its own"
        );

        for reading in [
            screen_reading(session_id, Some("working"), Some("claude")),
            screen_reading(session_id, Some("working"), Some("claude")),
            screen_reading(session_id, None, Some("claude")),
            screen_reading(session_id, Some("blocked"), Some("claude")),
        ] {
            tx.send(reading).await.expect("send screen reading");
        }
        output_barrier(&state, session_id, &tx, 3).await;
        let rule = || "test-rule".to_string();
        assert_eq!(
            observed.lock().clone(),
            vec![
                ("working".to_string(), "claude".to_string(), rule()),
                ("blocked".to_string(), "claude".to_string(), rule()),
            ],
            "a repeat or an identity-only reading is not news"
        );
        state.teardown();
    }

    #[tokio::test]
    async fn detached_session_still_reports_agent_state_transitions() {
        let state = NativeTerminalSurfaceHostState::default();
        let session_id = "backgrounded-session";
        let observed_states = Arc::new(Mutex::new(Vec::new()));
        let observed_for_sink = Arc::clone(&observed_states);
        let (reported, mut reports) = tokio::sync::mpsc::unbounded_channel();
        state.set_event_sink(Arc::new(move |event| {
            if let NativeTerminalEvent::AgentState(payload) = event {
                observed_for_sink.lock().push(payload.state);
                reported.send(()).expect("report receiver alive");
            }
        }));

        let (tx, messages) = tokio::sync::mpsc::channel(4);
        state
            .attach_daemon_attachment::<tauri::Wry>(
                session_id,
                screen_test_attachment(session_id, b"", messages),
                None,
            )
            .expect("attach daemon history");
        tx.send(screen_reading(session_id, Some("working"), Some("claude")))
            .await
            .expect("send working reading");
        tokio::time::timeout(std::time::Duration::from_secs(5), reports.recv())
            .await
            .expect("working reading delivered")
            .expect("event sink alive");

        // The pane scrolls off screen: React unmounts it and the UI detaches the surface.
        state.detach_session(session_id);

        // The agent keeps running in the daemon and now blocks for input.
        tx.send(screen_reading(session_id, Some("blocked"), Some("claude")))
            .await
            .expect("send blocked reading to a detached session");
        tokio::time::timeout(std::time::Duration::from_secs(5), reports.recv())
            .await
            .expect("blocked reading delivered while detached")
            .expect("event sink alive");

        assert_eq!(
            observed_states.lock().clone(),
            vec!["working".to_string(), "blocked".to_string()],
            "a backgrounded pane must keep reporting agent state; otherwise its spinner spins forever"
        );

        state.teardown();
    }

    #[tokio::test]
    async fn extension_reported_state_wins_over_screen_inference() {
        let state = NativeTerminalSurfaceHostState::default();
        let session_id = "extension-owned-session";
        let observed = Arc::new(Mutex::new(Vec::new()));
        let observed_for_sink = Arc::clone(&observed);
        let (reported, mut reports) = tokio::sync::mpsc::unbounded_channel();
        state.set_event_sink(Arc::new(move |event| {
            if let NativeTerminalEvent::AgentState(payload) = event {
                observed_for_sink
                    .lock()
                    .push((payload.state, payload.manifest_id));
                reported.send(()).expect("report receiver alive");
            }
        }));

        let (tx, messages) = tokio::sync::mpsc::channel(4);
        let attachment = DaemonAttachment {
            session_id: session_id.to_string(),
            epoch: 1,
            start_sequence: Some(1),
            end_sequence: Some(1),
            gap: None,
            history: bytes::Bytes::new(),
            history_segments: Vec::new(),
            pty_cols: None,
            pty_rows: None,
            remote_generation: None,
            vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
            messages,
            stream_task: tokio::spawn(std::future::pending()),
        };
        state
            .attach_daemon_attachment::<tauri::Wry>(session_id, attachment, None)
            .expect("attach");

        tx.send(DaemonStreamMessage::AgentState {
            session_id: session_id.into(),
            state: "blocked".into(),
            agent: Some("omo".into()),
            provider_session: None,
            detail: None,
            is_snapshot: false,
            origin: crate::daemon::protocol::AgentStateOrigin::Agent,
            state_source: None,
            outcome: None,
            kind: None,
            last_action: None,
        })
        .await
        .expect("send agent state report");

        tokio::time::timeout(std::time::Duration::from_secs(5), reports.recv())
            .await
            .expect("extension report delivered")
            .expect("event sink alive");
        assert_eq!(
            observed.lock().clone(),
            vec![("blocked".to_string(), "omo".to_string())]
        );

        tx.send(screen_reading(session_id, Some("working"), Some("claude")))
            .await
            .expect("send screen reading");
        output_barrier(&state, session_id, &tx, 2).await;
        assert_eq!(
            observed.lock().len(),
            1,
            "screen inference must stay disabled once the agent reports its own state"
        );

        state.teardown();
    }

    #[tokio::test]
    async fn an_agents_own_idle_keeps_screen_inference_disabled() {
        // An agent that finishes a turn reports `idle` and keeps running. Its final frame is
        // still on screen, spinner and "esc to interrupt" footer included, so handing the
        // session back to screen inference here re-promotes the pane to "working" with no work
        // in flight — exactly the phantom-running state users see.
        let state = NativeTerminalSurfaceHostState::default();
        let session_id = "self-reported-idle-session";
        let observed = Arc::new(Mutex::new(Vec::new()));
        let observed_for_sink = Arc::clone(&observed);
        let (reported, mut reports) = tokio::sync::mpsc::unbounded_channel();
        state.set_event_sink(Arc::new(move |event| {
            if let NativeTerminalEvent::AgentState(payload) = event {
                observed_for_sink.lock().push(payload.state);
                reported.send(()).expect("report receiver alive");
            }
        }));

        let (tx, messages) = tokio::sync::mpsc::channel(4);
        state
            .attach_daemon_attachment::<tauri::Wry>(
                session_id,
                DaemonAttachment {
                    session_id: session_id.to_string(),
                    epoch: 1,
                    start_sequence: Some(1),
                    end_sequence: Some(1),
                    gap: None,
                    history: bytes::Bytes::new(),
                    history_segments: Vec::new(),
                    pty_cols: None,
                    pty_rows: None,
                    remote_generation: None,
                    vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
                    messages,
                    stream_task: tokio::spawn(std::future::pending()),
                },
                None,
            )
            .expect("attach");

        for reported_state in ["working", "idle"] {
            tx.send(DaemonStreamMessage::AgentState {
                session_id: session_id.into(),
                state: reported_state.into(),
                agent: Some("omo".into()),
                provider_session: None,
                detail: None,
                is_snapshot: false,
                origin: crate::daemon::protocol::AgentStateOrigin::Agent,
                state_source: None,
                outcome: None,
                kind: None,
                last_action: None,
            })
            .await
            .expect("send agent state report");
            tokio::time::timeout(std::time::Duration::from_secs(5), reports.recv())
                .await
                .expect("extension report delivered")
                .expect("event sink alive");
        }
        assert_eq!(
            observed.lock().clone(),
            vec!["working".to_string(), "idle".to_string()]
        );

        // The daemon still reads the agent's own leftover frame as working after its idle report.
        tx.send(screen_reading(session_id, Some("working"), Some("claude")))
            .await
            .expect("send stale screen reading");
        output_barrier(&state, session_id, &tx, 2).await;

        assert_eq!(
            observed.lock().clone(),
            vec!["working".to_string(), "idle".to_string()],
            "a running agent still owns its state after reporting idle; its stale screen must not re-promote the pane"
        );

        state.teardown();
    }

    #[tokio::test]
    async fn process_release_hands_the_session_back_to_screen_inference() {
        // The opposite case: the daemon saw the agent process leave the PTY, so the extension no
        // longer owns this session. Inference must be armed again for whatever runs next, and it
        // must not replay the released activity from the agent's leftover screen.
        let state = NativeTerminalSurfaceHostState::default();
        let session_id = "process-released-session";
        let observed = Arc::new(Mutex::new(Vec::new()));
        let observed_for_sink = Arc::clone(&observed);
        let (reported, mut reports) = tokio::sync::mpsc::unbounded_channel();
        state.set_event_sink(Arc::new(move |event| {
            if let NativeTerminalEvent::AgentState(payload) = event {
                observed_for_sink.lock().push(payload.state);
                reported.send(()).expect("report receiver alive");
            }
        }));

        let (tx, messages) = tokio::sync::mpsc::channel(4);
        state
            .attach_daemon_attachment::<tauri::Wry>(
                session_id,
                DaemonAttachment {
                    session_id: session_id.to_string(),
                    epoch: 1,
                    start_sequence: Some(1),
                    end_sequence: Some(1),
                    gap: None,
                    history: bytes::Bytes::new(),
                    history_segments: Vec::new(),
                    pty_cols: None,
                    pty_rows: None,
                    remote_generation: None,
                    vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
                    messages,
                    stream_task: tokio::spawn(std::future::pending()),
                },
                None,
            )
            .expect("attach");

        for (reported_state, origin) in [
            ("working", crate::daemon::protocol::AgentStateOrigin::Agent),
            (
                "idle",
                crate::daemon::protocol::AgentStateOrigin::ProcessReleased,
            ),
        ] {
            tx.send(DaemonStreamMessage::AgentState {
                session_id: session_id.into(),
                state: reported_state.into(),
                agent: Some("omo".into()),
                provider_session: None,
                detail: None,
                is_snapshot: false,
                origin,
                state_source: None,
                outcome: None,
                kind: None,
                last_action: None,
            })
            .await
            .expect("send agent state report");
            tokio::time::timeout(std::time::Duration::from_secs(5), reports.recv())
                .await
                .expect("agent state delivered")
                .expect("event sink alive");
        }
        assert_eq!(
            observed.lock().clone(),
            vec!["working".to_string(), "idle".to_string()]
        );

        // THE stale frame that causes the reported bug: the exited agent's own spinner footer is
        // still the visible screen after the release, and the daemon reads it as working. It must
        // not re-promote the pane to "working" with no agent alive.
        tx.send(screen_reading(session_id, Some("working"), Some("claude")))
            .await
            .expect("send stale agent screen reading");
        output_barrier(&state, session_id, &tx, 2).await;
        assert_eq!(
            observed.lock().clone(),
            vec!["working".to_string(), "idle".to_string()],
            "the exited agent's leftover spinner must not resurrect the released activity"
        );

        // A new agent is started in the same pane. The daemon sees its process first and says so;
        // that sighting carries no activity, so it must not emit a state of its own.
        tx.send(DaemonStreamMessage::AgentState {
            session_id: session_id.into(),
            state: "idle".into(),
            agent: Some("omo".into()),
            provider_session: None,
            detail: None,
            is_snapshot: false,
            origin: crate::daemon::protocol::AgentStateOrigin::ProcessObserved,
            state_source: None,
            outcome: None,
            kind: None,
            last_action: None,
        })
        .await
        .expect("send process sighting");

        // The new agent then paints its own working screen. Screen inference must still be armed
        // for it, which is what proves the release did not disable detection permanently.
        tx.send(screen_reading(session_id, Some("working"), Some("claude")))
            .await
            .expect("send new agent screen reading");
        tokio::time::timeout(std::time::Duration::from_secs(5), reports.recv())
            .await
            .expect("screen inference re-armed after release")
            .expect("event sink alive");
        assert_eq!(
            observed.lock().clone(),
            vec![
                "working".to_string(),
                "idle".to_string(),
                "working".to_string()
            ],
            "a new agent in a released pane must be detected again"
        );

        state.teardown();
    }

    #[tokio::test]
    async fn rotated_provider_session_reaches_the_frontend_without_an_activity_change() {
        let state = NativeTerminalSurfaceHostState::default();
        let session_id = "conversation-rotation-session";
        let observed = Arc::new(Mutex::new(Vec::new()));
        let observed_for_sink = Arc::clone(&observed);
        let (reported, mut reports) = tokio::sync::mpsc::unbounded_channel();
        state.set_event_sink(Arc::new(move |event| {
            if let NativeTerminalEvent::AgentState(payload) = event {
                observed_for_sink
                    .lock()
                    .push(payload.provider_session.map(|session| session.id));
                reported.send(()).expect("report receiver alive");
            }
        }));

        let (tx, messages) = tokio::sync::mpsc::channel(4);
        let attachment = DaemonAttachment {
            session_id: session_id.to_string(),
            epoch: 1,
            start_sequence: Some(1),
            end_sequence: Some(1),
            gap: None,
            history: bytes::Bytes::new(),
            history_segments: Vec::new(),
            pty_cols: None,
            pty_rows: None,
            remote_generation: None,
            vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
            messages,
            stream_task: tokio::spawn(std::future::pending()),
        };
        state
            .attach_daemon_attachment::<tauri::Wry>(session_id, attachment, None)
            .expect("attach");

        let report = |conversation: &'static str| DaemonStreamMessage::AgentState {
            session_id: session_id.into(),
            state: "working".into(),
            agent: Some("omo".into()),
            detail: None,
            provider_session: Some(crate::daemon::protocol::AgentProviderSession {
                launcher: None,
                key: crate::daemon::protocol::AgentProviderSessionKey::SessionId,
                id: conversation.to_string(),
                transcript_path: None,
            }),
            is_snapshot: false,
            origin: crate::daemon::protocol::AgentStateOrigin::Agent,
            state_source: None,
            outcome: None,
            kind: None,
            last_action: None,
        };

        // The agent stays "working" across `/new`, so an activity-only change test swallows the
        // new conversation and the pane keeps resuming the one it was opened with.
        for conversation in ["conversation-first", "conversation-after-new"] {
            tx.send(report(conversation))
                .await
                .expect("send agent state report");
            tokio::time::timeout(std::time::Duration::from_secs(5), reports.recv())
                .await
                .expect("agent report delivered")
                .expect("event sink alive");
        }

        assert_eq!(
            observed.lock().clone(),
            vec![
                Some("conversation-first".to_string()),
                Some("conversation-after-new".to_string()),
            ],
            "a rotated conversation id must reach the frontend even while the activity repeats"
        );

        // A repeat of the same conversation carries no news and must not be forwarded. The
        // following output frame is the barrier that proves the repeat was already processed.
        let mut updates = state
            .test_session(session_id)
            .lock()
            .update_sender
            .subscribe();
        tx.send(report("conversation-after-new"))
            .await
            .expect("send repeated agent state report");
        tx.send(DaemonStreamMessage::Output {
            session_id: session_id.into(),
            sequence: 2,
            data: b"barrier\r\n".to_vec().into(),
            metrics_read_unix_micros: None,
        })
        .await
        .expect("send barrier output");
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                updates.changed().await.expect("native pump alive");
                if state.test_session(session_id).lock().last_sequence == Some(2) {
                    break;
                }
            }
        })
        .await
        .expect("barrier output processed");

        assert_eq!(
            observed.lock().len(),
            2,
            "an unchanged report must stay coalesced"
        );

        state.teardown();
    }

    #[tokio::test]
    async fn native_terminal_surface_host_extracts_live_selection_snapshot_for_render_input() {
        let state = NativeTerminalSurfaceHostState::default();
        let session_id = "term-selection-snapshot-contract";

        let (_tx, rx) = tokio::sync::mpsc::channel(16);
        let stream_task = tokio::spawn(async {});

        let attachment = DaemonAttachment {
            session_id: session_id.to_string(),
            epoch: 1,
            start_sequence: Some(1),
            end_sequence: Some(1),
            gap: None,
            history: bytes::Bytes::from(b"orca selection rendering verification\r\n".to_vec()),
            history_segments: Vec::new(),
            pty_cols: None,
            pty_rows: None,
            remote_generation: None,
            vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
            messages: rx,
            stream_task,
        };

        state
            .attach_daemon_attachment::<tauri::Wry>(session_id, attachment, None)
            .expect("attach daemon session");

        // Before selection is made, production render input selection must be None
        let initial_input = state
            .render_snapshot_for_session(session_id)
            .expect("query initial render snapshot input")
            .expect("session exists");
        assert_eq!(initial_input.selection, None);
        assert_eq!(initial_input.snapshot.cols, 80);

        // Install an active word selection ("orca" -> cols 0..3 on row 0)
        state
            .with_session_terminal(session_id, |term| term.select_word_at(0, 0))
            .expect("select word at (0, 0)");

        let input = state
            .render_snapshot_for_session(session_id)
            .expect("query live render snapshot input")
            .expect("session exists");

        let live_selection = input
            .selection
            .expect("production render input must include live SelectionSnapshot instead of None");

        assert_eq!(
            live_selection,
            SelectionSnapshot {
                start_col: 0,
                start_row: 0,
                end_col: 3,
                end_row: 0,
            }
        );
        assert_eq!(input.snapshot.cols, 80);

        // Clear selection and verify render input returns to None
        state
            .with_session_terminal(session_id, |term| term.clear_selection())
            .expect("clear selection");

        let cleared_input = state
            .render_snapshot_for_session(session_id)
            .expect("query cleared render snapshot input")
            .expect("session exists");
        assert_eq!(cleared_input.selection, None);

        state.teardown();
    }

    #[tokio::test]
    async fn attach_replays_history_at_daemon_pty_size() {
        let state = NativeTerminalSurfaceHostState::default();
        let session_id = "daemon-pty-size-attach";
        let (_tx, messages) = tokio::sync::mpsc::channel(1);
        let attachment = DaemonAttachment {
            session_id: session_id.to_string(),
            epoch: 1,
            start_sequence: Some(1),
            end_sequence: Some(1),
            gap: None,
            history: bytes::Bytes::from(b"\x1b[100GX".to_vec()),
            history_segments: Vec::new(),
            pty_cols: Some(120),
            pty_rows: Some(30),
            remote_generation: None,
            vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
            messages,
            stream_task: tokio::spawn(std::future::pending()),
        };

        state
            .attach_daemon_attachment::<tauri::Wry>(session_id, attachment, None)
            .expect("attach daemon session with reported pty size");

        let handle = state.test_session(session_id);
        let sess = handle.lock();
        assert_eq!(sess.terminal.dimensions().unwrap(), (120, 30));
        let snap = sess.terminal.render_snapshot().unwrap();
        assert_eq!(snap.grid[0][99].text, "X");
        drop(sess);
        state.teardown();
    }

    #[tokio::test]
    async fn attach_replays_segmented_history_across_resizes() {
        let state = NativeTerminalSurfaceHostState::default();
        let session_id = "daemon-segmented-history-attach";
        let (_tx, messages) = tokio::sync::mpsc::channel(1);
        let attachment = DaemonAttachment {
            session_id: session_id.to_string(),
            epoch: 1,
            start_sequence: Some(1),
            end_sequence: Some(2),
            gap: None,
            history: bytes::Bytes::from(b"A\x1b[100GX".to_vec()),
            history_segments: vec![
                crate::terminal::output_hub::HistorySegment {
                    cols: Some(80),
                    rows: Some(24),
                    bytes: b"A".to_vec(),
                },
                crate::terminal::output_hub::HistorySegment {
                    cols: Some(120),
                    rows: Some(30),
                    bytes: b"\x1b[100GX".to_vec(),
                },
            ],
            pty_cols: None,
            pty_rows: None,
            remote_generation: None,
            vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
            messages,
            stream_task: tokio::spawn(std::future::pending()),
        };

        state
            .attach_daemon_attachment::<tauri::Wry>(session_id, attachment, None)
            .expect("attach daemon session with segmented history");

        let handle = state.test_session(session_id);
        let sess = handle.lock();
        assert_eq!(sess.terminal.dimensions().unwrap(), (120, 30));
        let snap = sess.terminal.render_snapshot().unwrap();
        assert_eq!(snap.grid[0][0].text, "A");
        assert_eq!(snap.grid[0][99].text, "X");
        drop(sess);
        state.teardown();
    }

    #[tokio::test]
    async fn test_set_attention_frame_updates_session_state() {
        let state = NativeTerminalSurfaceHostState::default();
        let session_id = "test-session-attention-frame";
        let (_tx, messages) = tokio::sync::mpsc::channel(1);
        let attachment = DaemonAttachment {
            session_id: session_id.to_string(),
            epoch: 1,
            start_sequence: Some(1),
            end_sequence: Some(2),
            gap: None,
            history: bytes::Bytes::from(b"hello".to_vec()),
            history_segments: Vec::new(),
            pty_cols: Some(80),
            pty_rows: Some(24),
            remote_generation: None,
            vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
            messages,
            stream_task: tokio::spawn(std::future::pending()),
        };
        state
            .attach_daemon_attachment::<tauri::Wry>(session_id, attachment, None)
            .expect("attach daemon session");

        // Initial attention frame should be false
        let render_input = state
            .render_snapshot_for_session(session_id)
            .unwrap()
            .unwrap();
        assert!(!render_input.attention_frame);

        // Enable attention frame
        state
            .set_attention_frame(session_id, true)
            .expect("set attention frame true");
        let render_input = state
            .render_snapshot_for_session(session_id)
            .unwrap()
            .unwrap();
        assert!(render_input.attention_frame);

        // Disable attention frame
        state
            .set_attention_frame(session_id, false)
            .expect("set attention frame false");
        let render_input = state
            .render_snapshot_for_session(session_id)
            .unwrap()
            .unwrap();
        assert!(!render_input.attention_frame);

        state.teardown();
    }

    #[tokio::test]
    async fn resize_preserves_scrollback_ratio_when_scrolled_up() {
        let state = NativeTerminalSurfaceHostState::default();
        let session_id = "test-scroll-ratio-session";
        let cell_metrics = font_manager::derived_cell_metrics();

        let request = |cols, rows| NativeTerminalBoundsRequest {
            session_id: session_id.to_string(),
            bounds: LogicalBounds {
                x: 0.0,
                y: 0.0,
                width: cols as f64 * cell_metrics.width_px as f64,
                height: rows as f64 * cell_metrics.height_px as f64,
                scale_factor: 1.0,
            },
        };

        state
            .prepare_session_layout(request(80, 24), cell_metrics)
            .expect("create initial grid");

        // Feed enough lines to create a substantial scrollback buffer
        let mut text = String::new();
        for i in 0..100 {
            text.push_str(&format!("Line number {}\r\n", i));
        }
        let (_tx, messages) = tokio::sync::mpsc::channel(1);
        let attachment = DaemonAttachment {
            session_id: session_id.to_string(),
            epoch: 1,
            start_sequence: Some(1),
            end_sequence: Some(1),
            gap: None,
            history: bytes::Bytes::from(text.into_bytes()),
            history_segments: Vec::new(),
            pty_cols: None,
            pty_rows: None,
            remote_generation: None,
            vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
            messages,
            stream_task: tokio::spawn(std::future::pending()),
        };
        state
            .attach_daemon_attachment::<tauri::Wry>(session_id, attachment, None)
            .expect("attach daemon session");

        // Now scroll up to half of scrollback
        let initial_sb = {
            let handle = state.test_session(session_id);
            let session = handle.lock();
            session.terminal.scrollbar().unwrap()
        };
        let initial_max = initial_sb.total.saturating_sub(initial_sb.len);
        assert!(initial_max > 0, "must have scrollback lines");

        let half_offset = (initial_max / 2) as usize;
        {
            let handle = state.test_session(session_id);
            let mut session = handle.lock();
            session
                .terminal
                .scroll_viewport(crate::native_terminal::ScrollViewport::Row(half_offset))
                .unwrap();
        }

        // Resize the terminal height (e.g. 24 -> 30)
        state
            .prepare_session_layout(request(80, 30), cell_metrics)
            .expect("resize grid");

        // Check that after resize, we are still scrolled up near half rather than reset to 0 or max_offset
        let new_sb = {
            let handle = state.test_session(session_id);
            let session = handle.lock();
            session.terminal.scrollbar().unwrap()
        };
        let new_max = new_sb.total.saturating_sub(new_sb.len);
        assert!(new_max > 0);
        // Ensure new_sb.offset is not reset to max_offset (which represents bottom)
        assert!(
            new_sb.offset < new_max,
            "viewport must remain scrolled up, not snapped to bottom"
        );
        let ratio = new_sb.offset as f64 / new_max as f64;
        assert!(
            (ratio - 0.5).abs() < 0.1,
            "viewport scroll ratio should be preserved near 0.5, got {}",
            ratio
        );

        state.teardown();
    }

    #[tokio::test]
    async fn resize_keeps_viewport_at_bottom_when_at_bottom() {
        let state = NativeTerminalSurfaceHostState::default();
        let session_id = "test-bottom-lock-session";
        let cell_metrics = font_manager::derived_cell_metrics();

        let request = |cols, rows| NativeTerminalBoundsRequest {
            session_id: session_id.to_string(),
            bounds: LogicalBounds {
                x: 0.0,
                y: 0.0,
                width: cols as f64 * cell_metrics.width_px as f64,
                height: rows as f64 * cell_metrics.height_px as f64,
                scale_factor: 1.0,
            },
        };

        state
            .prepare_session_layout(request(80, 24), cell_metrics)
            .expect("create initial grid");

        // Feed enough lines to create a substantial scrollback buffer
        let mut text = String::new();
        for i in 0..100 {
            text.push_str(&format!("Line number {}\r\n", i));
        }
        let (_tx, messages) = tokio::sync::mpsc::channel(1);
        let attachment = DaemonAttachment {
            session_id: session_id.to_string(),
            epoch: 1,
            start_sequence: Some(1),
            end_sequence: Some(1),
            gap: None,
            history: bytes::Bytes::from(text.into_bytes()),
            history_segments: Vec::new(),
            pty_cols: None,
            pty_rows: None,
            remote_generation: None,
            vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
            messages,
            stream_task: tokio::spawn(std::future::pending()),
        };
        state
            .attach_daemon_attachment::<tauri::Wry>(session_id, attachment, None)
            .expect("attach daemon session");

        // Resize columns and rows (e.g. 80x24 -> 120x30, simulating closing a pane or widening window)
        state
            .prepare_session_layout(request(120, 30), cell_metrics)
            .expect("resize grid");

        let assert_bottom_locked = |label: &str| {
            let sb = {
                let handle = state.test_session(session_id);
                let session = handle.lock();
                session.terminal.scrollbar().unwrap()
            };
            let max_offset = sb.total.saturating_sub(sb.len);
            assert!(max_offset > 0, "{label}: scrollback must exist");
            assert_eq!(
                sb.offset, max_offset,
                "{label}: viewport must remain locked at bottom (offset == max_offset)"
            );
        };
        assert_bottom_locked("combined cols+rows grow");

        // Width-only grow (horizontal pane close in a split)
        state
            .prepare_session_layout(request(160, 30), cell_metrics)
            .expect("width-only resize");
        assert_bottom_locked("width-only grow");

        // Height shrink pushes rows into scrollback (opposite max_offset direction)
        state
            .prepare_session_layout(request(160, 12), cell_metrics)
            .expect("height shrink");
        assert_bottom_locked("height shrink");

        state.teardown();
    }

    #[tokio::test]
    async fn resize_absorbs_sigwinch_redraw_instead_of_painting_it_frame_by_frame() {
        // A resized PTY gets SIGWINCH, and an inline TUI answers by clearing the screen and
        // reprinting its whole transcript. Painting each chunk of that reprint is the pane
        // visibly scrolling from the top again after every window or pane resize.
        let mut harness = DirectRenderHarness::new(vec![SimulatedAcquisition::Frame]);
        harness
            .window
            .state::<RenderDispatch>()
            .require_deferred
            .store(false, Ordering::SeqCst);
        let session_id = harness.request.session_id.clone();
        while harness.dispatched.try_recv().is_ok() {}
        let mut resized = harness.request.clone();
        resized.bounds.width += 200.0;
        harness
            .state
            .prepare_session_layout(resized, font_manager::derived_cell_metrics())
            .expect("resize an attached grid");

        let mut reprint = String::from("\x1b[2J\x1b[3J\x1b[H");
        for line in 0..200 {
            reprint.push_str(&format!("transcript line {line}\r\n"));
        }
        for (sequence, data) in [(2, reprint.into_bytes()), (3, b"> prompt".to_vec())] {
            harness
                ._output
                .send(DaemonStreamMessage::Output {
                    session_id: session_id.clone().into(),
                    sequence,
                    data: data.into(),
                    metrics_read_unix_micros: None,
                })
                .await
                .expect("send redraw chunk");
        }
        // `tokio::test` runs the pump on this thread, and the pump applies a chunk and makes its
        // paint decision in one poll with no await between, so once the last chunk is applied
        // its scheduling decision has been made too.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while read_session(&harness.state.sessions, &session_id, |s| s.last_sequence).flatten()
                != Some(3)
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("pump must apply the redraw burst");

        assert!(
            harness.dispatched.try_recv().is_err(),
            "no frame may be painted while the post-resize redraw is still streaming"
        );
        assert!(
            !harness.state.is_session_render_pending(&session_id),
            "the redraw burst must not schedule a paint per chunk"
        );

        // Once the burst goes idle the finished redraw is painted exactly once.
        let dispatched =
            tokio::time::timeout(std::time::Duration::from_secs(5), harness.dispatched.recv())
                .await
                .expect("the drained redraw must be painted")
                .expect("dispatch channel open");
        drop(dispatched);
    }

    /// Todo 27 test hook: the session pump arms no timer of its own for agent state. A burst of
    /// agent-looking output (the old pane re-ran a skipped detection 60 ms after every burst)
    /// leaves at most the scrollback-compression idle timer armed, and a blocked reading from the
    /// daemon reaches the pane's event sink without any timer.
    #[tokio::test]
    async fn a_burst_arms_no_agent_timer_and_a_blocked_reading_is_emitted_at_once() {
        let state = NativeTerminalSurfaceHostState::default();
        let session_id = "burst-no-timer-session";
        let observed = Arc::new(Mutex::new(Vec::new()));
        let observed_for_sink = Arc::clone(&observed);
        let (reported, mut reports) = tokio::sync::mpsc::unbounded_channel();
        state.set_event_sink(Arc::new(move |event| {
            if let NativeTerminalEvent::AgentState(payload) = event {
                observed_for_sink.lock().push(payload.state);
                reported
                    .send(std::time::Instant::now())
                    .expect("report receiver alive");
            }
        }));
        let (tx, messages) = tokio::sync::mpsc::channel(64);
        state
            .attach_daemon_attachment::<tauri::Wry>(
                session_id,
                screen_test_attachment(session_id, b"", messages),
                None,
            )
            .expect("attach");
        let slot = state
            .session_snapshot_slot(session_id)
            .expect("snapshot slot");

        for sequence in 2..40 {
            tx.send(DaemonStreamMessage::Output {
                session_id: session_id.into(),
                sequence,
                data: b"\x1b[2J\x1b[H  Working (esc to interrupt)\r\nAction Required: allow command?\r\n"
                    .to_vec()
                    .into(),
                metrics_read_unix_micros: None,
            })
            .await
            .expect("send burst chunk");
        }
        output_barrier(&state, session_id, &tx, 40).await;
        let compression = crate::native_terminal::compression::COMPRESSION_IDLE_DELAY;
        // Let the pump reach its idle wait after the burst: a timer it arms is recorded before it
        // parks, and the next message proves it parked.
        output_barrier(&state, session_id, &tx, 41).await;
        let armed = slot.idle_wakeups();
        eprintln!("L27_PUMP_IDLE_WAKEUPS armed={armed:?}");
        assert!(
            armed.iter().all(|wakeup| *wakeup > compression / 2),
            "only the scrollback-compression idle timer may be armed after a burst: {armed:?}"
        );
        assert!(
            observed.lock().is_empty(),
            "output alone produces no agent state in the pane"
        );

        let sent = std::time::Instant::now();
        tx.send(screen_reading(session_id, Some("blocked"), Some("claude")))
            .await
            .expect("send blocked reading");
        let emitted = tokio::time::timeout(std::time::Duration::from_secs(5), reports.recv())
            .await
            .expect("blocked reading delivered")
            .expect("event sink alive");
        eprintln!(
            "L27_PANE_BLOCKED_EMIT_US={}",
            emitted.duration_since(sent).as_micros()
        );
        assert_eq!(observed.lock().clone(), vec!["blocked".to_string()]);
        state.teardown();
    }

    #[tokio::test]
    async fn lagged_recovery_restores_grid_to_pane_layout_dimensions() {
        let state = NativeTerminalSurfaceHostState::default();
        let session_id = "lagged-dims-restore-session";
        let cell_metrics = font_manager::derived_cell_metrics();

        // Create the pane layout first so the session exists with layout (120, 30).
        state
            .prepare_session_layout(
                NativeTerminalBoundsRequest {
                    session_id: session_id.to_string(),
                    bounds: LogicalBounds {
                        x: 0.0,
                        y: 0.0,
                        width: 120.0 * cell_metrics.width_px as f64,
                        height: 30.0 * cell_metrics.height_px as f64,
                        scale_factor: 1.0,
                    },
                },
                cell_metrics,
            )
            .expect("create pane layout");

        let (tx, messages) = tokio::sync::mpsc::channel(4);
        let attachment = DaemonAttachment {
            session_id: session_id.to_string(),
            epoch: 1,
            start_sequence: Some(1),
            end_sequence: Some(1),
            gap: None,
            history: bytes::Bytes::from(b"seed\r\n".to_vec()),
            history_segments: Vec::new(),
            pty_cols: None,
            pty_rows: None,
            remote_generation: None,
            vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
            messages,
            stream_task: tokio::spawn(std::future::pending()),
        };
        state
            .attach_daemon_attachment::<tauri::Wry>(session_id, attachment, None)
            .expect("attach daemon session");

        let mut updates = state.subscribe_session_update(session_id).unwrap();
        let coordinator = state.session_render_coordinator(session_id).unwrap();
        assert!(coordinator.schedule_render());
        assert!(coordinator.begin_render());

        // Lagged recovery whose last history segment was recorded at a much narrower size;
        // feed_attachment_history resizes the grid through each segment and leaves it at the
        // last one (40x10). The handler must restore the pane layout size (120x30) before
        // locking the viewport to the bottom, otherwise the bottom lock applies to the
        // wrong grid.
        tx.send(DaemonStreamMessage::Lagged {
            session_id: session_id.into(),
            requested_after_sequence: 1,
            available_from_sequence: 2,
            start_sequence: Some(2),
            end_sequence: Some(3),
            history: bytes::Bytes::from_static(b"replayed at narrow width\r\n"),
            segments: vec![crate::daemon::protocol::HistorySegmentWire {
                cols: Some(40),
                rows: Some(10),
                bytes: bytes::Bytes::from(b"replayed at narrow width\r\n".to_vec()),
            }],
            replay_is_delta: None,
        })
        .await
        .expect("send lagged recovery");

        tokio::time::timeout(std::time::Duration::from_secs(5), updates.changed())
            .await
            .expect("recovery delivered")
            .expect("session alive");
        let snapshot = state.snapshot_for_session(session_id).unwrap().unwrap();
        assert_eq!((snapshot.cols, snapshot.rows), (120, 30));
        assert!(
            coordinator.finish_render(),
            "recovery must request a follow-up frame"
        );

        assert!(coordinator.begin_render());
        tx.send(DaemonStreamMessage::Gap {
            session_id: session_id.into(),
            requested_after_sequence: 3,
            available_from_sequence: 4,
        })
        .await
        .expect("send gap");
        tokio::time::timeout(std::time::Duration::from_secs(5), updates.changed())
            .await
            .expect("gap delivered")
            .expect("session alive");
        assert!(
            coordinator.finish_render(),
            "gap must request a follow-up frame"
        );

        state.teardown();
    }

    #[tokio::test]
    async fn attach_daemon_attachment_with_bounds_tolerates_invalid_initial_bounds() {
        let state = NativeTerminalSurfaceHostState::default();
        let session_id = "test-invalid-bounds-attach";
        let (_tx, messages) = tokio::sync::mpsc::channel(1);
        let attachment = DaemonAttachment {
            session_id: session_id.to_string(),
            epoch: 1,
            start_sequence: Some(1),
            end_sequence: Some(1),
            gap: None,
            history: bytes::Bytes::from(b"hello\r\n".to_vec()),
            history_segments: Vec::new(),
            pty_cols: Some(80),
            pty_rows: Some(24),
            remote_generation: None,
            vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
            messages,
            stream_task: tokio::spawn(std::future::pending()),
        };

        let invalid_bounds = LogicalBounds {
            x: 0.0,
            y: 0.0,
            width: 0.0,
            height: 0.0,
            scale_factor: 1.0,
        };

        let result = state.attach_daemon_attachment_with_bounds::<tauri::Wry>(
            session_id,
            attachment,
            None,
            Some(invalid_bounds),
        );
        assert!(
            result.is_ok(),
            "attach must succeed with fallback dimensions even if initial bounds are invalid"
        );

        let dims = {
            let handle = state.test_session(session_id);
            let session = handle.lock();
            session.terminal.dimensions().expect("terminal dimensions")
        };
        assert_eq!(
            dims,
            (80, 24),
            "terminal should fall back to daemon PTY dimensions"
        );

        state.teardown();
    }

    #[tokio::test]
    async fn reattach_existing_session_with_bounds_tolerates_invalid_bounds() {
        let state = NativeTerminalSurfaceHostState::default();
        let session_id = "test-invalid-bounds-reattach";
        let (_tx, messages) = tokio::sync::mpsc::channel(1);
        let attachment = DaemonAttachment {
            session_id: session_id.to_string(),
            epoch: 1,
            start_sequence: Some(1),
            end_sequence: Some(1),
            gap: None,
            history: bytes::Bytes::from(b"hello\r\n".to_vec()),
            history_segments: Vec::new(),
            pty_cols: Some(80),
            pty_rows: Some(24),
            remote_generation: None,
            vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
            messages,
            stream_task: tokio::spawn(std::future::pending()),
        };

        state
            .attach_daemon_attachment::<tauri::Wry>(session_id, attachment, None)
            .expect("initial attach");

        // Reattach with invalid bounds (0 height/width)
        let invalid_bounds = LogicalBounds {
            x: 0.0,
            y: 0.0,
            width: 0.0,
            height: 0.0,
            scale_factor: 1.0,
        };

        let result = state.reattach_existing_session_with_bounds(session_id, Some(invalid_bounds));
        assert!(
            result.is_ok_and(|rebound| rebound),
            "reattach must succeed and return true even with invalid bounds"
        );

        let dims = {
            let handle = state.test_session(session_id);
            let session = handle.lock();
            session.terminal.dimensions().expect("terminal dimensions")
        };
        assert_eq!(dims, (80, 24), "terminal should keep existing dimensions");

        state.teardown();
    }

    #[tokio::test]
    async fn test_fresh_startup_with_bounds_preserves_startup_pty_writes() {
        let state = NativeTerminalSurfaceHostState::default();
        let session_id = "test-fresh-startup-bounds";
        state.mark_pending_startup(session_id);

        let (_tx, messages) = tokio::sync::mpsc::channel(1);
        let attachment = DaemonAttachment {
            session_id: session_id.to_string(),
            epoch: 1,
            start_sequence: Some(1),
            end_sequence: Some(1),
            gap: None,
            // Shell emits CPR query during startup
            history: bytes::Bytes::from(b"\x1b[6n".to_vec()),
            history_segments: Vec::new(),
            pty_cols: Some(80),
            pty_rows: Some(24),
            remote_generation: Some(1),
            vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
            messages,
            stream_task: tokio::spawn(std::future::pending()),
        };

        let initial_bounds = LogicalBounds {
            x: 0.0,
            y: 0.0,
            width: 800.0,
            height: 600.0,
            scale_factor: 1.0,
        };

        // Attach with bounds: prepare_session_layout runs first and pre-creates session
        state
            .attach_daemon_attachment_with_bounds::<tauri::Wry>(
                session_id,
                attachment,
                None,
                Some(initial_bounds),
            )
            .expect("attach with bounds");

        let buffered_writes = {
            let handle = state.test_session(session_id);
            let session = handle.lock();
            session.terminal.buffered_pty_writes()
        };

        // H1 regression check: Startup CPR must be retained in buffer with its remote generation, NOT discarded
        assert!(
            !buffered_writes.is_empty(),
            "fresh startup with bounds must retain startup CPR response"
        );
        assert_eq!(buffered_writes[0].generation, Some(1));
        assert!(buffered_writes[0].data.ends_with(b"R"));

        state.teardown();
    }

    #[tokio::test]
    async fn test_reconstruction_without_pending_startup_discards_buffered_queries() {
        let state = NativeTerminalSurfaceHostState::default();
        let session_id = "test-reconstruction-discard";
        // Do NOT mark pending startup: this is a display reconstruction of an existing session

        let (_tx, messages) = tokio::sync::mpsc::channel(1);
        let attachment = DaemonAttachment {
            session_id: session_id.to_string(),
            epoch: 1,
            start_sequence: Some(1),
            end_sequence: Some(1),
            gap: None,
            history: bytes::Bytes::from(b"\x1b[6n".to_vec()),
            history_segments: Vec::new(),
            pty_cols: Some(80),
            pty_rows: Some(24),
            remote_generation: Some(1),
            vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
            messages,
            stream_task: tokio::spawn(std::future::pending()),
        };

        state
            .attach_daemon_attachment::<tauri::Wry>(session_id, attachment, None)
            .expect("attach reconstruction");

        let buffered_writes = {
            let handle = state.test_session(session_id);
            let session = handle.lock();
            session.terminal.buffered_pty_writes()
        };

        // R7/H1 regression check: Display reconstruction must discard replayed queries
        assert!(
            buffered_writes.is_empty(),
            "display reconstruction must discard replayed query responses"
        );

        state.teardown();
    }

    #[tokio::test]
    async fn client_live_only_ownership_suppresses_startup_history_cpr_and_answers_live_once() {
        let state = NativeTerminalSurfaceHostState::default();
        let session_id = "test-client-live-only-cpr";
        state.mark_pending_startup(session_id);

        let (tx, messages) = tokio::sync::mpsc::channel(4);
        let attachment = DaemonAttachment {
            session_id: session_id.to_string(),
            epoch: 1,
            start_sequence: Some(1),
            end_sequence: Some(1),
            gap: None,
            history: bytes::Bytes::from(b"\x1b[6n".to_vec()),
            history_segments: Vec::new(),
            pty_cols: Some(80),
            pty_rows: Some(24),
            remote_generation: Some(1),
            vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::ClientLiveOnly,
            messages,
            stream_task: tokio::spawn(std::future::pending()),
        };

        state
            .attach_daemon_attachment::<tauri::Wry>(session_id, attachment, None)
            .expect("attach client-live-only session");

        let mut update_rx = {
            let handle = state.test_session(session_id);
            let session = handle.lock();
            assert!(
                session.terminal.buffered_pty_writes().is_empty(),
                "daemon already answered startup history ESC[6n]; native surface must not duplicate it"
            );
            session.update_sender.subscribe()
        };

        tx.send(DaemonStreamMessage::Output {
            session_id: session_id.into(),
            sequence: 2,
            data: bytes::Bytes::from_static(b"\x1b[6n"),
            metrics_read_unix_micros: None,
        })
        .await
        .expect("send live DSR");

        tokio::time::timeout(std::time::Duration::from_secs(5), update_rx.changed())
            .await
            .expect("live DSR applied")
            .expect("update channel open");

        let live_writes = {
            let handle = state.test_session(session_id);
            let session = handle.lock();
            session.terminal.buffered_pty_writes()
        };
        assert_eq!(
            live_writes.len(),
            1,
            "native surface must answer live DSR exactly once: {live_writes:?}"
        );
        assert!(live_writes[0].data.ends_with(b"R"));

        state.teardown();
    }

    #[tokio::test]
    async fn host_ownership_keeps_native_surface_vt_query_writes_suppressed_for_history_and_live() {
        let state = NativeTerminalSurfaceHostState::default();
        let session_id = "test-host-owned-cpr";
        state.mark_pending_startup(session_id);

        let (tx, messages) = tokio::sync::mpsc::channel(4);
        let attachment = DaemonAttachment {
            session_id: session_id.to_string(),
            epoch: 1,
            start_sequence: Some(1),
            end_sequence: Some(1),
            gap: None,
            history: bytes::Bytes::from(b"\x1b[6n".to_vec()),
            history_segments: Vec::new(),
            pty_cols: Some(80),
            pty_rows: Some(24),
            remote_generation: Some(1),
            vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Host,
            messages,
            stream_task: tokio::spawn(std::future::pending()),
        };

        state
            .attach_daemon_attachment::<tauri::Wry>(session_id, attachment, None)
            .expect("attach host-owned session");

        let mut update_rx = {
            let handle = state.test_session(session_id);
            let session = handle.lock();
            assert!(
                session.terminal.buffered_pty_writes().is_empty(),
                "host-owned session must suppress startup history queries"
            );
            session.update_sender.subscribe()
        };

        tx.send(DaemonStreamMessage::Output {
            session_id: session_id.into(),
            sequence: 2,
            data: bytes::Bytes::from_static(b"\x1b[6n"),
            metrics_read_unix_micros: None,
        })
        .await
        .expect("send live DSR");

        tokio::time::timeout(std::time::Duration::from_secs(5), update_rx.changed())
            .await
            .expect("live DSR applied")
            .expect("update channel open");

        let live_writes = {
            let handle = state.test_session(session_id);
            let session = handle.lock();
            session.terminal.buffered_pty_writes()
        };
        assert!(
            live_writes.is_empty(),
            "host-owned session must keep live VT queries suppressed on native surface: {live_writes:?}"
        );

        state.teardown();
    }

    #[tokio::test]
    async fn receipt_path_builds_zero_snapshots_while_render_path_builds_snapshots() {
        let harness = DirectRenderHarness::new(vec![SimulatedAcquisition::Frame]);
        RENDER_SNAPSHOT_CALL_COUNT.store(0, Ordering::SeqCst);

        harness
            .state
            .get_receipt(&harness.window, &harness.request.session_id)
            .expect("receipt query");
        assert_eq!(
            RENDER_SNAPSHOT_CALL_COUNT.load(Ordering::SeqCst),
            0,
            "receipt path must build zero render snapshots"
        );

        harness
            .state
            .render(&harness.window, harness.request.clone())
            .expect("render frame");
        assert!(
            RENDER_SNAPSHOT_CALL_COUNT.load(Ordering::SeqCst) > 0,
            "render path must build snapshots"
        );
    }

    #[tokio::test]
    async fn output_batches_between_two_renders_build_one_frame_with_the_latest_content() {
        let mut harness = DirectRenderHarness::new(vec![SimulatedAcquisition::Frame]);
        // The pump dispatches from this test's runtime thread; there is no retry to police here.
        harness
            .window
            .state::<RenderDispatch>()
            .require_deferred
            .store(false, Ordering::SeqCst);
        let session_id = harness.request.session_id.clone();
        let slot = harness.state.session_snapshot_slot(&session_id).unwrap();
        let handle = harness.state.test_session(&session_id);
        let mut updates = {
            let mut session = handle.lock();
            // Not a post-resize redraw: every batch must take the normal render path.
            session.pty_resized_at = None;
            session.update_sender.subscribe()
        };
        updates.borrow_and_update();
        let mut presentations = slot.subscribe_presentations();
        presentations.borrow_and_update();
        let generation_before = slot.generation();

        for sequence in 2..=6u64 {
            harness
                ._output
                .send(DaemonStreamMessage::Output {
                    session_id: session_id.clone().into(),
                    sequence,
                    data: format!("batch-{sequence}\r\n").into_bytes().into(),
                    metrics_read_unix_micros: None,
                })
                .await
                .expect("pump alive");
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while handle.lock().last_sequence < Some(sequence) {
                    updates.changed().await.expect("session alive");
                }
            })
            .await
            .expect("pump applied the batch");
        }
        assert_eq!(
            slot.generation(),
            generation_before,
            "output batches must not build frames before the render runs"
        );
        assert!(slot.is_stale());

        // The first batch scheduled the one render; the later batches coalesced into it.
        let render = harness
            .dispatched
            .try_recv()
            .expect("output scheduled a render");
        assert!(
            harness.dispatched.try_recv().is_err(),
            "later batches coalesce into the scheduled render"
        );
        render();

        assert_eq!(
            slot.generation(),
            generation_before + 1,
            "five output batches between two renders must build exactly one frame"
        );
        assert!(!slot.is_stale());
        let frame = slot.consume().expect("rendered frame");
        let rows: Vec<String> = (0..frame.input.snapshot.rows as usize)
            .map(|row| frame.input.snapshot.row_text(row))
            .collect();
        assert!(
            rows.iter().any(|row| row.contains("batch-6")),
            "the rendered frame must hold the latest output: {rows:?}"
        );
        let presented = (*presentations.borrow_and_update()).expect("the render presented");
        assert!(presented.receipt.presented);
        assert_eq!(
            presented.generation, frame.generation,
            "the presented frame is the one just built"
        );
        assert!(
            !harness.state.is_session_render_pending(&session_id),
            "no follow-up without new output"
        );
    }

    /// Sends one output batch through the real pump and waits until it is applied.
    async fn send_applied_batch(harness: &DirectRenderHarness, sequence: u64, text: &str) {
        let handle = harness.state.test_session(&harness.request.session_id);
        let mut updates = handle.lock().update_sender.subscribe();
        harness
            ._output
            .send(DaemonStreamMessage::Output {
                session_id: harness.request.session_id.clone().into(),
                sequence,
                data: format!("{text}\r\n").into_bytes().into(),
                metrics_read_unix_micros: None,
            })
            .await
            .expect("pump alive");
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while handle.lock().last_sequence < Some(sequence) {
                updates.changed().await.expect("session alive");
            }
        })
        .await
        .expect("pump applied the batch");
    }

    fn pump_driven_harness(acquisitions: Vec<SimulatedAcquisition>) -> DirectRenderHarness {
        let harness = DirectRenderHarness::new(acquisitions);
        // The pump dispatches from this test's runtime thread; there is no retry to police here.
        harness
            .window
            .state::<RenderDispatch>()
            .require_deferred
            .store(false, Ordering::SeqCst);
        // Not a post-resize redraw: every batch takes the normal render path.
        harness
            .state
            .test_session(&harness.request.session_id)
            .lock()
            .pty_resized_at = None;
        harness
    }

    fn frame_contains(
        frame: &crate::native_terminal::snapshot_slot::PublishedFrame,
        text: &str,
    ) -> bool {
        (0..frame.input.snapshot.rows as usize)
            .any(|row| frame.input.snapshot.row_text(row).contains(text))
    }

    #[tokio::test]
    async fn a_render_never_waits_for_a_busy_session_and_its_follow_up_shows_the_output() {
        let mut harness = pump_driven_harness(vec![
            SimulatedAcquisition::Frame,
            SimulatedAcquisition::Frame,
        ]);
        let session_id = harness.request.session_id.clone();
        let slot = harness.state.session_snapshot_slot(&session_id).unwrap();
        let handle = harness.state.test_session(&session_id);
        {
            // The harness target asserts the session is free while it paints; here another thread
            // holds it on purpose.
            let mut hosts = harness.state.hosts.lock();
            match &mut viewer_host_mut(&mut hosts, &session_id, "main")
                .unwrap()
                .frame_target
            {
                HostFrameTarget::Injected(target) => target.assert_host_locked = Box::new(|| {}),
                HostFrameTarget::Native(_) => {
                    unreachable!("harness installs an injected frame target")
                }
            }
        }
        let generation_before = slot.generation();
        send_applied_batch(&harness, 2, "busy-output").await;
        let render = harness
            .dispatched
            .try_recv()
            .expect("output scheduled a render");

        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder_handle = Arc::clone(&handle);
        let holder = std::thread::spawn(move || {
            let _guard = holder_handle.lock();
            locked_tx.send(()).unwrap();
            // A render that waited for this guard could only return after this times out.
            release_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .is_ok()
        });
        locked_rx.recv().unwrap();
        render();
        release_tx.send(()).unwrap();
        assert!(
            holder.join().unwrap(),
            "the render must not wait while another thread holds the session"
        );
        assert_eq!(
            slot.generation(),
            generation_before,
            "a busy session is skipped, not waited for"
        );
        assert!(slot.is_stale());

        // The skipped build scheduled a follow-up render, which now builds the current frame.
        harness.execute_dispatched().await;
        assert_eq!(slot.generation(), generation_before + 1);
        assert!(!slot.is_stale());
        assert!(frame_contains(&slot.consume().unwrap(), "busy-output"));
    }

    #[tokio::test]
    async fn the_first_frame_after_an_occluded_surface_turns_visible_shows_current_output() {
        let mut harness = pump_driven_harness(vec![
            SimulatedAcquisition::Occluded,
            SimulatedAcquisition::Frame,
        ]);
        let session_id = harness.request.session_id.clone();
        let slot = harness.state.session_snapshot_slot(&session_id).unwrap();

        send_applied_batch(&harness, 2, "before-hide").await;
        harness
            .dispatched
            .try_recv()
            .expect("output scheduled a render")();
        assert!(
            slot.render_suspended(),
            "the surface reported occlusion through the completion path"
        );
        assert!(
            harness.dispatched.try_recv().is_err(),
            "an occluded surface arms no retry"
        );

        let mut presentations = slot.subscribe_presentations();
        presentations.borrow_and_update();
        send_applied_batch(&harness, 3, "while-hidden").await;
        // This render is the one that finds the surface visible again.
        harness
            .dispatched
            .try_recv()
            .expect("output scheduled a render")();
        let frame = slot.consume().expect("rendered frame");
        assert!(
            frame_contains(&frame, "while-hidden"),
            "the first visible frame must show current output"
        );
        let presented = (*presentations.borrow_and_update()).expect("the frame presented");
        assert_eq!(
            presented.generation, frame.generation,
            "the presented frame is the current one"
        );
        assert!(!slot.render_suspended());
    }

    #[test]
    fn vt_consumed_debug_payload_is_built_only_when_enabled() {
        assert!(
            vt_consumed_debug_entry(false, "s", Some(3u64)).is_none(),
            "without the debug opt-in the per-batch payload must not be built"
        );
        let entry =
            vt_consumed_debug_entry(true, "s", Some(3u64)).expect("enabled builds the payload");
        assert_eq!(entry["event"], "terminal.render.vt_consumed");
        assert_eq!(entry["details"]["consumedSequence"], 3);
    }

    #[tokio::test]
    async fn send_input_does_not_wait_for_a_blocked_main_thread() {
        let harness = DirectRenderHarness::new(vec![]);
        // Blocked main thread: queue the dispatch (never drained by this test) without
        // requiring an off-thread origin, so the receipt rendezvous can never complete.
        harness
            .window
            .state::<RenderDispatch>()
            .require_deferred
            .store(false, Ordering::SeqCst);
        let session_id = &harness.request.session_id;
        let input = NativeTerminalInput::Text {
            text: "x".to_string(),
        };
        let start = std::time::Instant::now();
        let result = crate::ipc::native_terminal::send_native_terminal_input_with_writer(
            harness._app.handle(),
            &harness.state,
            session_id,
            &input,
            |_bytes| async { Ok(()) },
        )
        .await;
        let elapsed = start.elapsed();

        // The keystroke is complete once the write lands. The receipt only positions the IME
        // candidate window and is delivered out of band, so a busy main thread must not hold
        // the keystroke: that wait is what queued typing behind the rendezvous.
        result.expect("a written keystroke must succeed while the main thread is blocked");
        assert!(
            elapsed < crate::ipc::native_terminal::NATIVE_TERMINAL_RECEIPT_TIMEOUT,
            "send_input waited for the blocked main thread: {elapsed:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_pane_hidden_past_the_delay_releases_render_caches_and_keeps_its_history() {
        let state = NativeTerminalSurfaceHostState::default();
        let session_id = "test-hidden-pane-release";
        let (_tx, messages) = tokio::sync::mpsc::channel(10);
        let attachment = DaemonAttachment {
            session_id: session_id.to_string(),
            epoch: 1,
            start_sequence: Some(1),
            end_sequence: Some(1),
            gap: None,
            history: bytes::Bytes::from(
                (0..200)
                    .map(|i| format!("hidden history line {i}\r\n"))
                    .collect::<String>()
                    .into_bytes(),
            ),
            history_segments: Vec::new(),
            pty_cols: Some(80),
            pty_rows: Some(24),
            remote_generation: None,
            vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
            messages,
            stream_task: tokio::spawn(std::future::pending()),
        };
        state
            .attach_daemon_attachment::<tauri::Wry>(session_id, attachment, None)
            .expect("attach session");

        let selection = {
            let handle = state.test_session(session_id);
            let mut session = handle.lock();
            session.terminal.render_snapshot().expect("render snapshot");
            session.terminal.select_line_at(2).expect("select a line");
            let selection = session.terminal.selection_range().expect("selection range");
            assert!(selection.is_some());
            selection
        };
        let holds_caches = || {
            state
                .test_session(session_id)
                .lock()
                .terminal
                .holds_render_handles()
        };

        // A visible pane keeps its caches however long it sits idle.
        tokio::time::sleep(HIDDEN_PANE_RELEASE_DELAY * 2).await;
        assert!(
            holds_caches(),
            "an attached pane must keep its render caches"
        );

        state.detach_session(session_id);
        tokio::time::sleep(HIDDEN_PANE_RELEASE_DELAY - std::time::Duration::from_secs(1)).await;
        assert!(
            holds_caches(),
            "a briefly hidden pane keeps its caches for a quick switch back"
        );

        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        assert!(
            !holds_caches(),
            "a pane hidden past the delay releases its render caches"
        );

        let handle = state.test_session(session_id);
        let session = handle.lock();
        assert!(
            !session
                .terminal
                .search_grid("hidden history line 0", false)
                .expect("search grid")
                .is_empty(),
            "the earliest scrollback line must survive the release"
        );
        assert_eq!(
            session.terminal.selection_range().expect("selection range"),
            selection
        );
        let snapshot = session
            .terminal
            .render_snapshot()
            .expect("showing the pane renders again");
        assert!(snapshot.rows > 0);
        assert!(session.terminal.holds_render_handles());
        drop(session);

        state.teardown();
    }

    /// Attaches a session whose history fills many scrollback pages, as a hidden-pane fixture.
    fn attach_long_history(
        state: &NativeTerminalSurfaceHostState,
        session_id: &str,
    ) -> tokio::sync::mpsc::Sender<DaemonStreamMessage<'static>> {
        let (tx, messages) = tokio::sync::mpsc::channel(10);
        let attachment = DaemonAttachment {
            session_id: session_id.to_string(),
            epoch: 1,
            start_sequence: Some(1),
            end_sequence: Some(1),
            gap: None,
            history: bytes::Bytes::from(
                (0..20_000)
                    .map(|i| format!("compressible history line {i:06} {}\r\n", "x".repeat(40)))
                    .collect::<String>()
                    .into_bytes(),
            ),
            history_segments: Vec::new(),
            pty_cols: Some(80),
            pty_rows: Some(24),
            remote_generation: None,
            vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
            messages,
            stream_task: tokio::spawn(std::future::pending()),
        };
        state
            .attach_daemon_attachment::<tauri::Wry>(session_id, attachment, None)
            .expect("attach session");
        tx
    }

    /// Lets the pump run hidden-pane compression for up to `rounds` turns. Compression steps are
    /// paced on the real clock, so each turn advances it by one step interval; `output` sends a
    /// line per turn so the stream never goes quiet for the idle delay. Returns the compressed
    /// page count, or `None` where this platform cannot compress.
    async fn run_hidden_compression(
        state: &NativeTerminalSurfaceHostState,
        session_id: &str,
        output: Option<&tokio::sync::mpsc::Sender<DaemonStreamMessage<'static>>>,
        rounds: u64,
    ) -> Option<u64> {
        let compressed = || {
            let memory = state
                .test_session(session_id)
                .lock()
                .terminal
                .memory_usage()
                .expect("memory usage");
            memory
                .compression_supported
                .then_some(memory.primary_compressed_pages)
        };
        for round in 0..rounds {
            if let Some(tx) = output {
                tx.send(DaemonStreamMessage::Output {
                    session_id: session_id.to_string().into(),
                    sequence: 2 + round,
                    data: format!("busy hidden output {round}\r\n")
                        .into_bytes()
                        .into(),
                    metrics_read_unix_micros: None,
                })
                .await
                .expect("send output");
            }
            std::thread::sleep(crate::native_terminal::compression::COMPRESSION_STEP_INTERVAL);
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            match compressed() {
                None => return None,
                Some(pages) if pages > 0 && output.is_none() => return Some(pages),
                _ => {}
            }
        }
        compressed()
    }

    #[tokio::test(start_paused = true)]
    async fn a_released_hidden_pane_compresses_without_waiting_for_output_to_stop() {
        let state = NativeTerminalSurfaceHostState::default();
        let session_id = "test-hidden-pane-busy-compression";
        let tx = attach_long_history(&state, session_id);
        state.detach_session(session_id);
        tokio::time::sleep(HIDDEN_PANE_RELEASE_DELAY + std::time::Duration::from_secs(1)).await;
        assert!(!state
            .test_session(session_id)
            .lock()
            .terminal
            .holds_render_handles());

        // Output every half second never leaves the stream quiet for the 2 s idle delay, so only
        // the released state can compress this pane.
        if let Some(pages) = run_hidden_compression(&state, session_id, Some(&tx), 400).await {
            assert!(pages > 0, "a busy hidden pane must compress its scrollback");
        }
        assert!(!state
            .test_session(session_id)
            .lock()
            .terminal
            .search_grid("compressible history line 000000", false)
            .expect("search")
            .is_empty());
        state.teardown();
    }

    #[tokio::test(start_paused = true)]
    async fn the_hidden_pane_release_starts_compression_of_attach_only_history() {
        let state = NativeTerminalSurfaceHostState::default();
        let session_id = "test-hidden-pane-arm-now";
        let _tx = attach_long_history(&state, session_id);
        state.detach_session(session_id);
        // Attach history alone never arms the idle pass; nothing compresses before the release.
        tokio::time::sleep(HIDDEN_PANE_RELEASE_DELAY - std::time::Duration::from_secs(1)).await;
        let memory = state
            .test_session(session_id)
            .lock()
            .terminal
            .memory_usage()
            .expect("memory usage");
        assert_eq!(memory.primary_compressed_pages, 0);
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        if let Some(pages) = run_hidden_compression(&state, session_id, None, 150).await {
            assert!(pages > 0, "the release must start a compression pass");
        }
        state.teardown();
    }

    #[tokio::test]
    async fn gap_message_preserves_grid_scrollback_and_injects_notice() {
        let state = NativeTerminalSurfaceHostState::default();
        let session_id = "test-gap-preserves-content";
        let (tx, messages) = tokio::sync::mpsc::channel(10);
        let attachment = DaemonAttachment {
            session_id: session_id.to_string(),
            epoch: 1,
            start_sequence: Some(1),
            end_sequence: Some(1),
            gap: None,
            history: bytes::Bytes::from(
                (0..30)
                    .map(|i| format!("scrollback line {i}\r\n"))
                    .collect::<String>()
                    .into_bytes(),
            ),
            history_segments: Vec::new(),
            pty_cols: Some(80),
            pty_rows: Some(24),
            remote_generation: None,
            vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
            messages,
            stream_task: tokio::spawn(std::future::pending()),
        };

        state
            .attach_daemon_attachment::<tauri::Wry>(session_id, attachment, None)
            .expect("attach session");

        // Verify initial content and scrollback are present
        {
            let handle = state.test_session(session_id);
            let session = handle.lock();
            assert!(
                session.terminal.scrollback_rows().expect("scrollback rows") > 0,
                "terminal should have scrollback rows from initial 30 lines"
            );
            let matches = session
                .terminal
                .search_grid("scrollback line 0", false)
                .expect("search grid");
            assert!(
                !matches.is_empty(),
                "scrollback line 0 should be present before gap"
            );
        }

        // Deliver a gap message through the stream pump
        let mut updates = state
            .test_session(session_id)
            .lock()
            .update_sender
            .subscribe();
        tx.send(DaemonStreamMessage::Gap {
            session_id: session_id.into(),
            requested_after_sequence: 1,
            available_from_sequence: 100,
        })
        .await
        .expect("send gap message");

        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                updates
                    .changed()
                    .await
                    .expect("pump publishes gap processing");
                if state
                    .test_session(session_id)
                    .lock()
                    .last_sequence
                    .is_some_and(|seq| seq >= 99)
                {
                    break;
                }
            }
        })
        .await
        .expect("pump task should have processed the gap message");

        // Assert earlier content and scrollback are STILL present!
        {
            let handle = state.test_session(session_id);
            let session = handle.lock();
            assert!(
                session.terminal.scrollback_rows().expect("scrollback rows") > 0,
                "scrollback rows must survive the gap message"
            );
            let matches = session
                .terminal
                .search_grid("scrollback line 0", false)
                .expect("search grid for earlier content");
            assert!(
                !matches.is_empty(),
                "earlier content in scrollback must survive the gap message"
            );

            // Assert the in-band notice line was injected
            let notice_matches = session
                .terminal
                .search_grid("output stream gap", false)
                .expect("search grid for gap notice");
            assert!(
                !notice_matches.is_empty(),
                "in-band gap notice line must be present in the terminal"
            );
        }

        state.teardown();
    }

    #[tokio::test]
    async fn lagged_rebuild_preserves_scrollback_and_marks_the_resync() {
        let state = NativeTerminalSurfaceHostState::default();
        let session_id = "test-lagged-rebuild-preserves-content";
        let (tx, messages) = tokio::sync::mpsc::channel(10);
        let attachment = DaemonAttachment {
            session_id: session_id.to_string(),
            epoch: 1,
            start_sequence: Some(1),
            end_sequence: Some(1),
            gap: None,
            history: bytes::Bytes::from(
                (0..30)
                    .map(|i| format!("scrollback line {i}\r\n"))
                    .collect::<String>()
                    .into_bytes(),
            ),
            history_segments: Vec::new(),
            pty_cols: Some(80),
            pty_rows: Some(24),
            remote_generation: None,
            vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
            messages,
            stream_task: tokio::spawn(std::future::pending()),
        };

        state
            .attach_daemon_attachment::<tauri::Wry>(session_id, attachment, None)
            .expect("attach session");

        // Verify initial content and scrollback are present
        {
            let handle = state.test_session(session_id);
            let session = handle.lock();
            assert!(
                session.terminal.scrollback_rows().expect("scrollback rows") > 0,
                "terminal should have scrollback rows from initial 30 lines"
            );
            let matches = session
                .terminal
                .search_grid("scrollback line 0", false)
                .expect("search grid");
            assert!(
                !matches.is_empty(),
                "scrollback line 0 should be present before lagged recovery"
            );
        }

        // Scroll the viewport up so the user is NOT at the bottom
        let offset_before = {
            let handle = state.test_session(session_id);
            let mut session = handle.lock();
            session
                .terminal
                .scroll_viewport(crate::native_terminal::ScrollViewport::Top)
                .expect("scroll to top");
            let sb = session.terminal.scrollbar().expect("scrollbar");
            let max_offset = sb.total.saturating_sub(sb.len);
            assert!(max_offset > 0, "test setup must have scrollable range");
            assert_ne!(
                sb.offset, max_offset,
                "viewport must not be at bottom before lagged recovery"
            );
            sb.offset
        };

        // Deliver a Lagged recovery that classify_replay must rebuild (replay_is_delta: None)
        let mut updates = state
            .test_session(session_id)
            .lock()
            .update_sender
            .subscribe();
        tx.send(DaemonStreamMessage::Lagged {
            session_id: session_id.into(),
            requested_after_sequence: 1,
            available_from_sequence: 50,
            start_sequence: Some(50),
            end_sequence: Some(60),
            history: bytes::Bytes::from_static(b"replayed after overflow\r\n"),
            segments: Vec::new(),
            replay_is_delta: None,
        })
        .await
        .expect("send lagged recovery");

        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                updates
                    .changed()
                    .await
                    .expect("pump publishes lagged recovery");
                if state
                    .test_session(session_id)
                    .lock()
                    .last_sequence
                    .is_some_and(|seq| seq >= 60)
                {
                    break;
                }
            }
        })
        .await
        .expect("pump task should have processed the lagged message");

        // Assert scrollback survived, resync notice landed, replay content landed, and viewport did not jump
        {
            let handle = state.test_session(session_id);
            let session = handle.lock();
            assert!(
                session.terminal.scrollback_rows().expect("scrollback rows") > 0,
                "scrollback rows must survive the lagged rebuild"
            );
            let earlier_matches = session
                .terminal
                .search_grid("scrollback line 0", false)
                .expect("search grid for earlier content");
            assert!(
                !earlier_matches.is_empty(),
                "earlier content in scrollback must survive the lagged rebuild"
            );

            let notice_matches = session
                .terminal
                .search_grid("output stream resynced", false)
                .expect("search grid for resync notice");
            assert!(
                !notice_matches.is_empty(),
                "in-band resync notice line must be present in the terminal"
            );

            let replay_matches = session
                .terminal
                .search_grid("replayed after overflow", false)
                .expect("search grid for replay content");
            assert!(
                !replay_matches.is_empty(),
                "replayed content must be present in the terminal"
            );

            let offset_after = session.terminal.scrollbar().expect("scrollbar").offset;
            assert_eq!(
                offset_after, offset_before,
                "viewport scroll offset must not jump when user is scrolled up"
            );
        }

        state.teardown();
    }

    #[tokio::test]
    async fn lagged_rebuild_with_screen_clear_preserves_active_viewport_rows() {
        let state = NativeTerminalSurfaceHostState::default();
        let session_id = "test-lagged-clear-preserves-active";
        let (tx, messages) = tokio::sync::mpsc::channel(10);
        let attachment = DaemonAttachment {
            session_id: session_id.to_string(),
            epoch: 1,
            start_sequence: Some(1),
            end_sequence: Some(1),
            gap: None,
            history: bytes::Bytes::from(
                (0..30)
                    .map(|i| format!("pre-lag line {i:02}\r\n"))
                    .collect::<String>()
                    .into_bytes(),
            ),
            history_segments: Vec::new(),
            pty_cols: Some(80),
            pty_rows: Some(24),
            remote_generation: None,
            vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
            messages,
            stream_task: tokio::spawn(std::future::pending()),
        };
        state
            .attach_daemon_attachment::<tauri::Wry>(session_id, attachment, None)
            .expect("attach session");

        let mut updates = state
            .test_session(session_id)
            .lock()
            .update_sender
            .subscribe();
        tx.send(DaemonStreamMessage::Lagged {
            session_id: session_id.into(),
            requested_after_sequence: 1,
            available_from_sequence: 50,
            start_sequence: Some(50),
            end_sequence: Some(60),
            history: bytes::Bytes::from_static(b"\x1b[2J\x1b[1;1Hpost-lag-after-clear\r\n"),
            segments: Vec::new(),
            replay_is_delta: None,
        })
        .await
        .expect("send lagged clear recovery");

        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                updates
                    .changed()
                    .await
                    .expect("pump publishes lagged recovery");
                if state
                    .test_session(session_id)
                    .lock()
                    .last_sequence
                    .is_some_and(|seq| seq >= 60)
                {
                    break;
                }
            }
        })
        .await
        .expect("pump task should process lagged recovery");

        {
            let handle = state.test_session(session_id);
            let session = handle.lock();
            assert_eq!(
                session
                    .terminal
                    .search_grid("pre-lag line 00", true)
                    .unwrap()
                    .len(),
                1
            );
            assert_eq!(
                session
                    .terminal
                    .search_grid("pre-lag line 29", true)
                    .unwrap()
                    .len(),
                1,
                "active-viewport line must survive lagged clear replay"
            );
            assert_eq!(
                session
                    .terminal
                    .search_grid("output stream resynced", false)
                    .unwrap()
                    .len(),
                1
            );
            assert_eq!(
                session
                    .terminal
                    .search_grid("post-lag-after-clear", true)
                    .unwrap()
                    .len(),
                1
            );
        }

        state.teardown();
    }

    static HIBERNATION_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn default_state_for_hibernation_test() -> NativeTerminalSurfaceHostState {
        let _guard = HIBERNATION_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        NativeTerminalSurfaceHostState::default()
    }

    struct DropFlag(Arc<AtomicBool>);

    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    fn make_hibernation_attachment(
        session_id: &str,
        history: &str,
        remote_generation: Option<u64>,
    ) -> (
        tokio::sync::mpsc::Sender<DaemonStreamMessage<'static>>,
        Arc<AtomicBool>,
        DaemonAttachment,
    ) {
        let (tx, messages) = tokio::sync::mpsc::channel(16);
        let stream_dropped = Arc::new(AtomicBool::new(false));
        let drop_flag = DropFlag(Arc::clone(&stream_dropped));
        let stream_task = tokio::spawn(async move {
            let _flag = drop_flag;
            std::future::pending::<()>().await;
        });
        let attachment = DaemonAttachment {
            session_id: session_id.to_string(),
            epoch: 1,
            start_sequence: Some(1),
            end_sequence: Some(1),
            gap: None,
            history: bytes::Bytes::from(history.as_bytes().to_vec()),
            history_segments: Vec::new(),
            pty_cols: Some(80),
            pty_rows: Some(24),
            remote_generation,
            vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
            messages,
            stream_task,
        };
        (tx, stream_dropped, attachment)
    }

    fn make_injected_viewer_host(
        state: &NativeTerminalSurfaceHostState,
        session_id: &str,
    ) -> NativeTerminalSurfaceHost {
        let cell_metrics = font_manager::derived_cell_metrics();
        NativeTerminalSurfaceHost {
            frame_target: HostFrameTarget::Injected(InjectedFrameTarget {
                acquisitions: vec![SimulatedAcquisition::Frame].into(),
                cell_metrics,
                events: Arc::new(Mutex::new(Vec::new())),
                defer_direct: false,
                assert_host_locked: Box::new(|| {}),
            }),
            layout: state.session_layout(session_id),
            presentation_slot: state
                .session_snapshot_slot(session_id)
                .map(|slot| Arc::downgrade(&slot)),
            logical_bounds: Some(LogicalBounds {
                x: 0.0,
                y: 0.0,
                width: 640.0,
                height: 384.0,
                scale_factor: 1.0,
            }),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn tier2_hibernation_evicts_past_warm_cap_and_delay_and_drops_gui_vt_and_pump() {
        let state = default_state_for_hibernation_test();
        state.set_daemon_supports_session_bell_events(true);

        let hibernated_events = Arc::new(Mutex::new(Vec::<NativeTerminalHibernatedPayload>::new()));
        let hibernated_events_sink = Arc::clone(&hibernated_events);
        state.set_event_sink(Arc::new(move |event| {
            if let NativeTerminalEvent::Hibernated(payload) = event {
                hibernated_events_sink.lock().push(payload);
            }
        }));

        let mut _senders = Vec::new();
        let mut slot_weaks = Vec::new();
        let mut stream_dropped_flags = Vec::new();
        for idx in 0..8 {
            let session_id = format!("local-hib-{idx}");
            let (tx, dropped, attachment) = make_hibernation_attachment(
                &session_id,
                &format!("history line for {session_id}\r\n"),
                None,
            );
            state
                .attach_daemon_attachment::<tauri::Wry>(&session_id, attachment, None)
                .expect("attach local session");
            let slot_weak = Arc::downgrade(
                &state
                    .session_snapshot_slot(&session_id)
                    .expect("snapshot slot exists"),
            );
            slot_weaks.push((session_id.clone(), slot_weak));
            stream_dropped_flags.push((session_id, dropped));
            _senders.push(tx);
        }

        // Detach all 8 local sessions in order; warm cap is 6 so the 2 oldest (0, 1) hibernate LRU.
        for idx in 0..8 {
            state.detach_session(&format!("local-hib-{idx}"));
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        assert_eq!(state.hibernated_count(), 2);
        assert_eq!(
            state.hibernated_session_ids(),
            vec!["local-hib-0".to_string(), "local-hib-1".to_string()]
        );
        assert_eq!(state.registered_session_ids().len(), HIDDEN_PANE_WARM_CAP);
        assert!(state.is_hibernated("local-hib-0"));
        assert!(state.is_hibernated("local-hib-1"));
        assert!(!state.has_session("local-hib-0"));
        assert!(!state.has_session("local-hib-1"));
        for idx in 0..2 {
            assert!(
                slot_weaks[idx].1.upgrade().is_none(),
                "hibernated session {} must drop its SnapshotSlot and GUI NativeTerminal",
                slot_weaks[idx].0
            );
            assert!(
                stream_dropped_flags[idx].1.load(Ordering::SeqCst),
                "hibernated session {} must abort its GUI daemon stream task",
                stream_dropped_flags[idx].0
            );
        }
        for idx in 2..8 {
            assert!(
                !state.is_hibernated(&format!("local-hib-{idx}")),
                "warm session {idx} must stay resident before TTL"
            );
            assert!(slot_weaks[idx].1.upgrade().is_some());
        }
        let emitted_ids: HashSet<(String, String)> = hibernated_events
            .lock()
            .iter()
            .map(|p| (p.session_id.clone(), p.backend_session_id.clone()))
            .collect();
        assert!(emitted_ids.contains(&("local-hib-0".into(), "local-hib-0".into())));
        assert!(emitted_ids.contains(&("local-hib-1".into(), "local-hib-1".into())));

        // Advancing past HIDDEN_PANE_HIBERNATE_DELAY hibernates the remaining 6 warm hidden panes.
        tokio::time::sleep(HIDDEN_PANE_HIBERNATE_DELAY + std::time::Duration::from_secs(1)).await;
        assert_eq!(state.hibernated_count(), 8);
        assert!(state.registered_session_ids().is_empty());
        for (id, weak) in &slot_weaks {
            assert!(
                weak.upgrade().is_none(),
                "session {id} must drop its SnapshotSlot after Tier-2 TTL hibernation"
            );
        }
        for (id, dropped) in &stream_dropped_flags {
            assert!(
                dropped.load(Ordering::SeqCst),
                "session {id} must abort its stream task after Tier-2 TTL hibernation"
            );
        }

        // Cold-reattaching a hibernated session clears its record and restores scrollback.
        assert!(state.clear_hibernated_session("local-hib-0").is_some());
        let (_reattach_tx, _reattach_dropped, reattach) =
            make_hibernation_attachment("local-hib-0", "cold-reattach-restored-marker\r\n", None);
        state
            .attach_daemon_attachment::<tauri::Wry>("local-hib-0", reattach, None)
            .expect("cold reattach");
        assert!(!state.is_hibernated("local-hib-0"));
        assert_eq!(state.hibernated_count(), 7);
        assert!(state.is_replay_settled("local-hib-0"));
        assert!(!state
            .test_session("local-hib-0")
            .lock()
            .terminal
            .search_grid("cold-reattach-restored-marker", false)
            .expect("search grid")
            .is_empty());

        state.teardown();
    }

    #[tokio::test(start_paused = true)]
    async fn tier2_hibernation_leaves_daemon_session_untouched_and_alive() {
        let state = default_state_for_hibernation_test();
        state.set_daemon_supports_session_bell_events(true);

        let hub = Arc::new(crate::terminal::output_hub::TerminalOutputHub::default());
        let session_id = "daemon-survives-hibernation";
        let _keepalive_rx = hub.register_session(session_id);
        hub.publish(
            session_id,
            bytes::Bytes::from_static(b"before-hibernate-marker\r\n"),
        );

        let attach_from_hub = |hub: &Arc<crate::terminal::output_hub::TerminalOutputHub>| {
            let sub = hub
                .subscribe_with_sequence(session_id, None)
                .expect("daemon hub session must stay alive");
            let mut rx = sub.receiver;
            let (tx, messages) = tokio::sync::mpsc::channel(16);
            let sid = session_id.to_string();
            let stream_task = tokio::spawn(async move {
                while let Ok(chunk) = rx.recv().await {
                    if tx
                        .send(DaemonStreamMessage::Output {
                            session_id: sid.clone().into(),
                            sequence: chunk.sequence,
                            data: chunk.bytes,
                            metrics_read_unix_micros: chunk.metrics_read_unix_micros,
                        })
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            });
            DaemonAttachment {
                session_id: session_id.to_string(),
                epoch: 1,
                start_sequence: sub.snapshot.history_start_sequence,
                end_sequence: sub.snapshot.history_end_sequence,
                gap: sub.snapshot.gap,
                history: bytes::Bytes::from(sub.snapshot.history),
                history_segments: sub.snapshot.history_segments,
                pty_cols: Some(80),
                pty_rows: Some(24),
                remote_generation: None,
                vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
                messages,
                stream_task,
            }
        };

        state
            .attach_daemon_attachment::<tauri::Wry>(session_id, attach_from_hub(&hub), None)
            .expect("initial attach");
        state.detach_session(session_id);
        tokio::time::sleep(HIDDEN_PANE_HIBERNATE_DELAY + std::time::Duration::from_secs(1)).await;

        assert!(state.is_hibernated(session_id));
        assert!(!state.has_session(session_id));
        // The daemon session itself must remain live and continue accepting PTY output.
        assert!(hub.has_session(session_id));
        hub.publish(
            session_id,
            bytes::Bytes::from_static(b"during-hibernate-marker\r\n"),
        );

        // Cold-reattach transparently replays both pre- and during-hibernation lines.
        state
            .attach_daemon_attachment::<tauri::Wry>(session_id, attach_from_hub(&hub), None)
            .expect("cold reattach from live daemon hub");
        assert!(!state.is_hibernated(session_id));
        assert!(state.is_replay_settled(session_id));
        let handle = state.test_session(session_id);
        let session = handle.lock();
        assert!(!session
            .terminal
            .search_grid("before-hibernate-marker", false)
            .expect("search pre-hibernate")
            .is_empty());
        assert!(!session
            .terminal
            .search_grid("during-hibernate-marker", false)
            .expect("search during-hibernate")
            .is_empty());
        drop(session);

        state.teardown();
    }

    #[tokio::test(start_paused = true)]
    async fn tier2_hibernation_refuses_session_with_active_viewer_window_or_modal_lock() {
        let state = default_state_for_hibernation_test();
        state.set_daemon_supports_session_bell_events(true);

        // 1. Multi-window viewer_windows safety (IS-8).
        let multi = "multi-window-session";
        let (_tx_multi, _drop_multi, attach_multi) =
            make_hibernation_attachment(multi, "multi window content\r\n", None);
        state
            .attach_daemon_attachment::<tauri::Wry>(multi, attach_multi, None)
            .expect("attach multi-window session");
        {
            let host_main = make_injected_viewer_host(&state, multi);
            let host_ws = make_injected_viewer_host(&state, multi);
            let mut hosts = state.hosts.lock();
            insert_viewer_host(&mut hosts, multi, "main", host_main);
            insert_viewer_host(&mut hosts, multi, "ws-secondary", host_ws);
        }
        assert_eq!(state.viewer_windows(multi), vec!["main", "ws-secondary"]);

        assert!(state.detach_viewer_fenced(multi, None, "main"));
        assert_eq!(state.viewer_windows(multi), vec!["ws-secondary"]);
        tokio::time::sleep(HIDDEN_PANE_HIBERNATE_DELAY * 2).await;
        assert!(
            !state.is_hibernated(multi),
            "session with a live secondary viewer window must never hibernate"
        );
        assert_eq!(state.hibernated_count(), 0);
        assert!(state.has_session(multi));

        // Even if surface_attached were false while a viewer host still exists in `hosts`,
        // viewer_windows non-empty still blocks hibernation.
        {
            let handle = state.test_session(multi);
            let mut sess = handle.lock();
            sess.surface_attached = false;
            sess.hidden_seq = Some(state.next_hidden_seq());
            sess.hidden_since = Some(tokio::time::Instant::now());
            sess.detach_sender.send_replace(());
        }
        tokio::time::sleep(HIDDEN_PANE_HIBERNATE_DELAY + std::time::Duration::from_secs(1)).await;
        assert!(
            !state.is_hibernated(multi),
            "non-empty viewer_windows must block hibernation even if surface_attached is false"
        );

        // Detaching the final viewer allows hibernation after the delay.
        assert!(state.detach_viewer_fenced(multi, None, "ws-secondary"));
        assert!(state.viewer_windows(multi).is_empty());
        tokio::time::sleep(HIDDEN_PANE_HIBERNATE_DELAY + std::time::Duration::from_secs(1)).await;
        assert!(state.is_hibernated(multi));

        // 2. Active modal/search DOM overlay blocks hibernation until cleared.
        let modal_sid = "modal-locked-session";
        let (_tx_modal, _drop_modal, attach_modal) =
            make_hibernation_attachment(modal_sid, "modal content\r\n", None);
        state
            .attach_daemon_attachment::<tauri::Wry>(modal_sid, attach_modal, None)
            .expect("attach modal session");
        state.set_dom_overlay_owns_input(true);
        state.detach_session(modal_sid);
        tokio::time::sleep(HIDDEN_PANE_HIBERNATE_DELAY + std::time::Duration::from_secs(1)).await;
        assert!(!state.is_hibernated(modal_sid));
        state.set_dom_overlay_owns_input(false);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(state.is_hibernated(modal_sid));

        // 3. Per-session copy/search lock blocks hibernation until guard drops.
        let lock_sid = "copy-locked-session";
        let (_tx_lock, _drop_lock, attach_lock) =
            make_hibernation_attachment(lock_sid, "copy content\r\n", None);
        state
            .attach_daemon_attachment::<tauri::Wry>(lock_sid, attach_lock, None)
            .expect("attach copy-locked session");
        let lock_guard = state.acquire_hibernation_lock(lock_sid);
        assert!(state.has_hibernation_lock(lock_sid));
        state.detach_session(lock_sid);
        tokio::time::sleep(HIDDEN_PANE_HIBERNATE_DELAY + std::time::Duration::from_secs(1)).await;
        assert!(!state.is_hibernated(lock_sid));
        drop(lock_guard);
        assert!(!state.has_hibernation_lock(lock_sid));
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(state.is_hibernated(lock_sid));

        state.teardown();
    }

    #[tokio::test(start_paused = true)]
    async fn tier2_hibernation_exempts_remote_ssh_paired_sessions_and_n_minus_1_daemon() {
        // Part A: Default N-1 daemon (daemon_supports_session_bell_events == false) stays Tier-1.
        let n1_state = default_state_for_hibernation_test();
        assert!(!n1_state.daemon_supports_session_bell_events());
        let mut _n1_senders = Vec::new();
        for idx in 0..8 {
            let sid = format!("n1-local-{idx}");
            let (tx, _dropped, att) = make_hibernation_attachment(&sid, "n1 line\r\n", None);
            n1_state
                .attach_daemon_attachment::<tauri::Wry>(&sid, att, None)
                .expect("attach n1 local");
            n1_state.detach_session(&sid);
            _n1_senders.push(tx);
        }
        tokio::time::sleep(HIDDEN_PANE_HIBERNATE_DELAY * 2).await;
        assert_eq!(
            n1_state.hibernated_count(),
            0,
            "N-1 daemon without sessionBellEventsV1 must stay on Tier-1"
        );
        assert_eq!(n1_state.registered_session_ids().len(), 8);
        n1_state.teardown();

        // Part B: Remote, SSH, and paired sessions remain exempt even when bell capability is true.
        let state = default_state_for_hibernation_test();
        state.set_daemon_supports_session_bell_events(true);

        let (_tx1, _d1, att_remote) =
            make_hibernation_attachment("remote-gen-session", "remote\r\n", Some(1));
        let (_tx2, _d2, att_paired) =
            make_hibernation_attachment("daemon-session:paired-host-1", "paired\r\n", None);
        let (_tx3, _d3, att_ssh) = make_hibernation_attachment("ssh:prod-box-1", "ssh\r\n", None);
        let (tx4, _d4, att_late_remote) =
            make_hibernation_attachment("late-remote-session", "late\r\n", None);

        state
            .attach_daemon_attachment::<tauri::Wry>("remote-gen-session", att_remote, None)
            .expect("attach remote_generation session");
        state
            .attach_daemon_attachment::<tauri::Wry>(
                "daemon-session:paired-host-1",
                att_paired,
                None,
            )
            .expect("attach paired session");
        state
            .attach_daemon_attachment::<tauri::Wry>("ssh:prod-box-1", att_ssh, None)
            .expect("attach ssh session");
        state
            .attach_daemon_attachment::<tauri::Wry>("late-remote-session", att_late_remote, None)
            .expect("attach late-remote session");

        tx4.send(DaemonStreamMessage::RemoteStatus {
            session_id: "late-remote-session".into(),
            state: crate::terminal::remote::RemoteConnectionState::Connected,
            generation: 4,
            failure: None,
            replay_gap: None,
            descriptor: None,
        })
        .await
        .expect("send remote status");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        for sid in [
            "remote-gen-session",
            "daemon-session:paired-host-1",
            "ssh:prod-box-1",
            "late-remote-session",
        ] {
            state.detach_session(sid);
        }
        tokio::time::sleep(HIDDEN_PANE_HIBERNATE_DELAY * 2).await;

        assert_eq!(
            state.hibernated_count(),
            0,
            "SSH, paired, and remote sessions must never hibernate"
        );
        for sid in [
            "remote-gen-session",
            "daemon-session:paired-host-1",
            "ssh:prod-box-1",
            "late-remote-session",
        ] {
            assert!(
                state.has_session(sid),
                "exempt session {sid} must stay live"
            );
        }
        state.teardown();
    }

    #[tokio::test(start_paused = true)]
    async fn replay_settlement_barrier_tracks_both_local_sync_and_remote_absorb_paths() {
        let state = default_state_for_hibernation_test();
        state.set_daemon_supports_session_bell_events(true);

        // 1. Local sync-history path (!absorbs_replay_burst): settles immediately once
        // feed_attachment_history completes.
        let local_id = "barrier-local-session";
        assert!(!state.is_replay_settled(local_id));
        let mut local_waiter =
            Box::pin(state.wait_replay_settled(local_id, std::time::Duration::from_secs(5)));
        let noop_waker = std::task::Waker::noop();
        let mut cx = std::task::Context::from_waker(noop_waker);
        assert!(std::future::Future::poll(local_waiter.as_mut(), &mut cx).is_pending());

        let (_tx_local, _d_local, att_local) =
            make_hibernation_attachment(local_id, "local sync history\r\n", None);
        state
            .attach_daemon_attachment::<tauri::Wry>(local_id, att_local, None)
            .expect("attach local session");
        assert!(
            state.is_replay_settled(local_id),
            "local sync-history attach must signal replay-settlement barrier immediately"
        );
        assert!(local_waiter.await);

        // Hibernating clears the replay barrier until cold-reattach completes.
        state.detach_session(local_id);
        tokio::time::sleep(HIDDEN_PANE_HIBERNATE_DELAY + std::time::Duration::from_secs(1)).await;
        assert!(state.is_hibernated(local_id));
        assert!(
            !state.is_replay_settled(local_id),
            "hibernated session must reset replay-settlement barrier"
        );

        let (_tx_re, _d_re, att_re) =
            make_hibernation_attachment(local_id, "cold reattach history\r\n", None);
        state
            .attach_daemon_attachment::<tauri::Wry>(local_id, att_re, None)
            .expect("cold reattach local session");
        assert!(!state.is_hibernated(local_id));
        assert!(state.is_replay_settled(local_id));

        // 2. Remote absorb path (absorbs_replay_burst == true): stays unsettled while streamed
        // replay chunks arrive, then settles once REPLAY_ABSORB_IDLE elapses.
        let remote_id = "barrier-remote-session";
        let (tx_remote, _d_remote, att_remote) =
            make_hibernation_attachment(remote_id, "", Some(1));
        state
            .attach_daemon_attachment::<tauri::Wry>(remote_id, att_remote, None)
            .expect("attach remote session");
        assert!(
            !state.is_replay_settled(remote_id),
            "remote session must stay unsettled while replay_absorb is active"
        );
        let mut remote_waiter =
            Box::pin(state.wait_replay_settled(remote_id, std::time::Duration::from_secs(5)));
        assert!(std::future::Future::poll(remote_waiter.as_mut(), &mut cx).is_pending());

        for seq in 2..=4 {
            tx_remote
                .send(DaemonStreamMessage::Output {
                    session_id: remote_id.into(),
                    sequence: seq,
                    data: bytes::Bytes::from(format!("remote replay chunk {seq}\r\n")),
                    metrics_read_unix_micros: None,
                })
                .await
                .expect("send remote replay chunk");
            tokio::time::sleep(std::time::Duration::from_millis(40)).await;
            assert!(
                !state.is_replay_settled(remote_id),
                "barrier must not unblock mid-burst before REPLAY_ABSORB_IDLE"
            );
        }

        tokio::time::sleep(REPLAY_ABSORB_IDLE + std::time::Duration::from_millis(50)).await;
        assert!(
            state.is_replay_settled(remote_id),
            "remote replay barrier must settle once replay_absorb finishes"
        );
        assert!(remote_waiter.await);

        state.teardown();
    }

    #[tokio::test(start_paused = true)]
    async fn tier2_hibernation_disabled_when_env_delay_is_zero() {
        assert_eq!(hidden_pane_hibernate_delay_from(Some("0")), None);
        assert_eq!(hidden_pane_hibernate_delay_from(Some(" 0 ")), None);
        assert_eq!(
            hidden_pane_hibernate_delay_from(Some("45")),
            Some(std::time::Duration::from_secs(45))
        );
        assert_eq!(
            hidden_pane_hibernate_delay_from(Some("not-a-number")),
            Some(HIDDEN_PANE_HIBERNATE_DELAY)
        );
        assert_eq!(
            hidden_pane_hibernate_delay_from(None),
            Some(HIDDEN_PANE_HIBERNATE_DELAY)
        );
        assert_eq!(hidden_pane_warm_cap_from(Some("3")), 3);
        assert_eq!(hidden_pane_warm_cap_from(None), HIDDEN_PANE_WARM_CAP);

        let state = {
            let _guard = HIBERNATION_ENV_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let prev = std::env::var_os(ENV_HIDDEN_HIBERNATE_DELAY_SECS);
            std::env::set_var(ENV_HIDDEN_HIBERNATE_DELAY_SECS, "0");
            let state = NativeTerminalSurfaceHostState::default();
            match prev {
                Some(val) => std::env::set_var(ENV_HIDDEN_HIBERNATE_DELAY_SECS, val),
                None => std::env::remove_var(ENV_HIDDEN_HIBERNATE_DELAY_SECS),
            }
            state
        };

        assert!(state.hidden_hibernate_delay().is_none());
        state.set_daemon_supports_session_bell_events(true);

        let mut _senders = Vec::new();
        for idx in 0..8 {
            let sid = format!("zero-delay-{idx}");
            let (tx, _dropped, att) = make_hibernation_attachment(&sid, "zero delay\r\n", None);
            state
                .attach_daemon_attachment::<tauri::Wry>(&sid, att, None)
                .expect("attach session with hibernation disabled");
            state.detach_session(&sid);
            _senders.push(tx);
        }

        tokio::time::sleep(HIDDEN_PANE_HIBERNATE_DELAY * 3).await;
        assert_eq!(
            state.hibernated_count(),
            0,
            "FERRYX_HIDDEN_HIBERNATE_DELAY_SECS=0 must disable both TTL and warm-cap hibernation"
        );
        assert_eq!(state.registered_session_ids().len(), 8);
        state.teardown();
    }
}

#[cfg(test)]
mod liveness_tests {
    use super::*;
    use crate::ipc::debug::{classify_pane_liveness, PaneLivenessVerdict};

    // Task 3 (local-split-qa): the private barrier channel drives the REAL
    // presentation coordinator producer without any window.
    #[cfg(feature = "local-split-qa")]
    mod qa_barrier_presentation_tests {
        use super::*;
        use crate::ipc::qa_barrier::{
            active_channel, deactivate, install, QaBarrierChannel, PRESENTATION_BARRIER,
            PRODUCER_ID,
        };
        use serde_json::Value;

        const RUN_ID: &str = "qa-run-presentation";
        const OPERATION_ID: &str = "qa-op-presentation";

        /// The private channel is installed PROCESS-WIDE (`install`/
        /// `active_channel`), so the tests that drive it run one at a time: a
        /// parallel install would replace the channel another test's producer is
        /// writing to, and the receipt would land in the wrong directory.
        static GLOBAL_CHANNEL_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

        struct ChannelGuard;
        impl Drop for ChannelGuard {
            fn drop(&mut self) {
                deactivate();
            }
        }

        #[tokio::test(start_paused = true)]
        async fn real_coordinator_frame_holds_and_recovers_through_private_barrier() {
            let root = tempfile::tempdir().unwrap();
            let dir = root.path().join("barriers");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join(format!("{PRESENTATION_BARRIER}.arm.json")),
                serde_json::to_string(&serde_json::json!({
                    "name": PRESENTATION_BARRIER,
                    "runId": RUN_ID,
                    "operationId": OPERATION_ID,
                    "deadlineMs": 5_000,
                }))
                .unwrap(),
            )
            .unwrap();
            let _serial = GLOBAL_CHANNEL_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            install(QaBarrierChannel::new(dir.clone(), RUN_ID.to_string()));
            let channel = active_channel().expect("channel installed");
            let _guard = ChannelGuard;
            let (acked, rejected) = channel.scan_and_ack_arms();
            assert_eq!(acked, vec![PRESENTATION_BARRIER.to_string()]);
            assert!(rejected.is_empty());

            // Prearm exact event subscribers BEFORE driving the presentation hold
            let mut held_rx = channel.subscribe_held();
            let mut receipt_rx = channel.subscribe_receipts();

            let state = NativeTerminalSurfaceHostState::default();
            let session_id = "session-qa-presentation";
            let coordinator = state
                .attach_test_session_for_liveness(session_id, 1, Some(42))
                .expect("attach test session");

            let hold_fut = state.hold_presentation_barrier_qa(&coordinator, session_id, &channel);
            tokio::pin!(hold_fut);

            // Await prearmed exact held event
            let held_event = tokio::select! {
                event = QaBarrierChannel::await_held_event(&mut held_rx, PRESENTATION_BARRIER) => event,
                _ = &mut hold_fut => panic!("presentation hold settled before held event"),
            };
            let held = held_event.payload;
            assert_eq!(held["runId"], serde_json::json!(RUN_ID));
            assert_eq!(held["operationId"], serde_json::json!(OPERATION_ID));
            assert_eq!(held["producer"], serde_json::json!(PRODUCER_ID));
            assert!(held["producerPid"].as_u64().is_some());
            assert_eq!(held["sessionId"], serde_json::json!(session_id));
            assert_eq!(
                held["classifierVerdict"],
                serde_json::json!("BlockedInPresentation")
            );
            assert_eq!(
                held["presentationEvidence"],
                serde_json::json!("coordinator-pending")
            );
            assert_eq!(
                held["coordinatorEvidence"],
                serde_json::json!("coordinator-pending")
            );
            assert!(dir
                .join(format!("{PRESENTATION_BARRIER}.held.json"))
                .exists());

            // Presentation emits its first receipt only after settlement.
            assert!(
                coordinator.is_render_pending(),
                "held frame must remain pending"
            );

            std::fs::write(
                dir.join(format!("{PRESENTATION_BARRIER}.release.json")),
                serde_json::to_string(&serde_json::json!({
                    "name": PRESENTATION_BARRIER,
                    "runId": RUN_ID,
                    "operationId": OPERATION_ID,
                    "releasedAt": "2026-10-03T00:00:01.000Z",
                }))
                .unwrap(),
            )
            .unwrap();
            let (outcome, settled) = tokio::join!(
                &mut hold_fut,
                QaBarrierChannel::await_receipt_event(&mut receipt_rx, PRESENTATION_BARRIER, 1)
            );
            assert_eq!(
                outcome.map(crate::ipc::qa_barrier::ReleaseOutcome::as_str),
                Some("released")
            );
            assert!(
                !coordinator.is_render_pending(),
                "the SAME owned frame must be consumed after release"
            );

            assert_eq!(settled["runId"], serde_json::json!(RUN_ID));
            assert_eq!(settled["operationId"], serde_json::json!(OPERATION_ID));
            assert_eq!(
                settled["stageProgress"]["frameConsumed"],
                serde_json::json!(true)
            );
            assert_eq!(
                settled["stageProgress"]["renderPendingAfter"],
                serde_json::json!(false)
            );
            let verdict = settled["classifierVerdict"].as_str().unwrap();
            match verdict {
                "Idle" => assert_eq!(settled["evidenceMissing"], serde_json::json!(false)),
                "Unknown" => assert_eq!(settled["evidenceMissing"], serde_json::json!(true)),
                other => panic!("unexpected recovery verdict {other}"),
            }
            assert_eq!(
                settled["presentationEvidence"],
                serde_json::json!("coordinator-consumed")
            );
            assert_eq!(
                settled["coordinatorEvidence"],
                serde_json::json!("coordinator-consumed")
            );

            state.teardown();
        }

        #[tokio::test(start_paused = true)]
        async fn presentation_hold_deadline_cancels_pending_frame_bounded() {
            let root = tempfile::tempdir().unwrap();
            let dir = root.path().join("barriers");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join(format!("{PRESENTATION_BARRIER}.arm.json")),
                serde_json::to_string(&serde_json::json!({
                    "name": PRESENTATION_BARRIER,
                    "runId": RUN_ID,
                    "operationId": OPERATION_ID,
                    "deadlineMs": 1_000,
                }))
                .unwrap(),
            )
            .unwrap();
            let _serial = GLOBAL_CHANNEL_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            install(QaBarrierChannel::new(dir.clone(), RUN_ID.to_string()));
            let channel = active_channel().expect("channel installed");
            let _guard = ChannelGuard;
            channel.scan_and_ack_arms();

            let state = NativeTerminalSurfaceHostState::default();
            let session_id = "session-qa-presentation-cancel";
            let coordinator = state
                .attach_test_session_for_liveness(session_id, 1, Some(42))
                .expect("attach test session");

            let started = tokio::time::Instant::now();
            let outcome = state
                .hold_presentation_barrier_qa(&coordinator, session_id, &channel)
                .await;
            assert_eq!(
                outcome.map(crate::ipc::qa_barrier::ReleaseOutcome::as_str),
                Some("deadline-exceeded")
            );
            assert!(
                started.elapsed() >= std::time::Duration::from_millis(1_000),
                "deadline must bound the hold"
            );
            assert!(
                !coordinator.is_render_pending(),
                "cancellation must cancel the pending frame, not park the coordinator"
            );
            state.teardown();
        }

        // The `trigger-stale-binding` consumer: the runner's command drives a REAL
        // stale attempt against the live binding, the product's own registration
        // fence rejects it, and a legitimate reattach of the same backend then
        // settles. Both receipts come from the production fences.
        #[tokio::test]
        async fn stale_binding_command_drives_the_real_fence_and_the_reattach() {
            let _serial = GLOBAL_CHANNEL_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let root = tempfile::tempdir().unwrap();
            let dir = root.path().join("barriers");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join(format!("{STALE_RECEIPT_REJECTED_BARRIER}.arm.json")),
                serde_json::to_string(&serde_json::json!({
                    "name": STALE_RECEIPT_REJECTED_BARRIER,
                    "runId": RUN_ID,
                    "operationId": OPERATION_ID,
                    "deadlineMs": 5_000,
                }))
                .unwrap(),
            )
            .unwrap();
            install(QaBarrierChannel::new(dir.clone(), RUN_ID.to_string()));
            let channel = active_channel().expect("channel installed");
            let _guard = ChannelGuard;
            let (acked, rejected) = channel.scan_and_ack_arms();
            assert_eq!(acked, vec![STALE_RECEIPT_REJECTED_BARRIER.to_string()]);
            assert!(rejected.is_empty());
            // Subscribers exist BEFORE the trigger: the waits below are event-driven.
            let mut stale_rx = channel.subscribe_receipts();
            let mut reattach_rx = channel.subscribe_receipts();

            // A session that really carries a live seven-field binding plus live
            // stream/pump tasks, i.e. exactly what the registration fence protects.
            let state = NativeTerminalSurfaceHostState::default();
            let active: crate::daemon::protocol::PaneAttachTuple =
                serde_json::from_value(serde_json::json!({
                    "backendSessionId": "backend-stale-1",
                    "incarnation": "incarnation-stale-1",
                    "daemonEpoch": "7",
                    "frontendSessionId": "frontend-1",
                    "paneIdentity": "pane-1",
                    "bindingKey": "binding-1",
                    "attemptGeneration": 3,
                }))
                .expect("valid seven-field tuple");
            state
                .attach_test_session_for_liveness(&active.backend_session_id, 7, Some(1))
                .expect("attach test session");
            let token = state
                .begin_replay_request_with_tuple(&active.backend_session_id, Some(active.clone()))
                .expect("live binding token");
            let (output, messages) = tokio::sync::mpsc::channel(1);
            let _keep_output = output;
            let attachment = crate::daemon::DaemonAttachment {
                session_id: active.backend_session_id.clone(),
                epoch: 7,
                start_sequence: Some(1),
                end_sequence: Some(1),
                gap: None,
                history: bytes::Bytes::new(),
                history_segments: Vec::new(),
                pty_cols: Some(80),
                pty_rows: Some(24),
                remote_generation: None,
                vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
                messages,
                stream_task: tokio::spawn(std::future::pending()),
            };
            state
                .attach_daemon_attachment_with_client_and_token::<tauri::test::MockRuntime>(
                    &active.backend_session_id,
                    attachment,
                    None,
                    None,
                    Some(token),
                )
                .expect("attach live stream");
            assert_eq!(
                state.session_attach_tuple(&active.backend_session_id),
                Some(active.clone())
            );

            std::fs::write(
                dir.join(format!("{TRIGGER_STALE_BINDING}.request.json")),
                serde_json::to_string(&serde_json::json!({
                    "name": TRIGGER_STALE_BINDING,
                    "runId": RUN_ID,
                    "operationId": OPERATION_ID,
                    "issuedAt": "2026-10-04T00:00:00.000Z",
                    "mutateField": "attemptGeneration",
                }))
                .unwrap(),
            )
            .unwrap();

            assert!(
                state.drive_stale_binding_command(&channel, None).await,
                "the correlated command must be serviced"
            );

            let rejected = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                QaBarrierChannel::await_receipt_event(
                    &mut stale_rx,
                    STALE_RECEIPT_REJECTED_BARRIER,
                    1,
                ),
            )
            .await
            .expect("the registration fence must settle the stale rejection");
            assert_eq!(rejected["rejected"], serde_json::json!(true));
            assert_eq!(
                rejected["mismatchedField"],
                serde_json::json!("attemptGeneration")
            );
            assert_eq!(rejected["attemptGeneration"], serde_json::json!(2));
            assert_eq!(
                rejected["activeAttachTuple"]["attemptGeneration"],
                serde_json::json!(3)
            );
            assert_eq!(
                rejected["backendSessionId"],
                serde_json::json!("backend-stale-1")
            );
            let reason = rejected["reason"].as_str().expect("non-empty reason");
            assert!(reason.contains("attemptGeneration"), "{reason}");

            let reattached = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                QaBarrierChannel::await_receipt_event(&mut reattach_rx, REATTACH_MARKER_BARRIER, 1),
            )
            .await
            .expect("the legitimate reattach must settle");
            assert_eq!(
                reattached["backendSessionId"],
                serde_json::json!("backend-stale-1")
            );
            assert_eq!(reattached["reattached"], serde_json::json!(true));
            assert_eq!(reattached["newPtyCreated"], serde_json::json!(false));

            // The stale attempt never installed itself: the live binding is intact.
            assert_eq!(
                state.session_attach_tuple(&active.backend_session_id),
                Some(active.clone())
            );
            assert_eq!(
                state.session_attempt_generation(&active.backend_session_id),
                Some(3)
            );

            state.teardown();
        }
    }
    #[test]
    fn pane_liveness_diagnostics_prearmed_held_presentation_barrier() {
        let state = NativeTerminalSurfaceHostState::default();
        let session_id = "test-live-presentation-session";

        let coordinator = state
            .attach_test_session_for_liveness(session_id, 1, Some(42))
            .expect("attach test session");

        // 1. Prearm presentation dependency: schedule a pending frame
        assert!(
            coordinator.schedule_render(),
            "schedule render must succeed"
        );
        assert!(
            coordinator.is_render_pending(),
            "coordinator frame must be pending"
        );

        // 2. Observe real surface-owner production state via session_liveness_observation
        let held_obs = state
            .session_liveness_observation(session_id)
            .expect("observation must exist");
        assert_eq!(held_obs.session_id.as_deref(), Some(session_id));
        assert_eq!(held_obs.vt_epoch.as_deref(), Some("1"));
        assert_eq!(held_obs.vt_consumed_sequence, Some(42));
        assert_eq!(held_obs.has_unpresented_frames, Some(true));

        // 3. Classify: must yield BlockedInPresentation while held
        assert_eq!(
            classify_pane_liveness(&held_obs),
            PaneLivenessVerdict::BlockedInPresentation
        );

        // 4. Release controllable presentation dependency: consume/finish the render
        let owner = coordinator.begin_owned_render().expect("begin render");
        coordinator.finish_owned_render(owner, false);
        assert!(!coordinator.is_render_pending(), "frame must be rendered");

        // 5. Observe released state via session_liveness_observation
        let released_obs = state
            .session_liveness_observation(session_id)
            .expect("observation must exist");
        assert_eq!(released_obs.has_unpresented_frames, Some(false));

        // 6. Complete negative confirmations to assert IDLE after release
        let mut idle_candidate = released_obs;
        idle_candidate.reader_paused = Some(false);
        idle_candidate.kernel_stopped = Some(false);
        idle_candidate.suspended = Some(false);
        assert_eq!(
            classify_pane_liveness(&idle_candidate),
            PaneLivenessVerdict::Idle
        );
    }
}

/// The private QA producers this module owns, exercised through the real
/// channel: every assertion reads a receipt the emitter really wrote, and every
/// event wait subscribes BEFORE the emission it expects.
#[cfg(all(test, feature = "local-split-qa"))]
mod qa_native_producer_tests {
    use super::*;
    use crate::ipc::qa_barrier::{QaBarrierChannel, PRODUCER_ID};
    use serde_json::Value;

    const RUN_ID: &str = "qa-run-native-producer";
    const OPERATION_ID: &str = "qa-op-native-producer";

    fn armed_channel(dir: &std::path::Path, barrier: &str) -> QaBarrierChannel {
        std::fs::write(
            dir.join(format!("{barrier}.arm.json")),
            serde_json::to_string(&serde_json::json!({
                "name": barrier,
                "runId": RUN_ID,
                "operationId": OPERATION_ID,
                "deadlineMs": 5_000,
            }))
            .unwrap(),
        )
        .unwrap();
        let channel = QaBarrierChannel::new(dir.to_path_buf(), RUN_ID.to_string());
        let (acked, rejected) = channel.scan_and_ack_arms();
        assert_eq!(acked, vec![barrier.to_string()]);
        assert!(rejected.is_empty());
        channel
    }

    fn receipt_lines(dir: &std::path::Path, name: &str) -> Vec<Value> {
        std::fs::read_to_string(dir.join(format!("{name}.receipt.jsonl")))
            .map(|text| {
                text.lines()
                    .filter(|line| !line.trim().is_empty())
                    .map(|line| serde_json::from_str(line).unwrap())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn full_tuple() -> crate::daemon::protocol::PaneAttachTuple {
        serde_json::from_value(serde_json::json!({
            "backendSessionId": "backend-native-1",
            "incarnation": "incarnation-native-1",
            "daemonEpoch": "7",
            "frontendSessionId": "frontend-1",
            "paneIdentity": "pane-1",
            "bindingKey": "binding-1",
            "attemptGeneration": 3,
        }))
        .expect("valid seven-field tuple")
    }

    fn render_receipt() -> NativeTerminalSurfaceReceipt {
        NativeTerminalSurfaceReceipt {
            presented: true,
            render_deferred: false,
            render_suspended: false,
            renderer_released: false,
            cols: 80,
            rows: 24,
            rebuilt_rows: 24,
            reused_rows: 0,
            cursor_col: 1,
            cursor_row: 2,
            cell_width_px: 9,
            cell_height_px: 18,
            effective_scale_factor: Some(2.0),
        }
    }

    fn grid_snapshot(rows: &[&str]) -> RenderSnapshot {
        let cols = 40u16;
        let mut grid = vec![vec![CellSnapshot::default(); cols as usize]; rows.len()];
        for (row, text) in rows.iter().enumerate() {
            for (col, character) in text.chars().enumerate() {
                if col >= cols as usize {
                    break;
                }
                grid[row][col].text = character.into();
            }
        }
        RenderSnapshot {
            images: Vec::new(),
            cols,
            rows: rows.len() as u16,
            cursor: crate::native_terminal::cursor::CursorSnapshot {
                x: 0,
                y: 0,
                visible: true,
                blinking: false,
                wide_tail: false,
                visual_style: crate::native_terminal::cursor::CursorVisualStyle::Block,
            },
            grid,
        }
    }

    // Producer 1: the `presentation` settlement carries the product's OWN
    // receipt, so every field `requireSevenTupleReceipt` reads is real.
    #[tokio::test]
    async fn presentation_settlement_carries_the_product_seven_field_tuple() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("barriers");
        std::fs::create_dir_all(&dir).unwrap();
        let channel = Arc::new(armed_channel(
            &dir,
            crate::ipc::qa_barrier::PRESENTATION_BARRIER,
        ));
        let mut receipts = channel.subscribe_receipts();

        let tuple = full_tuple();
        let product_receipt = crate::daemon::protocol::PanePresentationReceipt {
            attach_tuple: tuple.clone(),
            presented: true,
            presentation_time_unix_ms: Some(1_700_000_000_000),
        };
        emit_native_presentation_receipt_qa(
            &channel,
            &tuple.backend_session_id,
            4,
            7,
            &render_receipt(),
            &product_receipt,
        );

        let settled = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            QaBarrierChannel::await_receipt_event(
                &mut receipts,
                crate::ipc::qa_barrier::PRESENTATION_BARRIER,
                1,
            ),
        )
        .await
        .expect("the presentation settlement must be written");

        assert_eq!(settled["runId"], serde_json::json!(RUN_ID));
        assert_eq!(settled["operationId"], serde_json::json!(OPERATION_ID));
        assert_eq!(settled["producer"], serde_json::json!(PRODUCER_ID));
        assert_eq!(settled["presented"], serde_json::json!(true));
        for (field, expected) in [
            ("backendSessionId", serde_json::json!("backend-native-1")),
            ("incarnation", serde_json::json!("incarnation-native-1")),
            ("daemonEpoch", serde_json::json!("7")),
            ("frontendSessionId", serde_json::json!("frontend-1")),
            ("paneIdentity", serde_json::json!("pane-1")),
            ("bindingKey", serde_json::json!("binding-1")),
            ("attemptGeneration", serde_json::json!(3)),
        ] {
            assert_eq!(settled["attachTuple"][field], expected, "{field}");
        }
    }

    // Producer 2: the released branch settles the coordinator-consumed shape
    // from the coordinator's measured state.
    #[test]
    fn presentation_released_settlement_reports_released_stage_progress() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("barriers");
        std::fs::create_dir_all(&dir).unwrap();
        let channel = Arc::new(armed_channel(
            &dir,
            crate::ipc::qa_barrier::PRESENTATION_BARRIER,
        ));

        // A released frame really completed: the coordinator is idle again.
        let coordinator = RenderScheduleCoordinator::new();
        assert!(coordinator.schedule_render());
        let owner = coordinator.begin_owned_render().expect("owned render");
        coordinator.finish_owned_render(owner, false);
        assert!(!coordinator.is_render_pending());

        emit_presentation_released_settlement_qa(
            &channel,
            "backend-native-1",
            OPERATION_ID,
            &coordinator,
            true,
            None,
        );

        let lines = receipt_lines(&dir, crate::ipc::qa_barrier::PRESENTATION_BARRIER);
        assert_eq!(lines.len(), 1);
        let line = &lines[0];
        assert_eq!(
            line["stage"],
            serde_json::json!("presentation_frame_settled")
        );
        assert_eq!(
            line["stageProgress"]["releaseOutcome"],
            serde_json::json!("released")
        );
        assert_eq!(
            line["stageProgress"]["frameConsumed"],
            serde_json::json!(true)
        );
        assert_eq!(
            line["stageProgress"]["renderPendingAfter"],
            serde_json::json!(false)
        );
        assert_eq!(
            line["presentationEvidence"],
            serde_json::json!("coordinator-consumed")
        );
        assert_eq!(line["framePresented"], serde_json::json!(true));
        // The verdict is whatever the real classifier returns over the fields
        // this layer can attest; a positive recovery is never forced.
        let verdict = line["classifierVerdict"].as_str().expect("verdict");
        assert!(matches!(verdict, "Idle" | "Unknown"), "{verdict}");
        assert_eq!(
            line["evidenceMissing"],
            serde_json::json!(verdict == "Unknown")
        );
    }

    // Producer 2b: the settlement reports a POSITIVE recovery only from the daemon
    // facts it really observed; an unobserved fact keeps the honest non-pass.
    #[test]
    fn presentation_released_settlement_reports_positive_recovery_only_from_observed_daemon_facts()
    {
        use crate::ipc::qa_barrier::QaDaemonLiveness;

        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("barriers");
        std::fs::create_dir_all(&dir).unwrap();
        let channel = Arc::new(armed_channel(
            &dir,
            crate::ipc::qa_barrier::PRESENTATION_BARRIER,
        ));

        let coordinator = RenderScheduleCoordinator::new();
        assert!(coordinator.schedule_render());
        let owner = coordinator.begin_owned_render().expect("owned render");
        coordinator.finish_owned_render(owner, false);
        assert!(!coordinator.is_render_pending());

        // The daemon's own answer for a live, unpaused, running session.
        let observed = QaDaemonLiveness {
            observed: true,
            reader_paused: Some(false),
            kernel_stopped: Some(false),
            suspended: Some(false),
            daemon_epoch: Some("7".to_string()),
            failure: None,
        };
        emit_presentation_released_settlement_qa(
            &channel,
            "backend-native-1",
            OPERATION_ID,
            &coordinator,
            true,
            Some(&observed),
        );

        let lines = receipt_lines(&dir, crate::ipc::qa_barrier::PRESENTATION_BARRIER);
        assert_eq!(lines.len(), 1);
        let line = &lines[0];
        assert_eq!(line["classifierVerdict"], serde_json::json!("Idle"));
        assert_eq!(line["evidenceMissing"], serde_json::json!(false));
        assert_eq!(line["daemonFacts"]["observed"], serde_json::json!(true));
        assert_eq!(
            line["daemonFacts"]["readerPaused"],
            serde_json::json!(false)
        );
        assert_eq!(
            line["daemonFacts"]["kernelStopped"],
            serde_json::json!(false)
        );
        assert_eq!(line["snapshot"]["readerPaused"], serde_json::json!(false));
        assert_eq!(line["snapshot"]["kernelStopped"], serde_json::json!(false));
        assert_eq!(line["snapshot"]["suspended"], serde_json::json!(false));
        assert_eq!(
            line["snapshot"]["presentationReceiptReceived"],
            serde_json::json!(true)
        );

        // A daemon that did not report those facts cannot produce a pass: the same
        // settlement stays `Unknown` with the missing fields named.
        let unobserved = QaDaemonLiveness {
            observed: false,
            failure: Some("daemon describe unavailable".to_string()),
            ..Default::default()
        };
        emit_presentation_released_settlement_qa(
            &channel,
            "backend-native-1",
            OPERATION_ID,
            &coordinator,
            true,
            Some(&unobserved),
        );
        let lines = receipt_lines(&dir, crate::ipc::qa_barrier::PRESENTATION_BARRIER);
        assert_eq!(lines.len(), 2);
        let line = &lines[1];
        assert_eq!(line["classifierVerdict"], serde_json::json!("Unknown"));
        assert_eq!(line["evidenceMissing"], serde_json::json!(true));
        assert_eq!(line["daemonFacts"]["observed"], serde_json::json!(false));
        assert_eq!(
            line["daemonFacts"]["failure"],
            serde_json::json!("daemon describe unavailable")
        );
        let missing = line["evidenceMissingFields"].as_array().unwrap();
        for field in ["readerPaused", "kernelStopped", "suspended"] {
            assert!(
                missing.iter().any(|entry| entry == field),
                "{field} must be reported as missing"
            );
        }
    }

    // Only the identity fields the registration fence really compares can carry a
    // stale attempt; a generation of 0 has no strictly older value.
    #[test]
    fn stale_attempt_mutation_covers_exactly_the_fenced_fields() {
        let active: crate::daemon::protocol::PaneAttachTuple =
            serde_json::from_value(serde_json::json!({
                "backendSessionId": "backend-1",
                "incarnation": "incarnation-1",
                "daemonEpoch": "7",
                "frontendSessionId": "frontend-1",
                "paneIdentity": "pane-1",
                "bindingKey": "binding-1",
                "attemptGeneration": 3,
            }))
            .unwrap();
        for field in ["frontendSessionId", "paneIdentity", "bindingKey"] {
            let stale = mutate_attach_tuple_field(&active, field).expect("fenced field mutates");
            assert!(
                !pane_liveness_registration_matches(&active, &stale),
                "{field}"
            );
            assert_eq!(stale.backend_session_id, active.backend_session_id);
            assert_eq!(stale.attempt_generation, active.attempt_generation);
        }
        let stale = mutate_attach_tuple_field(&active, "attemptGeneration").unwrap();
        assert_eq!(stale.attempt_generation, 2);
        assert!(!pane_liveness_registration_matches(&active, &stale));
        // A field the fence does not compare is never mutated into a stale attempt
        // the fence could not reject.
        for field in ["incarnation", "backendSessionId", "daemonEpoch", "anything"] {
            assert!(
                mutate_attach_tuple_field(&active, field).is_none(),
                "{field}"
            );
        }
        let mut zero = active.clone();
        zero.attempt_generation = 0;
        assert!(mutate_attach_tuple_field(&zero, "attemptGeneration").is_none());
    }

    // Producer 5: the `frameSubmitted` half is the terminal layer's sidecar
    // contract, and every real submission is recorded with the coverage it
    // really has.
    #[test]
    fn frame_submission_sidecar_carries_the_correlation_and_real_coverage() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("barriers");
        std::fs::create_dir_all(&dir).unwrap();

        let record = qa_frame_submission_record(RUN_ID, OPERATION_ID, "backend-native-1", 42);
        let mut keys: Vec<&str> = record
            .as_object()
            .expect("object record")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec![
                "coveredSequence",
                "operationId",
                "producerComponent",
                "runId",
                "sessionId"
            ]
        );

        assert!(append_qa_frame_submission(&dir, &record));
        assert!(append_qa_frame_submission(&dir, &record));
        let text = std::fs::read_to_string(dir.join("frame-submitted.jsonl")).unwrap();
        let lines: Vec<Value> = text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 2, "one line per real frame submission");
        for line in &lines {
            assert_eq!(line["runId"], serde_json::json!(RUN_ID));
            assert_eq!(line["operationId"], serde_json::json!(OPERATION_ID));
            assert_eq!(line["sessionId"], serde_json::json!("backend-native-1"));
            assert_eq!(line["coveredSequence"], serde_json::json!(42));
        }
    }

    // The frame evidence is only as good as the coverage it reports, so a
    // published frame carries the sequence its session had really applied.
    #[test]
    fn published_frame_reports_the_sequence_it_covers() {
        let slot = SnapshotSlot::new();
        slot.set_attached(true);
        let layout = SurfaceCompositionLayout {
            cols: 80,
            rows: 24,
            physical_bounds: PhysicalBounds {
                x: 0,
                y: 0,
                width: 800,
                height: 480,
            },
        };
        let bounds = LogicalBounds {
            x: 0.0,
            y: 0.0,
            width: 800.0,
            height: 480.0,
            scale_factor: 1.0,
        };
        let input = SessionRenderInput {
            snapshot: Arc::new(grid_snapshot(&["$ echo"])),
            selection: None,
            scrollbar_overlay: None,
            attention_frame: false,
            synchronized_output: false,
        };
        let generation = slot.publish(layout, bounds, input, None, Some(42));
        let frame = slot.consume().expect("published frame");
        assert_eq!(frame.generation, generation);
        assert_eq!(frame.covered_sequence, Some(42));
    }

    // Producer 3: a delayed positive completion is fenced off with the field
    // that really diverged.
    #[tokio::test]
    async fn stale_completion_rejection_names_the_mismatched_identity_field() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("barriers");
        std::fs::create_dir_all(&dir).unwrap();
        let channel = Arc::new(armed_channel(&dir, STALE_RECEIPT_REJECTED_BARRIER));
        let mut receipts = channel.subscribe_receipts();

        let active = full_tuple();
        let mut stale = active.clone();
        stale.attempt_generation += 1;
        emit_stale_completion_rejected_qa(
            &channel,
            &stale.backend_session_id,
            Some(3),
            Some(&active),
            3,
            Some(&stale),
        );

        let settled = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            QaBarrierChannel::await_receipt_event(&mut receipts, STALE_RECEIPT_REJECTED_BARRIER, 1),
        )
        .await
        .expect("the stale rejection must be settled");

        assert_eq!(settled["rejected"], serde_json::json!(true));
        assert_eq!(
            settled["mismatchedField"],
            serde_json::json!("attemptGeneration")
        );
        assert_eq!(
            settled["backendSessionId"],
            serde_json::json!("backend-native-1")
        );
        assert_eq!(settled["attemptGeneration"], serde_json::json!(4));
        let reason = settled["reason"].as_str().expect("non-empty reason");
        assert!(reason.contains("attemptGeneration"), "{reason}");

        // A superseded frame generation reports the frame fence, not an
        // identity field.
        emit_stale_completion_rejected_qa(
            &channel,
            &active.backend_session_id,
            Some(9),
            Some(&active),
            3,
            Some(&active),
        );
        let settled = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            QaBarrierChannel::await_receipt_event(&mut receipts, STALE_RECEIPT_REJECTED_BARRIER, 2),
        )
        .await
        .expect("the superseded completion must be settled");
        assert_eq!(
            settled["mismatchedField"],
            serde_json::json!("frameGeneration")
        );
        let reason = settled["reason"].as_str().expect("non-empty reason");
        assert!(reason.contains("superseded"), "{reason}");
    }

    // Producer 4: the legitimate reattach reports the live binding and states
    // that this layer created no PTY for it.
    #[tokio::test]
    async fn reattach_marker_reports_the_live_binding_without_a_new_pty() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("barriers");
        std::fs::create_dir_all(&dir).unwrap();
        let channel = Arc::new(armed_channel(&dir, REATTACH_MARKER_BARRIER));
        let mut receipts = channel.subscribe_receipts();

        let tuple = full_tuple();
        emit_reattach_marker_qa(&channel, &tuple.backend_session_id, &tuple, true);

        let settled = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            QaBarrierChannel::await_receipt_event(&mut receipts, REATTACH_MARKER_BARRIER, 1),
        )
        .await
        .expect("the reattach marker must be settled");

        assert_eq!(
            settled["backendSessionId"],
            serde_json::json!("backend-native-1")
        );
        assert_eq!(settled["attemptGeneration"], serde_json::json!(3));
        assert_eq!(settled["reattached"], serde_json::json!(true));
        assert_eq!(settled["newPtyCreated"], serde_json::json!(false));
        assert_eq!(settled["boundsApplied"], serde_json::json!(true));
        assert_eq!(
            settled["attachTuple"]["bindingKey"],
            serde_json::json!("binding-1")
        );
    }

    // The rejection helpers name the field the fence really compared.
    #[test]
    fn identity_mismatch_helpers_name_the_field_that_really_diverged() {
        let active = full_tuple();

        let mut other_epoch = active.clone();
        other_epoch.daemon_epoch = "8".into();
        assert_eq!(
            qa_tuple_mismatch_field(Some(&other_epoch), Some(&active)),
            "daemonEpoch"
        );
        assert_eq!(qa_tuple_mismatch_field(None, Some(&active)), "attachTuple");
        assert_eq!(
            qa_tuple_mismatch_field(Some(&other_epoch), None),
            "attachTuple"
        );

        let mut other_pane = active.clone();
        other_pane.pane_identity = "pane-2".into();
        assert_eq!(
            qa_registration_mismatch_field(&active, &other_pane),
            "paneIdentity"
        );

        let mut newer_attempt = active.clone();
        newer_attempt.attempt_generation = active.attempt_generation + 1;
        assert_eq!(
            qa_registration_mismatch_field(&active, &newer_attempt),
            "attemptGeneration"
        );
    }
}
