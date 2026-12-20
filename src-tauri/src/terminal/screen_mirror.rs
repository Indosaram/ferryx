//! Daemon-side screen mirror: a headless VT fed with every published chunk.
//!
//! Full replay used to hand a fresh parser the raw ring, which starts at an arbitrary byte. TUIs
//! that redraw in place (cursor-up then rewrite) were replayed from the wrong origin: their frame
//! landed at the top of an empty grid with no scrollback above it. The mirror holds the screen the
//! ring produced, so a full attach can ship that screen instead of the bytes that built it.
//!
//! The mirror's scrollback is compressed once the session goes quiet, through the same
//! [`CompressionScheduler`] the desktop pump and the remote grid mirror use. Nobody watches the
//! mirror, so output that never pauses does not postpone a pass past
//! `STREAMING_COMPRESSION_MAX_DELAY`.
//! The owner runs each step while it holds the mirror's mutex, so steps are serialized with feeds
//! and seeds.

use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use tokio::sync::Notify;

use crate::native_terminal::{
    CompressionScheduler, CompressionStep, NativeTerminal, NativeTerminalError, TerminalEngine,
};
use crate::terminal::program_status::{ProgramStatusRecords, ProgramStatusSummary};
use crate::terminal::program_status_ingest::{
    apply_event, next_revision, ProgramStatusChange, ProgramStatusIngest,
};

/// Rows of history the mirror keeps above the screen. Bounds both memory and the size of the
/// reconstruction that a full attach and a handover carry. The reference-chat screen cache bounds
/// its reconstructions with the same row count (`RemoteTerminalMirror::for_screen_reads`).
pub(crate) const MIRROR_SCROLLBACK_LINES: usize = 2_000;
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
}

/// Owned rows shared by grid readers. Unchanged rows retain their allocation between generations.
#[derive(Clone)]
pub struct MirrorFrame {
    pub generation: u64,
    pub epoch: u64,
    pub cols: u16,
    pub rows: u16,
    pub cursor: crate::native_terminal::CursorSnapshot,
    pub lines: Vec<Arc<Vec<crate::native_terminal::CellSnapshot>>>,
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
                match bytes[index..].iter().position(|&byte| byte == 0x1b) {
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
        // Reconstruction and visible rows must agree, even for empty titles or partial ST. A
        // chunk with no title command anywhere in it left both titles as they were.
        if self.title.feed(bytes) {
            if let Err(error) = self.terminal.set_title(&self.title.value) {
                tracing::warn!(%error, "screen mirror title update failed");
            }
        }
        self.mark_activity();
    }

    /// Feeds bytes that already reached the program before (seed, retained history, a gap seam):
    /// no program status report is ingested and no query reply is kept.
    pub fn feed_replay(&mut self, bytes: &[u8]) {
        self.epoch = super::program_status_ingest::next_revision();
        self.terminal.set_program_status_muted(true);
        self.terminal.set_program_status_reply_capture(false);
        self.terminal.set_vt_query_reply_capture(false);
        self.feed(bytes);
        // A BEL in bytes the program already printed rang when it was live; counting it again
        // would ring a hibernated pane on the next live chunk.
        let _ = self.terminal.take_bell_count();
        self.terminal.set_program_status_muted(false);
        self.terminal
            .set_program_status_reply_capture(self.program_status.is_some());
        self.terminal
            .set_vt_query_reply_capture(self.vt_query_replies_enabled);
    }

    /// Drains the BELs live [`Self::feed`] calls rang since the last call.
    pub fn take_bell_count(&mut self) -> u64 {
        self.terminal.take_bell_count()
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
        self.mark_activity_at(Instant::now());
    }

    fn mark_activity_at(&mut self, now: Instant) {
        // Only a change that arms an unscheduled pass wakes the driver: an armed driver is
        // already asleep on its deadline, and waking it per chunk is pure overhead.
        if self.compression.mark_streaming_activity(now) {
            self.activity.notify_one();
        }
    }

    /// Signalled when a change arms idle compression that had nothing scheduled, and when the
    /// mirror is dropped.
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

    /// [`Self::run_due_compression`], continuing for up to `max_steps` steps while the pass stays
    /// pending, so a pass needs a few wakeups instead of one per page.
    pub fn run_due_compression_batch(
        &mut self,
        now: Instant,
        enabled: bool,
        max_steps: usize,
    ) -> Result<Option<CompressionStep>, NativeTerminalError> {
        self.compression
            .run_due_steps(now, enabled, max_steps, &mut self.terminal)
    }

    /// Whether the output path should compress this mirror inline at `now`: output has streamed
    /// long enough that a pass is about to be due. Cheap; checked once per published chunk.
    pub fn is_streaming_compression_inline_due(&self, now: Instant) -> bool {
        self.compression.is_streaming_inline_due(now)
    }

    /// Runs up to `max_steps` steps of a streaming pass from the output path when one is due
    /// inline at `now`; a completed pass opens the next streaming window instead of disarming, so
    /// the compression driver stays asleep while output keeps coming. `enabled` is the
    /// `scrollback-compression` preference.
    pub fn run_streaming_inline_compression_batch(
        &mut self,
        now: Instant,
        enabled: bool,
        max_steps: usize,
    ) -> Result<Option<CompressionStep>, NativeTerminalError> {
        self.compression
            .run_streaming_inline_steps(now, enabled, max_steps, &mut self.terminal)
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

    pub(crate) fn set_grid_history_unlimited(&mut self) -> Result<(), NativeTerminalError> {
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
                .scroll_viewport(crate::native_terminal::ScrollViewport::Row(
                    top.saturating_sub(back),
                ))?;
        }
        // Rows the terminal reports clean are shared from its previous capture.
        let snapshot = self.terminal.shared_grid_snapshot();
        if back > 0 {
            self.terminal
                .scroll_viewport(crate::native_terminal::ScrollViewport::Bottom)?;
        }
        let snapshot = snapshot?;
        let frame = MirrorFrame {
            generation: self.generation,
            epoch: self.epoch,
            cols: snapshot.cols,
            rows: snapshot.rows,
            cursor: snapshot.cursor,
            lines: snapshot.grid,
        };
        if back == 0 {
            self.grid_cache = Some(frame.clone());
        }
        Ok(frame)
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
    use crate::native_terminal::compression::{
        COMPRESSION_IDLE_DELAY, STREAMING_COMPRESSION_MAX_DELAY,
    };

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
    fn grid_export_invalidates_baselines_after_seed_and_replay() {
        let mut mirror = ScreenMirror::new(80, 24).unwrap();
        mirror.feed(b"seed contents");
        let before = mirror.grid_frame(0).unwrap();
        let mut subscriber = crate::remote::mirror::GridSubscriber::new(80, 24);
        subscriber.frame(before.clone());
        let seed = mirror.seed().unwrap();
        let mut restored = ScreenMirror::from_seed(&seed).unwrap();
        let after = restored.grid_frame(0).unwrap();
        assert_ne!(before.epoch, after.epoch);
        assert!(matches!(
            subscriber.frame(after),
            crate::remote::protocol::RemoteGridFrame::Grid { .. }
        ));
        mirror.feed_replay(b"\r\nreplay");
        assert_ne!(before.epoch, mirror.grid_frame(0).unwrap().epoch);
    }

    #[test]
    fn feed_replay_discards_replayed_bells_and_live_feed_counts_them() {
        let mut mirror = ScreenMirror::new(80, 24).unwrap();
        mirror.feed_replay(b"seeded\x07 history\x07\r\n");
        assert_eq!(mirror.take_bell_count(), 0, "replayed BELs already rang");
        mirror.feed(b"live\x07\r\n");
        assert_eq!(mirror.take_bell_count(), 1);
        assert_eq!(mirror.take_bell_count(), 0, "the count is drained");
        // A BEL that terminates an OSC title is not a bell.
        mirror.feed(b"\x1b]2;title\x07");
        assert_eq!(mirror.take_bell_count(), 0);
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
    fn screen_mirror_continuous_output_is_compressed_at_the_streaming_max_delay() {
        let mut mirror = full_mirror();
        let before = mirror.serialize().unwrap();
        // End the pass the feed armed, then read every page back without marking activity, so
        // the timeline below starts from an unarmed scheduler and uncompressed scrollback.
        let first = drain_compression(&mut mirror);
        assert_eq!(mirror.serialize().unwrap(), before);
        if first == Some(CompressionStep::Unsupported) {
            mirror.mark_activity_at(Instant::now());
            assert_eq!(mirror.compression_wakeup(Instant::now()), None);
            return;
        }
        assert_eq!(first, Some(CompressionStep::Complete));
        let usage_before = mirror.terminal.memory_usage().unwrap();

        // Output every second never leaves the idle delay quiet, yet the pass is due once the
        // streaming bound since the first output has passed.
        let start = Instant::now();
        for second in 0..=STREAMING_COMPRESSION_MAX_DELAY.as_secs() {
            let at = start + Duration::from_secs(second);
            if second > 0 && at < start + STREAMING_COMPRESSION_MAX_DELAY {
                assert!(mirror.compression_wakeup(at).unwrap() > Duration::ZERO);
                assert_eq!(
                    mirror.run_due_compression_batch(at, true, 16).unwrap(),
                    None
                );
            }
            mirror.mark_activity_at(at);
        }
        let mut now = start + STREAMING_COMPRESSION_MAX_DELAY;
        assert_eq!(mirror.compression_wakeup(now), Some(Duration::ZERO));

        // Output keeps arriving between batches; the pass still runs to completion.
        let mut last = None;
        for _ in 0..100_000 {
            let Some(wait) = mirror.compression_wakeup(now) else {
                break;
            };
            now += wait;
            last = mirror.run_due_compression_batch(now, true, 16).unwrap();
            if last == Some(CompressionStep::Pending) {
                now += Duration::from_millis(1);
                mirror.mark_activity_at(now);
            }
        }
        assert_eq!(last, Some(CompressionStep::Complete));
        assert_eq!(mirror.compression_wakeup(now), None, "the pass must end");

        let usage_after = mirror.terminal.memory_usage().unwrap();
        assert!(usage_after.primary_compressed_pages > 0, "{usage_after:?}");
        assert!(
            usage_after.primary_resident_bytes < usage_before.primary_resident_bytes,
            "before {usage_before:?} after {usage_after:?}"
        );
        assert_eq!(
            mirror.seed().unwrap(),
            before,
            "compression must not change the seed"
        );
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
}
