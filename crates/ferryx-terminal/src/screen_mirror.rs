//! Daemon-side screen mirror: a headless VT fed with every published chunk.
//!
//! Full replay used to hand a fresh parser the raw ring, which starts at an arbitrary byte. TUIs
//! that redraw in place (cursor-up then rewrite) were replayed from the wrong origin: their frame
//! landed at the top of an empty grid with no scrollback above it. The mirror holds the screen the
//! ring produced, so a full attach can ship that screen instead of the bytes that built it.
//!
//! The mirror's scrollback is compressed once the session goes quiet, through the same
//! [`CompressionScheduler`] the desktop pump and the remote grid mirror use. The owner runs each
//! step while it holds the mirror's mutex, so steps are serialized with feeds and seeds.

use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use tokio::sync::Notify;

use crate::program_status::{ProgramStatusRecords, ProgramStatusSummary};
use crate::program_status_ingest::{
    apply_event, next_revision, ProgramStatusChange, ProgramStatusIngest,
};
use crate::rich_blocks::{RichBlock, RichBlockStore};
use ferryx_native_vt::bell::DesktopNotificationEvent;
use ferryx_native_vt::{
    CompressionScheduler, CompressionStep, NativeTerminal, NativeTerminalError, TerminalEngine,
};

/// Rows of history the mirror keeps above the screen. Bounds both memory and the size of the
/// reconstruction that a full attach and a handover carry. The reference-chat screen cache bounds
/// its reconstructions with the same row count (`RemoteTerminalMirror::for_screen_reads`).
pub const MIRROR_SCROLLBACK_LINES: usize = 2_000;
/// Decoded image bytes each screen of the mirror keeps between feeds.
pub(crate) const MIRROR_IMAGE_BYTES: usize = 512 * 1024;
/// The mirror never reports pixels; any non-zero cell size satisfies the parser.
const CELL_WIDTH_PX: u32 = 8;
const CELL_HEIGHT_PX: u32 = 16;
/// Largest seed a handover carries. Beyond this the successor rebuilds from retained bytes, so the
/// frame stays inside the handover payload limit next to the ring itself.
pub const MAX_HANDOVER_SEED_BYTES: usize = 1024 * 1024;

/// Visible text of the seam line `TerminalOutputHub::publish_gap` feeds into the mirror. Readers
/// that classify the screen drop it: it is Ferryx's marker, not program output.
pub const GAP_SEAM_TEXT: &str = "[Ferryx: output stream gap - some terminal output was missed]";

pub struct ScreenMirror {
    terminal: NativeTerminal,
    generation: u64,
    epoch: u64,
    grid_cache: Option<MirrorFrame>,
    title: MirrorTitle,
    /// Idle scrollback compression; output and resizes restart its delay.
    compression: CompressionScheduler,
    /// Signalled on activity and on drop, so a compression driver can wait without a timer
    /// until there is something to compress, and notice when the mirror is gone.
    activity: Arc<Notify>,
    /// OSC 7501 records, present only once [`Self::enable_program_status`] opted this mirror in.
    /// The parser's sink fills it during `feed`, under the mirror's own mutex.
    program_status: Option<Arc<parking_lot::Mutex<ProgramStatusRecords>>>,
    /// The summary last handed out by [`Self::take_program_status`], to report only changes.
    published_summary: Option<ProgramStatusSummary>,
    /// The revision of the newest program status update, 0 before any. Every record applied
    /// so far carries this revision or an older one.
    program_status_revision: u64,
    /// Whether live `feed` calls capture general VT query replies (DSR/CPR, DA, DECRQM, etc.)
    /// when no native terminal surface owns query replies for the session.
    vt_query_replies_enabled: bool,
    /// Bounded OSC 7502 rich blocks retained for this terminal session.
    rich_blocks: RichBlockStore,
    /// Suppresses OSC 7502 ingestion during replay/seed feeds.
    rich_blocks_muted: bool,
}

/// Terminal alerts (BEL + OSC 9/777 desktop notifications) drained from [`ScreenMirror`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalAlerts {
    pub bell_count: u64,
    pub notifications: Vec<DesktopNotificationEvent>,
}

impl TerminalAlerts {
    pub fn is_empty(&self) -> bool {
        self.bell_count == 0 && self.notifications.is_empty()
    }
}

/// Owned rows shared by grid readers. Unchanged rows retain their allocation between generations.
#[derive(Clone)]
pub struct MirrorFrame {
    pub generation: u64,
    pub epoch: u64,
    pub cols: u16,
    pub rows: u16,
    pub cursor: ferryx_native_vt::CursorSnapshot,
    pub lines: Vec<Arc<Vec<ferryx_native_vt::CellSnapshot>>>,
    /// Per row of `lines`: whether the terminal soft-wrapped it into the next row.
    pub wrapped: Vec<bool>,
    pub bracketed_paste: bool,
}

/// Longest search query a viewer may send, in characters.
pub const MAX_SEARCH_QUERY_CHARS: usize = 256;
/// Newest matches one search returns.
pub const MAX_SEARCH_MATCHES: usize = 200;
/// Characters of a matched row carried with a match, so a viewer can tell the row still holds it.
pub const MAX_SEARCH_ROW_CHARS: usize = 160;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MirrorSearchMatch {
    /// Screen row (scrollback first) the match starts on.
    pub row: u32,
    pub start_col: u16,
    pub end_col: u16,
    pub text: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MirrorSearch {
    /// Oldest first.
    pub matches: Vec<MirrorSearchMatch>,
    /// Older matches were dropped, or history reached the mirror's depth and older rows are gone.
    pub truncated: bool,
}

/// Longest title kept, in bytes: libghostty's own cap for OSC 0/2, so the title a reader sees
/// matches the one a pane's parser holds, and an unterminated title cannot grow without bound.
const MAX_TITLE_BYTES: usize = 1024;

/// Observe complete title commands independently of libghostty's title property: it can
/// publish an ST-terminated title on ESC, before the final backslash, and ignore empty titles.
#[derive(Default)]
struct MirrorTitle {
    value: String,
    /// Bumped by every completed title command, even one that repeats the current value: the
    /// title-changed signal readers compare against the revision they last saw.
    revision: u64,
    pending: Vec<u8>,
    state: TitleScan,
}

#[derive(Default)]
enum TitleScan {
    #[default]
    Ground,
    Escape,
    OscCommand,
    OscSeparator,
    Title,
    TitleEscape,
    String,
    StringEscape,
}

impl MirrorTitle {
    /// Scans `bytes` for title commands. Returns false when the chunk cannot have touched any
    /// title: it began outside a control string and holds no ESC, so neither this scanner nor
    /// libghostty's parser saw a title command start or finish in it.
    fn feed(&mut self, bytes: &[u8]) -> bool {
        let mut touched = !matches!(self.state, TitleScan::Ground);
        let mut index = 0;
        while index < bytes.len() {
            // Plain output never leaves Ground (CAN and SUB return to it), so the run up to
            // the next ESC needs no per-byte step.
            if matches!(self.state, TitleScan::Ground) {
                match memchr::memchr(0x1b, &bytes[index..]) {
                    Some(offset) => {
                        index += offset;
                        touched = true;
                    }
                    None => break,
                }
            }
            let byte = bytes[index];
            index += 1;
            self.state = match (&self.state, byte) {
                // CAN and SUB cancel an unfinished control string without publishing it.
                (_, 0x18 | 0x1a) => TitleScan::Ground,
                (TitleScan::Ground, 0x1b) => TitleScan::Escape,
                (TitleScan::Escape, b']') => TitleScan::OscCommand,
                (TitleScan::Escape, b'P' | b'X' | b'^' | b'_') => TitleScan::String,
                (TitleScan::Escape, 0x1b) => TitleScan::Escape,
                (TitleScan::Escape, _) => TitleScan::Ground,
                (TitleScan::OscCommand, b'0' | b'2') => TitleScan::OscSeparator,
                (TitleScan::OscSeparator, b';') => {
                    self.pending.clear();
                    TitleScan::Title
                }
                (TitleScan::Title, 0x07) | (TitleScan::TitleEscape, b'\\') => {
                    self.value = String::from_utf8_lossy(&self.pending).into_owned();
                    self.revision = self.revision.wrapping_add(1);
                    self.pending.clear();
                    TitleScan::Ground
                }
                (TitleScan::Title, 0x1b) => TitleScan::TitleEscape,
                (TitleScan::Title, _) => {
                    if self.pending.len() < MAX_TITLE_BYTES {
                        self.pending.push(byte);
                    }
                    TitleScan::Title
                }
                (TitleScan::TitleEscape | TitleScan::StringEscape, b']') => TitleScan::OscCommand,
                (TitleScan::TitleEscape | TitleScan::StringEscape, 0x1b) => TitleScan::Escape,
                (TitleScan::TitleEscape | TitleScan::StringEscape, _) => TitleScan::Ground,
                (TitleScan::OscCommand | TitleScan::OscSeparator | TitleScan::String, 0x07) => {
                    TitleScan::Ground
                }
                (TitleScan::OscCommand | TitleScan::OscSeparator | TitleScan::String, 0x1b) => {
                    TitleScan::StringEscape
                }
                (TitleScan::OscCommand | TitleScan::OscSeparator | TitleScan::String, _) => {
                    TitleScan::String
                }
                (TitleScan::Ground, _) => TitleScan::Ground,
            };
        }
        touched
    }
}

/// A mirror's screen in transferable form: the size it was taken at and the VT bytes that
/// rebuild it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenSeed {
    pub cols: u16,
    pub rows: u16,
    #[serde(serialize_with = "encode_bytes", deserialize_with = "decode_bytes")]
    pub bytes: Vec<u8>,
}

fn encode_bytes<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_str(&base64::display::Base64Display::new(bytes, &STANDARD))
}

fn decode_bytes<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
    let text = String::deserialize(deserializer)?;
    STANDARD.decode(text).map_err(serde::de::Error::custom)
}

/// The rows of a mirror's visible screen, copied out under its lock and not yet processed.
pub struct VisibleRows {
    pub title: String,
    cols: u16,
    rows: u16,
    alt_screen: bool,
    /// Up to [`seam_slack`] scrollback rows above the visible screen, then the visible rows.
    lines: Vec<String>,
}

/// Plain text of a mirror's visible screen: rows trimmed at the end, trailing blank rows and the
/// gap seam dropped, joined with `\n`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisibleScreen {
    pub title: String,
    pub text: String,
    pub cols: u16,
    pub rows: u16,
    pub alt_screen: bool,
}

impl VisibleRows {
    /// Turns the copied rows into text. Runs outside the mirror's lock.
    ///
    /// The text is the screen the program's own output produced: gap seams are removed and the
    /// last `rows` remaining rows kept, so the rows a seam scrolled off the top come back from
    /// the slack above. A seam starts with CRLF, so when the cursor was already at column 0 it
    /// leaves a blank row above the seam that the program never wrote; that row is dropped with
    /// the seam.
    pub fn into_screen(self) -> VisibleScreen {
        let seam: String = GAP_SEAM_TEXT.split_whitespace().collect();
        let mut lines: Vec<String> = Vec::with_capacity(self.lines.len());
        let mut index = 0;
        while index < self.lines.len() {
            if let Some(span) = gap_seam_rows(&self.lines[index..], &seam) {
                if lines.last().is_some_and(|line| line.is_empty()) {
                    lines.pop();
                }
                index += span;
                continue;
            }
            lines.push(self.lines[index].trim_end().to_string());
            index += 1;
        }
        let excess = lines.len().saturating_sub(usize::from(self.rows));
        lines.drain(..excess);
        while lines.last().is_some_and(|line| line.is_empty()) {
            lines.pop();
        }
        VisibleScreen {
            title: self.title,
            text: lines.join("\n"),
            cols: self.cols,
            rows: self.rows,
            alt_screen: self.alt_screen,
        }
    }
}

/// Scrollback rows copied above the visible screen: enough to restore what two gap seams, each
/// wrapped at `cols` and preceded by a blank row, scrolled off the top.
fn seam_slack(cols: u16) -> usize {
    2 * (GAP_SEAM_TEXT.len().div_ceil(usize::from(cols.max(1))) + 1)
}

/// How many rows at the head of `rows` hold one gap seam, which wraps on narrow screens.
/// Whitespace is ignored so a wrap that falls on a space still matches.
fn gap_seam_rows(rows: &[String], seam: &str) -> Option<usize> {
    // Most rows are not a seam: reject on the first word before building the joined text.
    let first = rows.first()?.split_whitespace().next()?;
    if !seam.starts_with(first) {
        return None;
    }
    let mut joined = String::new();
    for (index, row) in rows.iter().enumerate() {
        joined.extend(row.split_whitespace());
        if joined.is_empty() || !seam.starts_with(joined.as_str()) {
            return None;
        }
        if joined.len() == seam.len() {
            return Some(index + 1);
        }
    }
    None
}

impl ScreenMirror {
    pub fn new(cols: u16, rows: u16) -> Option<Self> {
        let mut terminal = match NativeTerminal::new(cols, rows) {
            Ok(terminal) => terminal,
            Err(error) => {
                tracing::warn!(%error, cols, rows, "screen mirror unavailable");
                return None;
            }
        };
        // Direct PTY writes stay suppressed; captured replies are returned out-of-band by
        // `take_program_status` only when explicitly enabled for live chunks.
        terminal.set_pty_writes_suppressed(true);
        if let Err(error) = terminal.resize(cols, rows, CELL_WIDTH_PX, CELL_HEIGHT_PX) {
            tracing::warn!(%error, cols, rows, "screen mirror initial cell metrics rejected");
            return None;
        }
        if let Err(error) = terminal.set_scrollback_limit_lines(Some(MIRROR_SCROLLBACK_LINES)) {
            tracing::warn!(%error, "screen mirror scrollback limit rejected");
            return None;
        }
        Some(Self {
            terminal,
            generation: 0,
            epoch: super::program_status_ingest::next_revision(),
            grid_cache: None,
            title: MirrorTitle::default(),
            compression: CompressionScheduler::default(),
            activity: Arc::new(Notify::new()),
            program_status: None,
            published_summary: None,
            program_status_revision: 0,
            vt_query_replies_enabled: false,
            rich_blocks: RichBlockStore::new(),
            rich_blocks_muted: false,
        })
    }

    /// Built from a seed. The seed is replayed before any opt-in, so it never produces program
    /// status reports or query replies.
    pub fn from_seed(seed: &ScreenSeed) -> Option<Self> {
        let mut mirror = Self::new(seed.cols, seed.rows)?;
        mirror.feed_replay(&seed.bytes);
        Some(mirror)
    }

    /// Makes this mirror the session's OSC 7501 consumer and support query replier. Only for
    /// sessions this daemon answers for. Every other PTY write stays suppressed. Returns false
    /// when the parser refused the callbacks.
    pub fn enable_program_status(&mut self) -> bool {
        if self.program_status.is_some() {
            return true;
        }
        let records = Arc::new(parking_lot::Mutex::new(ProgramStatusRecords::new()));
        let sink_records = Arc::clone(&records);
        if let Err(error) = self
            .terminal
            .enable_program_status(move |event| apply_event(&mut sink_records.lock(), event))
        {
            tracing::warn!(%error, "screen mirror program status unavailable");
            return false;
        }
        self.terminal.set_program_status_reply_capture(true);
        self.program_status = Some(records);
        true
    }

    /// Enables or disables capturing general VT query replies (such as DSR/CPR, DA, DECRQM)
    /// during live [`Self::feed`]. Replay calls ([`Self::feed_replay`]) always suppress capture.
    pub fn set_vt_query_reply_capture(&mut self, enabled: bool) {
        self.vt_query_replies_enabled = enabled;
        self.terminal.set_vt_query_reply_capture(enabled);
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        self.generation = self.generation.wrapping_add(1);
        if let Err(error) = self.terminal.feed(bytes) {
            tracing::warn!(%error, "screen mirror feed failed");
        }
        // Nothing the mirror hands out carries pixels; an image matters here only for the cells
        // it moved the cursor over, which stay.
        if let Err(error) = self.terminal.trim_images(MIRROR_IMAGE_BYTES) {
            tracing::warn!(%error, "screen mirror image trim failed");
        }
        // Reconstruction and visible rows must agree, even for empty titles or partial ST. A
        // chunk with no title command anywhere in it left both titles as they were.
        if self.title.feed(bytes) {
            if let Err(error) = self.terminal.set_title(&self.title.value) {
                tracing::warn!(%error, "screen mirror title update failed");
            }
        }
        if !self.rich_blocks_muted {
            self.rich_blocks.feed_bytes(bytes);
        }
        self.mark_activity();
    }

    /// Feeds bytes that already reached the program before (seed, retained history, a gap seam):
    /// no program status report is ingested, no query reply is kept, and BEL / OSC 9·777
    /// notifications are muted and discarded (Bug #4).
    pub fn feed_replay(&mut self, bytes: &[u8]) {
        self.epoch = super::program_status_ingest::next_revision();
        self.terminal.set_program_status_muted(true);
        self.terminal.set_bell_and_notify_muted(true);
        self.terminal.set_program_status_reply_capture(false);
        self.terminal.set_vt_query_reply_capture(false);
        self.rich_blocks_muted = true;
        self.feed(bytes);
        self.rich_blocks_muted = false;
        self.terminal.discard_bell_and_notifications();
        self.terminal.set_bell_and_notify_muted(false);
        self.terminal.set_program_status_muted(false);
        self.terminal
            .set_program_status_reply_capture(self.program_status.is_some());
        self.terminal
            .set_vt_query_reply_capture(self.vt_query_replies_enabled);
    }

    /// Snapshot of bounded OSC 7502 rich blocks retained by this mirror, oldest update first.
    pub fn rich_blocks(&self) -> Vec<RichBlock> {
        self.rich_blocks.blocks()
    }

    /// Monotonic revision bumped on every OSC 7502 rich block upsert or clear.
    pub fn rich_blocks_revision(&self) -> u64 {
        self.rich_blocks.revision()
    }

    /// Clears all retained OSC 7502 rich blocks for this mirror.
    pub fn clear_rich_blocks(&mut self) {
        self.rich_blocks.clear();
    }

    /// Drains BEL counts and OSC 9/777 desktop notifications captured since the last call.
    pub fn take_terminal_alerts(&mut self) -> TerminalAlerts {
        TerminalAlerts {
            bell_count: self.terminal.take_bell_count(),
            notifications: self.terminal.take_desktop_notifications(),
        }
    }

    /// Drains the query replies kept since the last call and reports the summary when it changed.
    pub fn take_program_status(&mut self) -> ProgramStatusIngest {
        let replies = self.terminal.take_program_status_replies();
        match self.update_program_status_stamped(|_| {}) {
            Some((changed, transient, change)) => ProgramStatusIngest {
                replies,
                transient_applied: transient.then_some(change.revision),
                summary: changed.then_some(change),
            },
            None => ProgramStatusIngest {
                replies,
                ..ProgramStatusIngest::default()
            },
        }
    }

    /// The user saw the session: drops `done`/`error` records. `None` when not opted in, else
    /// whether the summary changed and the summary afterwards.
    pub fn acknowledge_program_status(&mut self) -> Option<(bool, ProgramStatusChange)> {
        self.update_program_status(ProgramStatusRecords::acknowledge)
    }

    /// The foreground program exited, as proven by evidence gathered while `through` was the
    /// session's newest published revision: drops the `working`/`blocked`/`idle` records applied
    /// by then, under this mirror's lock, and keeps any applied later. `None` when not opted in,
    /// else whether the summary changed and the summary afterwards.
    pub fn program_status_exited(&mut self, through: u64) -> Option<(bool, ProgramStatusChange)> {
        self.update_program_status(|records| records.program_exited(through))
    }

    /// The revision of the newest program status update, 0 before any: evidence gathered after
    /// reading it covers every record applied by then.
    pub fn program_status_revision(&self) -> u64 {
        self.program_status_revision
    }

    /// Applies `update` and returns whether the summary changed, with the summary afterwards
    /// under a revision taken here, while the caller holds this mirror's lock. A publisher
    /// drops a change only when it already applied a newer one, so unchanged summaries need no
    /// re-publication. Records applied since the last update are stamped with that revision.
    fn update_program_status(
        &mut self,
        update: impl FnOnce(&mut ProgramStatusRecords),
    ) -> Option<(bool, ProgramStatusChange)> {
        self.update_program_status_stamped(update)
            .map(|(changed, _, change)| (changed, change))
    }

    /// [`Self::update_program_status`], also returning whether a transient record was stamped.
    fn update_program_status_stamped(
        &mut self,
        update: impl FnOnce(&mut ProgramStatusRecords),
    ) -> Option<(bool, bool, ProgramStatusChange)> {
        let revision = next_revision();
        let (transient, summary) = {
            let mut records = self.program_status.as_ref()?.lock();
            update(&mut records);
            let transient = records.stamp(revision);
            (transient, records.summary())
        };
        self.program_status_revision = revision;
        let changed = summary != self.published_summary;
        self.published_summary = summary.clone();
        Some((
            changed,
            transient,
            ProgramStatusChange { revision, summary },
        ))
    }

    pub fn resize(&mut self, cols: u16, rows: u16) {
        self.epoch = super::program_status_ingest::next_revision();
        self.generation = self.generation.wrapping_add(1);
        if let Err(error) = self
            .terminal
            .resize(cols, rows, CELL_WIDTH_PX, CELL_HEIGHT_PX)
        {
            tracing::warn!(%error, cols, rows, "screen mirror resize failed");
        }
        self.mark_activity();
    }

    /// Bounds the mirror's own scrollback by the session's share of the daemon budget. The line
    /// cap from [`Self::new`] still applies: the smaller of the two governs.
    ///
    /// Deliberately not activity. A limit is a bound, not content: changing it prunes history, it
    /// produces nothing to compress, so arming the idle delay here would schedule a pass over an
    /// empty mirror. At registration it did worse than that - every fresh session carried a
    /// deadline before its first byte - so only output, a resize and a seed read restart the delay.
    pub fn set_scrollback_limit_bytes(&mut self, limit_bytes: usize) {
        let before = self.terminal.scrollback_rows().ok();
        if let Err(error) = self.terminal.set_scrollback_limit_bytes(Some(limit_bytes)) {
            tracing::warn!(%error, limit_bytes, "screen mirror scrollback byte limit rejected");
        }
        if before != self.terminal.scrollback_rows().ok() {
            self.epoch = super::program_status_ingest::next_revision();
            self.grid_cache = None;
        }
    }

    pub fn scrollback_limit_bytes(&self) -> Option<usize> {
        self.terminal.scrollback_limit_bytes().ok().flatten()
    }

    fn mark_activity(&mut self) {
        self.compression.mark_activity(Instant::now());
        self.activity.notify_one();
    }

    /// Signalled whenever the mirror changes and when it is dropped.
    pub fn activity_signal(&self) -> Arc<Notify> {
        Arc::clone(&self.activity)
    }

    /// Time until the next idle compression step is due, or `None` when none is scheduled.
    pub fn compression_wakeup(&self, now: Instant) -> Option<Duration> {
        self.compression.next_wakeup(now)
    }

    /// Whether idle compression can still run; false for good once the platform reported it
    /// unsupported, so a driver can stop.
    pub fn compression_supported(&self) -> bool {
        self.compression.is_supported()
    }

    /// Runs one due incremental compression step; `enabled` is the `scrollback-compression`
    /// preference. Compression changes no cell, so [`Self::seed`] is unaffected.
    pub fn run_due_compression(
        &mut self,
        now: Instant,
        enabled: bool,
    ) -> Result<Option<CompressionStep>, NativeTerminalError> {
        self.compression
            .run_due_step(now, enabled, &mut self.terminal)
    }

    /// The title-changed signal: the revision of the last completed title command (0 before
    /// any) and the title it set. A reader that woke on output compares the revision with the
    /// one it last saw; the mirror is fed before a chunk is broadcast, so the revision read after
    /// receiving a chunk already covers that chunk.
    pub fn title(&self) -> (u64, String) {
        (self.title.revision, self.title.value.clone())
    }

    pub fn is_alternate_screen(&self) -> bool {
        self.terminal.is_alternate_screen().unwrap_or(true)
    }

    pub fn grid_history_rows(&self) -> Result<usize, NativeTerminalError> {
        self.terminal.scrollback_rows()
    }

    pub fn set_grid_history_unlimited(&mut self) -> Result<(), NativeTerminalError> {
        self.terminal.set_scrollback_limit_lines(None)
    }

    /// Captures a viewport while holding only the mirror lock. Restores the live viewport before
    /// returning; subscribers never change the ingest parser's viewport or geometry.
    pub fn grid_frame(&mut self, back: usize) -> Result<MirrorFrame, NativeTerminalError> {
        if back == 0 {
            if let Some(frame) = self
                .grid_cache
                .as_ref()
                .filter(|f| f.generation == self.generation && f.epoch == self.epoch)
            {
                return Ok(frame.clone());
            }
        }
        let top = self.terminal.scrollback_rows()?;
        if back > 0 {
            self.terminal
                .scroll_viewport(ferryx_native_vt::ScrollViewport::Row(
                    top.saturating_sub(back),
                ))?;
        }
        // Rows the terminal reports clean are shared from its previous capture.
        let snapshot = self.terminal.shared_grid_snapshot();
        let first = top.saturating_sub(back);
        let wrapped: Result<Vec<bool>, _> = match &snapshot {
            Ok(snapshot) => (first..first + usize::from(snapshot.rows))
                .map(|row| self.terminal.screen_row_wraps(row))
                .collect(),
            Err(_) => Ok(Vec::new()),
        };
        if back > 0 {
            self.terminal
                .scroll_viewport(ferryx_native_vt::ScrollViewport::Bottom)?;
        }
        let snapshot = snapshot?;
        let wrapped = wrapped?;
        let bracketed_paste = self.terminal.bracketed_paste_enabled()?;
        let frame = MirrorFrame {
            generation: self.generation,
            epoch: self.epoch,
            cols: snapshot.cols,
            rows: snapshot.rows,
            cursor: snapshot.cursor,
            lines: snapshot.grid,
            wrapped,
            bracketed_paste,
        };
        if back == 0 {
            self.grid_cache = Some(frame.clone());
        }
        Ok(frame)
    }

    pub fn bracketed_paste_enabled(&self) -> Result<bool, NativeTerminalError> {
        self.terminal.bracketed_paste_enabled()
    }

    /// Searches the active screen and its scrollback with the desktop search's matching rules
    /// (case folding, soft wraps, wide glyphs). Reading history decompresses it, so idle
    /// compression is re-armed.
    pub fn search(
        &mut self,
        query: &str,
        case_sensitive: bool,
    ) -> Result<MirrorSearch, NativeTerminalError> {
        if query.is_empty() || query.chars().count() > MAX_SEARCH_QUERY_CHARS {
            return Ok(MirrorSearch::default());
        }
        let found = if ferryx_native_vt::ghostty_search_eligible(query, case_sensitive) {
            self.terminal.search_with_ghostty(query, case_sensitive)?
        } else {
            self.terminal.search_grid(query, case_sensitive)?
        };
        let seam: String = GAP_SEAM_TEXT.split_whitespace().collect();
        let mut result = MirrorSearch {
            matches: Vec::new(),
            truncated: self.terminal.scrollback_rows()? >= MIRROR_SCROLLBACK_LINES,
        };
        // Newest first until the cap, then restored to screen order.
        for &(row, start_col, end_col) in found.iter().rev() {
            let text = self.search_row_text(usize::from(row))?;
            if text.split_whitespace().collect::<String>() == seam {
                continue;
            }
            if result.matches.len() == MAX_SEARCH_MATCHES {
                result.truncated = true;
                break;
            }
            result.matches.push(MirrorSearchMatch {
                row: u32::from(row),
                start_col,
                end_col,
                text,
            });
        }
        result.matches.reverse();
        self.mark_activity();
        Ok(result)
    }

    fn search_row_text(&self, row: usize) -> Result<String, NativeTerminalError> {
        let text = self.terminal.screen_row_text(row)?;
        Ok(text.trim_end().chars().take(MAX_SEARCH_ROW_CHARS).collect())
    }

    /// Where the row a search reported as `row` with `text` is now. Eviction only moves rows toward
    /// the top, so earlier rows are tried before later ones. `None` once the row is gone.
    pub fn locate_search_row(
        &self,
        row: u32,
        text: &str,
    ) -> Result<Option<usize>, NativeTerminalError> {
        let total = self.terminal.scrollback_rows()? + usize::from(self.terminal.rows()?);
        let start = usize::try_from(row).unwrap_or(usize::MAX).min(total);
        for candidate in (0..total.min(start + 1)).rev().chain(start + 1..total) {
            if self.search_row_text(candidate)? == text {
                return Ok(Some(candidate));
            }
        }
        Ok(None)
    }

    /// Copies the visible screen's rows plus a few scrollback rows above them (see
    /// [`VisibleRows::into_screen`]). Screen coordinates count the active screen's scrollback
    /// first, so the visible rows start after it. Reads only; idle compression is not re-armed.
    pub fn visible_rows(&self) -> Option<VisibleRows> {
        let (cols, rows) = self.terminal.dimensions().ok()?;
        let top = self.terminal.scrollback_rows().ok()?;
        let alt_screen = self.terminal.is_alternate_screen().ok()?;
        let first = top.saturating_sub(seam_slack(cols));
        let mut lines = Vec::with_capacity(top - first + usize::from(rows));
        for row in first..top + usize::from(rows) {
            match self.terminal.screen_row_text(row) {
                Ok(text) => lines.push(text),
                Err(_) => break,
            }
        }
        let title = self.title.value.clone();
        Some(VisibleRows {
            title,
            cols,
            rows,
            alt_screen,
            lines,
        })
    }

    /// The mirror's screen as a seed, or `None` when the parser cannot serialize it.
    ///
    /// The formatter reads every scrollback page, which restores compressed ones, so taking a
    /// seed counts as activity: idle compression is re-armed and its driver woken.
    pub fn seed(&mut self) -> Option<ScreenSeed> {
        let seed = self.serialize();
        self.mark_activity();
        seed
    }

    /// The screen and its scrollback as output for a fresh terminal of this size. `None` on the
    /// alternate screen, whose program redraws itself.
    pub fn repaint(&self) -> Option<Vec<u8>> {
        (!self.is_alternate_screen())
            .then(|| self.serialize())
            .flatten()
            .map(|seed| seed.bytes)
    }

    fn serialize(&self) -> Option<ScreenSeed> {
        let (cols, rows) = self.terminal.dimensions().ok()?;
        match self.terminal.reconstruction_bytes() {
            Ok(bytes) => Some(ScreenSeed { cols, rows, bytes }),
            Err(error) => {
                tracing::warn!(%error, "screen mirror serialization failed");
                None
            }
        }
    }
}

impl Drop for ScreenMirror {
    fn drop(&mut self) {
        // Wakes a driver waiting for activity so it sees the mirror is gone and exits.
        self.activity.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferryx_native_vt::compression::COMPRESSION_IDLE_DELAY;

    #[test]
    fn a_large_image_leaves_its_cells_but_not_its_pixels() {
        use base64::Engine as _;
        let pixels = base64::engine::general_purpose::STANDARD.encode(vec![9u8; 600 * 600 * 4]);
        let image = format!("\x1b_Ga=T,f=32,s=600,v=600,i=7,c=10,r=3;{pixels}\x1b\\after");
        let mut plain = NativeTerminal::new(80, 24).unwrap();
        plain.feed(image.as_bytes()).unwrap();
        assert!(!plain.render_snapshot().unwrap().images.is_empty());

        let mut mirror = ScreenMirror::new(80, 24).unwrap();
        mirror.feed(image.as_bytes());
        assert!(mirror.terminal.render_snapshot().unwrap().images.is_empty());
        let cursor = mirror.grid_frame(0).unwrap().cursor;
        assert!(cursor.y >= 2, "the text after the image did not move up");
    }

    #[test]
    fn a_small_image_split_across_reads_is_kept() {
        use base64::Engine as _;
        let pixels = base64::engine::general_purpose::STANDARD.encode(vec![9u8; 60 * 60 * 4]);
        let (head, tail) = pixels.split_at(4096);
        let mut mirror = ScreenMirror::new(80, 24).unwrap();
        mirror.feed(format!("\x1b_Ga=T,f=32,s=60,v=60,i=7,c=10,r=3,m=1;{head}\x1b\\").as_bytes());
        mirror.feed(format!("\x1b_Gm=0;{tail}\x1b\\").as_bytes());
        assert_eq!(mirror.terminal.render_snapshot().unwrap().images.len(), 1);
    }

    #[test]
    fn grid_export_copies_only_changed_rows() {
        let mut mirror = ScreenMirror::new(80, 24).unwrap();
        mirror.feed(b"first\r\nsecond");
        let initial = mirror.grid_frame(0).unwrap();
        mirror.feed(b"\x1b[1;1HX");
        let changed = mirror.grid_frame(0).unwrap();
        assert!(!Arc::ptr_eq(&initial.lines[0], &changed.lines[0]));
        // Row 0 took the write and row 1 lost the cursor; every other row keeps its allocation.
        let shared = initial
            .lines
            .iter()
            .zip(&changed.lines)
            .filter(|(a, b)| Arc::ptr_eq(a, b))
            .count();
        println!("L24_ROW_REUSE shared={shared} of {}", changed.lines.len());
        assert!(initial
            .lines
            .iter()
            .zip(&changed.lines)
            .skip(2)
            .all(|(a, b)| Arc::ptr_eq(a, b)));
        assert_eq!(initial.epoch, changed.epoch);
        assert_ne!(initial.generation, changed.generation);
        mirror.resize(60, 12);
        assert_ne!(changed.epoch, mirror.grid_frame(0).unwrap().epoch);
    }

    #[test]
    fn osc_window_and_icon_titles_reach_the_visible_screen() {
        let mut mirror = ScreenMirror::new(80, 24).unwrap();
        for sequence in ["\x1b]0;⠋ Claude Code\x07", "\x1b]2;Ready\x1b\\"] {
            mirror.feed(sequence.as_bytes());
            let expected = if sequence.contains("Ready") {
                "Ready"
            } else {
                "⠋ Claude Code"
            };
            assert_eq!(mirror.visible_rows().unwrap().into_screen().title, expected);
        }
    }

    #[test]
    fn title_signal_counts_completed_title_commands_only() {
        let mut mirror = ScreenMirror::new(80, 24).unwrap();
        assert_eq!(mirror.title(), (0, String::new()));
        mirror.feed(b"\x1b]2;one\x07");
        assert_eq!(mirror.title(), (1, "one".to_string()));
        // A repeat is a new title command, as libghostty's title callback reports it.
        mirror.feed(b"\x1b]0;one\x1b\\");
        assert_eq!(mirror.title(), (2, "one".to_string()));
        // Cancelled and unrelated control strings change nothing.
        mirror.feed(b"\x1b]2;gone\x18\x1b]7;file:///tmp\x07plain text");
        assert_eq!(mirror.title(), (2, "one".to_string()));
        // Split across chunks, the signal fires once the command completes.
        mirror.feed(b"\x1b]2;two");
        assert_eq!(mirror.title().0, 2);
        mirror.feed(b"\x07");
        assert_eq!(mirror.title(), (3, "two".to_string()));
        // Capped at libghostty's 1024 bytes.
        let mut long = b"\x1b]2;".to_vec();
        long.extend(std::iter::repeat_n(b'x', 5000));
        long.push(0x07);
        mirror.feed(&long);
        assert_eq!(mirror.title(), (4, "x".repeat(MAX_TITLE_BYTES)));
    }

    /// The metadata owner reads titles from this signal instead of its own engine: chunk by chunk,
    /// the title it would report equals what the old private engine's title callback reported.
    #[test]
    fn title_signal_reports_what_the_old_metadata_engine_reported() {
        let chunks: [&[u8]; 9] = [
            b"$ ",
            b"\x1b]2;hello\x07",
            b"plain output\r\n",
            "\x1b]0;\u{280b} Claude Code\x07".as_bytes(),
            b"\x1b]2;same\x07\x1b]2;same\x07",
            b"\x1b]2;\x07",
            b"\x1b]2;cancelled\x18",
            b"\x1b]2;st-terminated\x1b\\",
            b"\x1b]2;last\x07more output",
        ];
        let mut old = NativeTerminal::new(80, 24).unwrap();
        old.set_scrollback_limit_lines(Some(0)).unwrap();
        let mut mirror = ScreenMirror::new(80, 24).unwrap();
        let mut seen = 0;
        for chunk in chunks {
            old.feed(chunk).unwrap();
            let reported = old.take_title_changed().then(|| old.title().unwrap());
            mirror.feed(chunk);
            let (revision, title) = mirror.title();
            let signalled = (revision != seen).then_some(title);
            seen = revision;
            assert_eq!(
                signalled,
                reported,
                "chunk {:?}",
                String::from_utf8_lossy(chunk)
            );
        }
    }

    #[test]
    fn osc_titles_survive_every_chunk_boundary() {
        for sequence in ["\x1b]0;⠋ Claude Code\x07", "\x1b]2;Ready\x1b\\"] {
            for split in 0..sequence.len() {
                let mut mirror = ScreenMirror::new(80, 24).unwrap();
                mirror.feed(&sequence.as_bytes()[..split]);
                assert_eq!(mirror.visible_rows().unwrap().into_screen().title, "");
                mirror.feed(&sequence.as_bytes()[split..]);
                let expected = if sequence.contains("Ready") {
                    "Ready"
                } else {
                    "⠋ Claude Code"
                };
                assert_eq!(mirror.visible_rows().unwrap().into_screen().title, expected);
            }
        }
    }

    #[test]
    fn empty_osc_titles_clear_at_every_chunk_boundary() {
        for sequence in ["\x1b]0;\x07", "\x1b]2;\x1b\\"] {
            for split in 0..sequence.len() {
                let mut mirror = ScreenMirror::new(80, 24).unwrap();
                mirror.feed(b"\x1b]2;Ready\x07");
                mirror.feed(&sequence.as_bytes()[..split]);
                assert_eq!(mirror.visible_rows().unwrap().into_screen().title, "Ready");
                mirror.feed(&sequence.as_bytes()[split..]);
                assert_eq!(mirror.visible_rows().unwrap().into_screen().title, "");
                let seed = mirror.seed().unwrap();
                let rebuilt = ScreenMirror::from_seed(&seed).unwrap();
                assert_eq!(rebuilt.visible_rows().unwrap().into_screen().title, "");
            }
        }
    }

    /// Visible text of each grid row (scrollback first) after replaying a seed into a fresh parser.
    fn replayed_rows(seed: &ScreenSeed) -> Vec<String> {
        let mirror = ScreenMirror::from_seed(seed).unwrap();
        mirror_rows(&mirror)
    }

    fn mirror_rows(mirror: &ScreenMirror) -> Vec<String> {
        let total = mirror.terminal.scrollback_rows().unwrap()
            + usize::from(mirror.terminal.rows().unwrap());
        (0..total)
            .map(|row| mirror.terminal.screen_row_text(row).unwrap())
            .collect()
    }

    /// A TUI that redraws its frame in place: each update moves the cursor up over the previous
    /// frame and rewrites it. Replaying only the tail of such a stream into an empty grid clamps
    /// the cursor-up at row 0 and pins the frame to the top.
    fn in_place_frames(frames: usize) -> Vec<u8> {
        let mut out = Vec::new();
        for line in 0..60 {
            out.extend_from_slice(format!("history {line}\r\n").as_bytes());
        }
        for frame in 0..frames {
            if frame > 0 {
                out.extend_from_slice(b"\x1b[3A\r");
            }
            for row in 0..3 {
                out.extend_from_slice(format!("\x1b[2Kframe {frame} row {row}\r\n").as_bytes());
            }
        }
        out
    }

    #[test]
    fn seed_rebuilds_screen_and_scrollback_row_for_row() {
        let mut mirror = ScreenMirror::new(40, 10).unwrap();
        mirror.feed(&in_place_frames(5));
        let seed = mirror.seed().unwrap();
        assert_eq!(replayed_rows(&seed), mirror_rows(&mirror));

        // Live output after the seed lands exactly where it lands on the original screen.
        let mut rebuilt = ScreenMirror::from_seed(&seed).unwrap();
        let next =
            b"\x1b[3A\r\x1b[2Kframe 5 row 0\r\n\x1b[2Kframe 5 row 1\r\n\x1b[2Kframe 5 row 2\r\n";
        mirror.feed(next);
        rebuilt.feed(next);
        let rows = mirror_rows(&mirror);
        assert_eq!(mirror_rows(&rebuilt), rows);
        assert!(
            rows.iter().any(|row| row == "history 0"),
            "scrollback is part of the seed"
        );
        assert!(rows.iter().any(|row| row == "frame 5 row 2"));
        assert!(!rows.iter().any(|row| row.starts_with("frame 4")));
    }

    #[test]
    fn seed_keeps_the_cursor_row_when_the_screen_bottom_is_blank() {
        let mut mirror = ScreenMirror::new(40, 10).unwrap();
        mirror.feed(b"one\r\ntwo\r\n");
        let mut rebuilt = ScreenMirror::from_seed(&mirror.seed().unwrap()).unwrap();
        mirror.feed(b"\x1b[1Arewritten");
        rebuilt.feed(b"\x1b[1Arewritten");
        let rows = mirror_rows(&mirror);
        assert_eq!(mirror_rows(&rebuilt), rows);
        assert_eq!(&rows[..2], ["one", "rewritten"]);
    }

    /// A pane can be shorter than the machine that rendered its screen still thought: its notice bar
    /// took rows, or it was resized while another device had the terminal.
    #[test]
    fn a_repaint_keeps_its_rows_in_a_terminal_of_another_height() {
        let history: String = (0..60).map(|line| format!("history {line}\r\n")).collect();
        let shown = "$ run\r\nfirst\r\n\r\n\r\n$ ";
        for before in [String::new(), format!("{history}\x1b[H\x1b[2J")] {
            let mut mirror = ScreenMirror::new(62, 49).unwrap();
            mirror.feed(format!("{before}{shown}").as_bytes());
            let repaint = mirror.repaint().unwrap();
            for rows in [3, 20, 35, 49, 60] {
                let mut pane = ScreenMirror::new(62, rows).unwrap();
                pane.feed(&repaint);
                // What a shell writes once it is told the size.
                let redraw = b"\r\x1b[K\r$ ";
                pane.feed(redraw);
                if before.is_empty() {
                    // The same as where the program itself wrote it.
                    let mut plain = ScreenMirror::new(62, rows).unwrap();
                    plain.feed(shown.as_bytes());
                    assert_eq!(mirror_rows(&pane), mirror_rows(&plain), "{rows} rows");
                    for screen in [&mut plain, &mut pane] {
                        screen.resize(62, 49);
                        screen.feed(redraw);
                    }
                    assert_eq!(mirror_rows(&pane), mirror_rows(&plain), "{rows} rows");
                }
                if rows >= 20 {
                    pane.resize(62, 49);
                    pane.feed(redraw);
                }
                let all = mirror_rows(&pane);
                let text = all.join("\n");
                assert!(
                    text.trim_end().ends_with("$ run\nfirst\n\n\n$"),
                    "{rows} rows: {text}"
                );
                assert_eq!(text.matches("first").count(), 1, "{rows} rows: {text}");
                if rows >= 20 {
                    assert_eq!(screen_rows(&pane)[1], "first", "{rows} rows: {text}");
                }
                if !before.is_empty() {
                    assert!(text.contains("history 0\nhistory 1\n"), "{text}");
                }
            }
        }
    }

    #[test]
    fn a_repaint_wraps_again_in_a_terminal_of_another_width() {
        let prompt = "root@ab8b19fe38c1:~/project/.ferryx-worktrees/project/third# ";
        let wide = "가".repeat(30);
        let mut mirror = ScreenMirror::new(45, 20).unwrap();
        mirror.feed(format!("{prompt}echo {wide}\r\n{wide}\r\n\x1b[31m{prompt}").as_bytes());
        let mut pane = ScreenMirror::from_seed(&mirror.seed().unwrap()).unwrap();
        assert_eq!(mirror_rows(&pane), mirror_rows(&mirror));
        for screen in [&mut mirror, &mut pane] {
            screen.resize(140, 20);
        }
        assert_eq!(mirror_rows(&pane), mirror_rows(&mirror));
        assert_eq!(mirror_rows(&pane)[2], prompt.trim_end());
    }

    /// What a terminal of the same size repaints is what it was repainted with.
    #[test]
    fn a_repaint_keeps_colors_margins_and_the_cursor() {
        let history = "\x1b[41mred\r\n\x1b[0mplain\r\n".repeat(20);
        for shown in [
            "\x1b[41m\r\n\r\nlast".to_string(),
            format!("\x1b[41mred\x1b[0m{}last", "\r\n".repeat(14)),
            format!("{}\x1b[42m", "\r\n".repeat(12)),
            "\x1b[3;7rtop\r\n\r\nin\x1b[5;2H".to_string(),
            "x".repeat(40),
            "one\r\ntwo\r\nthree\x1b[2A\x1b[2D".to_string(),
        ] {
            let mut mirror = ScreenMirror::new(40, 12).unwrap();
            mirror.feed(format!("{history}{shown}").as_bytes());
            let repaint = mirror.repaint().unwrap();
            let mut pane = ScreenMirror::new(40, 12).unwrap();
            pane.feed(&repaint);
            // What comes next lands in the same place, with the same colors.
            for next in ["", "next", "\r\n\r\n\r\n\r\nafter"] {
                mirror.feed(next.as_bytes());
                pane.feed(next.as_bytes());
                let bytes = |mirror: &ScreenMirror| {
                    String::from_utf8_lossy(&mirror.repaint().unwrap()).into_owned()
                };
                assert_eq!(bytes(&pane), bytes(&mirror), "{shown:?} then {next:?}");
            }
        }
    }

    /// The cursor of a screen with text below it stays in its row in a pane of another height.
    #[test]
    fn a_repaint_keeps_the_cursor_in_its_row_at_any_height() {
        let shown: String = (0..20).map(|line| format!("line {line}\r\n")).collect();
        let end = "\x1b[4A\x1b[3C";
        let mut mirror = ScreenMirror::new(40, 24).unwrap();
        mirror.feed(format!("{shown}{end}").as_bytes());
        let repaint = mirror.repaint().unwrap();
        for rows in [8, 24, 50] {
            let mut pane = ScreenMirror::new(40, rows).unwrap();
            pane.feed(&repaint);
            pane.feed(b"HERE");
            let text = mirror_rows(&pane).join("\n");
            assert!(
                text.contains("line 15\nlinHERE\nline 17"),
                "{rows} rows: {text}"
            );
        }
    }

    /// A pane can be narrower than the screen its repaint was made for, which wraps the history to
    /// more rows than that screen had.
    #[test]
    fn a_repaint_loses_no_row_at_any_width_and_height() {
        let wide = "가".repeat(28);
        for history in [0, 1, 10, 20, 31, 100] {
            // One row of text, one of wide characters, a blank one, and a wide one after text.
            let printed: String = (0..history + 30)
                .map(|line| match line % 4 {
                    0 => format!("{line:03} {}\r\n", "x".repeat(53)),
                    1 => format!("{wide}\r\n"),
                    2 => "\r\n".to_string(),
                    _ => format!("{line:03} 한글\r\n"),
                })
                .collect();
            for end in ["$ ", "last\r\n\r\n\r\n$ "] {
                let mut mirror = ScreenMirror::new(60, 30).unwrap();
                mirror.feed(format!("{printed}{end}").as_bytes());
                let repaint = mirror.repaint().unwrap();
                for cols in [9, 20, 40, 50, 59, 60, 61, 140] {
                    for rows in [2, 10, 29, 30, 31, 60] {
                        let mut pane = ScreenMirror::new(cols, rows).unwrap();
                        pane.feed(&repaint);
                        let mut plain = ScreenMirror::new(cols, rows).unwrap();
                        plain.feed(format!("{printed}{end}").as_bytes());
                        let text = |mirror: &ScreenMirror| {
                            mirror_rows(mirror).join("\n").trim_end().to_string()
                        };
                        assert_eq!(
                            text(&pane),
                            text(&plain),
                            "{history} rows of history, {cols}x{rows}"
                        );
                    }
                }
            }
        }
    }

    /// A pane is repainted from what an earlier repaint put into it, again and again.
    #[test]
    fn a_chain_of_repaints_keeps_every_run_of_blank_rows() {
        let red = "\x1b[41m\x1b[K\x1b[0m\r\n";
        for (blank, runs) in [
            ("\r\n", vec![1, 3, 29, 30, 31, 40, 100]),
            (red, vec![3, 13, 29, 30, 31, 100]),
        ] {
            for run in runs {
                // The run ends the history, or a row of it below the run does.
                for below in [30, 31, 35] {
                    let after: String =
                        (0..below).map(|line| format!("\r\nafter {line}")).collect();
                    let mut first = ScreenMirror::new(60, 30).unwrap();
                    let printed = blank.repeat(run) + &after[2..];
                    // The change of style is written at the start of the first blank row.
                    first.feed(format!("\x1b[31mbefore\x1b[0m\r\n{printed}").as_bytes());
                    let text = |mirror: &ScreenMirror| {
                        mirror_rows(mirror).join("\n").trim_end().to_string()
                    };
                    let mut repaint = first.repaint().unwrap();
                    for round in 1..=3 {
                        for rows in [12, 30, 50] {
                            let mut pane = ScreenMirror::new(60, rows).unwrap();
                            pane.feed(&repaint);
                            assert_eq!(
                                text(&pane),
                                text(&first),
                                "{run} rows of {blank:?}, {below} below, repaint {round}, {rows} high"
                            );
                            if rows == 30 {
                                repaint = pane.repaint().unwrap();
                            }
                        }
                    }
                }
            }
        }
    }

    /// The viewer has a theme of its own.
    #[test]
    fn a_repaint_sets_only_the_colors_a_program_changed() {
        let mut mirror = ScreenMirror::new(40, 10).unwrap();
        mirror.feed(b"\x1b[31mred\x1b[0m\r\n");
        let text = |mirror: &ScreenMirror| String::from_utf8(mirror.repaint().unwrap()).unwrap();
        assert!(!text(&mirror).contains("\x1b]4;"), "{:?}", text(&mirror));
        mirror.feed(b"\x1b]4;3;rgb:12/34/56\x1b\\");
        let changed = text(&mirror);
        assert_eq!(changed.matches("\x1b]4;").count(), 1, "{changed:?}");
        assert!(changed.contains("\x1b]4;3;rgb:12/34/56"), "{changed:?}");
    }

    #[test]
    fn seed_round_trips_through_serde() {
        let mut mirror = ScreenMirror::new(20, 5).unwrap();
        mirror.feed(b"\x1b[31mred\x1b[0m\r\n");
        let seed = mirror.seed().unwrap();
        let json = serde_json::to_string(&seed).unwrap();
        assert_eq!(serde_json::from_str::<ScreenSeed>(&json).unwrap(), seed);
    }

    /// Feeds enough history to overflow the mirror's scrollback limit, so the oldest rows are
    /// evicted, then turns on normal mouse reporting with SGR encoding.
    fn evicted_history_with_mouse_reporting() -> ScreenMirror {
        let mut mirror = ScreenMirror::new(40, 6).unwrap();
        let mut input = Vec::new();
        for line in 0..(MIRROR_SCROLLBACK_LINES * 4) {
            input.extend_from_slice(format!("history {line:06}\r\n").as_bytes());
        }
        input.extend_from_slice(b"\x1b[?1000h\x1b[?1006hprompt$ ");
        mirror.feed(&input);
        assert!(
            !mirror_rows(&mirror)
                .iter()
                .any(|row| row == "history 000000"),
            "oldest rows evicted"
        );
        mirror
    }

    fn screen_rows(mirror: &ScreenMirror) -> Vec<String> {
        let rows = mirror_rows(mirror);
        let screen = usize::from(mirror.terminal.rows().unwrap());
        rows[rows.len() - screen..].to_vec()
    }

    #[test]
    fn seed_keeps_primary_screen_placement_and_mouse_reporting_after_eviction() {
        let mut mirror = evicted_history_with_mouse_reporting();
        let rebuilt = ScreenMirror::from_seed(&mirror.seed().unwrap()).unwrap();
        assert!(!rebuilt.is_alternate_screen());
        assert!(rebuilt.terminal.mouse_tracking_enabled().unwrap());
        assert_eq!(screen_rows(&rebuilt), screen_rows(&mirror));
        assert_eq!(
            rebuilt.terminal.cursor_position().unwrap(),
            mirror.terminal.cursor_position().unwrap()
        );
    }

    #[test]
    fn seed_keeps_alternate_screen_placement_and_mouse_reporting_after_eviction() {
        let mut mirror = evicted_history_with_mouse_reporting();
        mirror.feed(b"\x1b[?1049h\x1b[H\x1b[2Jalt frame top\x1b[4;3Halt frame row 4");
        assert!(mirror.is_alternate_screen());
        let mut rebuilt = ScreenMirror::from_seed(&mirror.seed().unwrap()).unwrap();
        assert!(
            rebuilt.is_alternate_screen(),
            "the seed rebuilds onto the alternate screen"
        );
        assert!(rebuilt.terminal.mouse_tracking_enabled().unwrap());
        assert_eq!(screen_rows(&rebuilt), screen_rows(&mirror));
        assert_eq!(screen_rows(&rebuilt)[0], "alt frame top");
        assert_eq!(
            rebuilt.terminal.cursor_position().unwrap(),
            mirror.terminal.cursor_position().unwrap()
        );

        // Live output after the seed keeps landing on the same screen.
        for target in [&mut mirror, &mut rebuilt] {
            target.feed(b"\x1b[6;1Hstatus\x1b[?1049l");
            assert!(!target.is_alternate_screen());
            assert!(target.terminal.mouse_tracking_enabled().unwrap());
        }
    }

    /// A seed taken by the previous libghostty-vt pin (6a508fd) crosses a rolling handover into
    /// this build's mirror. The fixture holds the rows, cursor and screen the old build saw; this
    /// parser must rebuild exactly that screen from the old seed bytes.
    #[test]
    fn seed_from_fixture_replays_row_for_row() {
        #[derive(Deserialize)]
        struct Fixture {
            seed: ScreenSeed,
            rows: Vec<String>,
            cursor: (u16, u16),
            alternate_screen: bool,
        }
        let fixture: Fixture = serde_json::from_str(include_str!(
            "../../../fixtures/terminal_protocol/screen_seed_6a508fd.json"
        ))
        .unwrap();
        assert!(
            fixture.rows.len() > 200,
            "fixture carries the 200-line scrollback"
        );
        assert_eq!(fixture.cursor.1, 10, "fixture cursor sits on row 10");

        let mirror = ScreenMirror::from_seed(&fixture.seed).unwrap();
        assert_eq!(mirror_rows(&mirror), fixture.rows);
        assert_eq!(mirror.terminal.cursor_position().unwrap(), fixture.cursor);
        assert_eq!(mirror.is_alternate_screen(), fixture.alternate_screen);
    }

    /// Todo 9 decision input: compress the daemon mirror only if a full mirror holds more than
    /// 1 MiB resident. Prints the measured figure (`--nocapture`) for the evidence log.
    #[test]
    fn full_mirror_resident_memory_is_measured() {
        let mut mirror = ScreenMirror::new(200, 50).unwrap();
        let mut input = Vec::new();
        for line in 0..(MIRROR_SCROLLBACK_LINES * 2) {
            input.extend_from_slice(
                format!(
                    "\x1b[3{}mmirror line {line:06} {}\x1b[0m\r\n",
                    line % 8,
                    "x".repeat(150)
                )
                .as_bytes(),
            );
        }
        mirror.feed(&input);
        let usage = mirror.terminal.memory_usage().unwrap();
        let resident = usage.primary_resident_bytes + usage.alternate_resident_bytes;
        eprintln!(
            "screen mirror 200x50 + {MIRROR_SCROLLBACK_LINES} lines: resident_bytes={resident} pages={} over_1mib={}",
            usage.primary_pages,
            resident > 1024 * 1024
        );
        assert!(resident > 0);
        assert!(mirror.terminal.scrollback_rows().unwrap() <= MIRROR_SCROLLBACK_LINES * 2);
    }

    fn full_mirror() -> ScreenMirror {
        let mut mirror = ScreenMirror::new(200, 50).unwrap();
        let mut input = Vec::new();
        for line in 0..(MIRROR_SCROLLBACK_LINES * 2) {
            input.extend_from_slice(
                format!(
                    "\x1b[3{}mmirror line {line:06} {}\x1b[0m\r\n",
                    line % 8,
                    "x".repeat(150)
                )
                .as_bytes(),
            );
        }
        mirror.feed(&input);
        mirror
    }

    #[test]
    fn screen_mirror_compresses_after_idle_and_keeps_its_seed() {
        let mut mirror = full_mirror();
        let before = mirror.seed().unwrap();
        let usage_before = mirror.terminal.memory_usage().unwrap();
        // The feed armed the scheduler at the real clock; nothing is due before the idle delay.
        assert_eq!(
            mirror.run_due_compression(Instant::now(), true).unwrap(),
            None
        );

        let mut now = Instant::now() + COMPRESSION_IDLE_DELAY;
        let mut last = None;
        for _ in 0..100_000 {
            let Some(wait) = mirror.compression_wakeup(now) else {
                break;
            };
            now += wait;
            last = mirror.run_due_compression(now, true).unwrap();
        }
        assert_eq!(mirror.compression_wakeup(now), None, "the pass must end");

        // Measure before taking the seed: the formatter reads every scrollback page, and reading a
        // compressed page restores it, so a seed taken first would undo the pass being measured.
        let usage_after = mirror.terminal.memory_usage().unwrap();
        assert_eq!(
            mirror.seed().unwrap(),
            before,
            "compression must not change the seed"
        );
        if usage_after.compression_supported {
            assert_eq!(last, Some(CompressionStep::Complete));
            assert!(usage_after.primary_compressed_pages > 0, "{usage_after:?}");
            assert!(
                usage_after.primary_resident_bytes < usage_before.primary_resident_bytes,
                "before {usage_before:?} after {usage_after:?}"
            );
        } else {
            assert_eq!(last, Some(CompressionStep::Unsupported));
            // Unsupported stops for good: new output schedules nothing.
            mirror.feed(b"more\r\n");
            assert_eq!(mirror.compression_wakeup(Instant::now()), None);
        }
    }

    #[test]
    fn screen_mirror_compression_honours_the_preference_off() {
        let mut mirror = full_mirror();
        let due = Instant::now() + COMPRESSION_IDLE_DELAY;
        assert_eq!(mirror.run_due_compression(due, false).unwrap(), None);
        assert_eq!(
            mirror.compression_wakeup(due),
            None,
            "the preference off disarms the pass"
        );
        assert_eq!(
            mirror
                .terminal
                .memory_usage()
                .unwrap()
                .primary_compressed_pages,
            0
        );
    }

    /// Runs every due compression step from one idle delay after now until the pass ends.
    fn drain_compression(mirror: &mut ScreenMirror) -> Option<CompressionStep> {
        let mut now = Instant::now() + COMPRESSION_IDLE_DELAY;
        let mut last = None;
        for _ in 0..100_000 {
            let Some(wait) = mirror.compression_wakeup(now) else {
                break;
            };
            now += wait;
            last = mirror.run_due_compression(now, true).unwrap();
        }
        assert_eq!(mirror.compression_wakeup(now), None, "the pass must end");
        last
    }

    #[test]
    fn screen_mirror_recompresses_after_a_seed_reads_its_history() {
        let mut mirror = full_mirror();
        let first = drain_compression(&mut mirror);
        let compressed = mirror.terminal.memory_usage().unwrap();
        // A full-replay attach takes a seed of an idle mirror; the formatter restores every
        // compressed page it reads.
        assert!(!mirror.seed().unwrap().bytes.is_empty());
        if compressed.compression_supported {
            assert_eq!(first, Some(CompressionStep::Complete));
            assert!(compressed.primary_compressed_pages > 0, "{compressed:?}");
            assert!(
                mirror.compression_wakeup(Instant::now()).is_some(),
                "taking a seed must re-arm idle compression"
            );
            assert_eq!(
                drain_compression(&mut mirror),
                Some(CompressionStep::Complete)
            );
            let after = mirror.terminal.memory_usage().unwrap();
            assert!(after.primary_compressed_pages > 0, "{after:?}");
        } else {
            assert_eq!(first, Some(CompressionStep::Unsupported));
            assert_eq!(mirror.compression_wakeup(Instant::now()), None);
        }
    }

    #[test]
    fn screen_mirror_captures_dsr_cpr_only_when_enabled_and_never_on_replay() {
        let mut mirror = ScreenMirror::new(80, 24).expect("screen mirror");
        mirror.feed(b"\x1b[6n");
        assert!(
            mirror.take_program_status().replies.is_empty(),
            "general VT query replies stay suppressed until enabled"
        );

        mirror.set_vt_query_reply_capture(true);
        mirror.feed(b"\x1b[6n");
        assert_eq!(
            mirror.take_program_status().replies,
            vec![b"\x1b[1;1R".to_vec()],
            "enabled screen mirror answers live DSR/CPR exactly once"
        );

        mirror.feed_replay(b"\x1b[6n");
        assert!(
            mirror.take_program_status().replies.is_empty(),
            "replay feed must suppress VT query replies"
        );

        mirror.feed(b"\x1b[6n");
        assert_eq!(
            mirror.take_program_status().replies,
            vec![b"\x1b[1;1R".to_vec()],
            "replay feed restores VT query reply capture afterwards"
        );

        mirror.set_vt_query_reply_capture(false);
        mirror.feed(b"\x1b[6n");
        assert!(
            mirror.take_program_status().replies.is_empty(),
            "disabling capture stops daemon VT query replies"
        );
    }

    #[test]
    fn screen_mirror_answers_xtversion_kitty_graphics_and_cell_size_for_paired_hosts() {
        let mut mirror = ScreenMirror::new(80, 24).expect("screen mirror");
        mirror.set_vt_query_reply_capture(true);

        // Live queries from a paired-host TUI (XTVERSION, Kitty graphics support, CSI 16 t).
        mirror.feed(b"\x1b[>0q\x1b_Ga=q,f=32,s=1,v=1,i=31;AAAAAA==\x1b\\\x1b[16t");
        let expected_xtversion = format!(
            "\x1bP>|{}\x1b\\",
            ferryx_native_vt::bell::TERMINAL_XTVERSION
        )
        .into_bytes();
        assert_eq!(
            mirror.take_program_status().replies,
            vec![
                expected_xtversion,
                b"\x1b_Gi=31;OK\x1b\\".to_vec(),
                format!("\x1b[6;{CELL_HEIGHT_PX};{CELL_WIDTH_PX}t").into_bytes(),
            ]
        );

        // Replay must never emit synthetic replies.
        mirror.feed_replay(b"\x1b[>0q\x1b_Ga=q,f=32,s=1,v=1,i=31;AAAAAA==\x1b\\\x1b[16t");
        assert!(mirror.take_program_status().replies.is_empty());
    }

    #[test]
    fn screen_mirror_captures_bel_and_osc_9_777_live_and_mutes_during_replay() {
        let mut mirror = ScreenMirror::new(80, 24).expect("screen mirror");

        // Replay must mute BEL + OSC 9/777 completely.
        mirror.feed_replay(b"\x07\x1b]9;Old OSC 9\x07\x1b]777;notify;Old Title;Old Body\x07");
        assert!(
            mirror.take_terminal_alerts().is_empty(),
            "replay feed must not emit BEL or OSC 9/777 alerts"
        );

        // Live feed captures BEL + OSC 9 + OSC 777.
        mirror.feed(b"\x07");
        mirror.feed(b"\x1b]9;Build finished\x07");
        mirror.feed(b"\x1b]777;notify;Agent;Ready for review\x1b\\");
        let alerts = mirror.take_terminal_alerts();
        assert_eq!(alerts.bell_count, 1);
        assert_eq!(
            alerts.notifications,
            vec![
                DesktopNotificationEvent {
                    title: String::new(),
                    body: "Build finished".to_string(),
                },
                DesktopNotificationEvent {
                    title: "Agent".to_string(),
                    body: "Ready for review".to_string(),
                },
            ]
        );
        assert!(
            mirror.take_terminal_alerts().is_empty(),
            "second take_terminal_alerts must be empty"
        );

        // Seed reconstruction replays via feed_replay and must emit zero alerts.
        let seed = mirror.seed().expect("seed");
        let mut rebuilt = ScreenMirror::from_seed(&seed).expect("rebuilt from seed");
        assert!(rebuilt.take_terminal_alerts().is_empty());

        // Live feed after replay captures again.
        rebuilt.feed(b"\x07\x1b]9;After seed\x07");
        let after = rebuilt.take_terminal_alerts();
        assert_eq!(after.bell_count, 1);
        assert_eq!(after.notifications.len(), 1);
        assert_eq!(after.notifications[0].body, "After seed");
    }

    #[test]
    fn screen_mirror_captures_osc_7502_rich_blocks_live_and_mutes_during_replay() {
        let mut mirror = ScreenMirror::new(80, 24).expect("screen mirror");
        let seq = b"\x1b]7502;{\"id\":\"card1\",\"kind\":\"status_card\",\"title\":\"Tests\",\"status\":\"success\",\"summary\":\"42 passed\"}\x1b\\";

        mirror.feed_replay(seq);
        assert!(mirror.rich_blocks().is_empty());
        assert_eq!(mirror.rich_blocks_revision(), 0);

        mirror.feed(seq);
        let blocks = mirror.rich_blocks();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].id, "card1");
        assert_eq!(blocks[0].title.as_deref(), Some("Tests"));
        assert!(mirror.rich_blocks_revision() > 0);

        mirror.clear_rich_blocks();
        assert!(mirror.rich_blocks().is_empty());
    }
}
