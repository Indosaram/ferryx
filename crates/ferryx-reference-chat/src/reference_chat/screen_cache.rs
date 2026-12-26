//! Per-session memo of reference-chat screen reconstructions.
//!
//! A reference-chat screen read replays each retained history segment at the geometry it was
//! recorded at ([`super::screen::snapshot_reference_screen_segments`]), which the live mirror
//! cannot reproduce. That replay is kept, but its result is memoized per session, keyed by the
//! hub sequence the read observed and the pane geometry it was read at:
//!
//! * a read that finds no new output since the last one returns the cached snapshot without
//!   building a terminal;
//! * a read that finds new output feeds only the new segments into the session's retained
//!   reconstruction mirror;
//! * a read whose history is still incomplete after a gapped read returns the cached gapped
//!   snapshot, because a full replay of incomplete history renders that same empty screen;
//! * anything else (first read, other geometry, replay gap) is a fresh full replay, exactly as
//!   an uncached read.
//!
//! Reconstructions are bounded like the hub's screen mirror
//! ([`RemoteTerminalMirror::for_screen_reads`]): a read only renders the bottom screen.
//!
//! A backend that does not resume by sequence (a legacy-owned session) answers a resume with its
//! whole history. That answer is replayed only when it ends past the cached read; when it ends
//! where the cached read did, the cached snapshot is current. For [`WHOLE_HISTORY_THROTTLE`]
//! after such an answer, a passive read ([`ReferenceScreenCache::read_passive`], a route that
//! polls the screen) of the same geometry returns the cached snapshot without asking the backend
//! again. [`ReferenceScreenCache::read`] is never throttled: a caller that wrote input, or decides
//! whether to write, must see the screen as it is now.
//!
//! A session's reconstruction is dropped after [`REFERENCE_SCREEN_CACHE_TTL`] without reads.

use std::collections::HashMap;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use crate::mirror::RemoteTerminalMirror;
use ferryx_foundation::perf_counters::{increment, Counter};
use ferryx_terminal::output_hub::{AttachmentSnapshot, HistorySegment};
use ferryx_terminal_runtime::remote_backend::RemoteSessionBackend;

use super::screen::snapshot_reference_screen_segments;
use super::types::ReferenceScreenSnapshot;

/// How long a session's reconstruction is kept without a read.
pub const REFERENCE_SCREEN_CACHE_TTL: Duration = Duration::from_secs(60);

/// How long a read answered by a backend's whole history is served from the memo to passive
/// reads without asking the backend again.
pub const WHOLE_HISTORY_THROTTLE: Duration = Duration::from_secs(2);

/// Which step of a screen read failed; callers map each to their own refusal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReferenceScreenReadError {
    /// The session could not be described.
    Describe(String),
    /// The session's history could not be attached.
    Attach(String),
    /// The history could not be replayed into a terminal.
    Replay(String),
}

impl ReferenceScreenReadError {
    pub fn into_message(self) -> String {
        match self {
            Self::Describe(message) | Self::Attach(message) | Self::Replay(message) => message,
        }
    }
}

/// The last read of one session.
struct Reconstruction {
    /// The pane geometry the read was taken at.
    geometry: (u16, u16),
    /// The hub sequence the read observed; `None` when the hub had no output, which is never
    /// treated as a cache hit because a resume needs a sequence to resume from.
    end_sequence: Option<u64>,
    /// The replayed terminal, at `geometry`. `None` when the read was gapped, or when the replay
    /// ended at another size and was resized back: a resize reflows, so output fed after it
    /// would not equal a fresh replay.
    mirror: Option<RemoteTerminalMirror>,
    snapshot: ReferenceScreenSnapshot,
    /// When the backend last answered a read of this reconstruction with its whole history.
    /// Tokio's clock, so paused-time tests can step past [`WHOLE_HISTORY_THROTTLE`].
    last_whole_at: Option<tokio::time::Instant>,
}

type ReconstructionSlot = Arc<tokio::sync::Mutex<Option<Reconstruction>>>;

struct Slot {
    last_read: Instant,
    reconstruction: ReconstructionSlot,
}

#[derive(Default)]
struct Slots {
    by_session: HashMap<String, Slot>,
    sweeper_running: bool,
}

/// The gateway's per-session reconstruction memo. See the module docs.
pub struct ReferenceScreenCache {
    slots: parking_lot::Mutex<Slots>,
    /// Terminals this cache built for full replays; a test reads it to prove reads were served
    /// from the memo.
    #[cfg(any(test, feature = "test-support"))]
    mirrors_built: std::sync::atomic::AtomicUsize,
    /// This cache's own full and discontinuous reads. The perf counters are process-wide, so a
    /// test that asserts on them would also count every other test's reads running in parallel.
    #[cfg(any(test, feature = "test-support"))]
    full_reads: std::sync::atomic::AtomicUsize,
    #[cfg(any(test, feature = "test-support"))]
    discontinuous_reads: std::sync::atomic::AtomicUsize,
    #[cfg(any(test, feature = "test-support"))]
    mirror_reads: std::sync::atomic::AtomicUsize,
    #[cfg(any(test, feature = "test-support"))]
    peer_replay_reads: std::sync::atomic::AtomicUsize,
}

/// What a resume attach says about the output since the cached read.
enum Resume {
    /// No output since; the cached snapshot is current.
    Unchanged,
    /// Only the output after the cached sequence.
    Delta(AttachmentSnapshot),
    /// The backend answered with its whole history: usable as a full replay.
    Whole(AttachmentSnapshot),
    /// A gap or another discontinuity: a full attach is needed.
    Discontinuous,
}

impl ReferenceScreenCache {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            slots: parking_lot::Mutex::new(Slots::default()),
            #[cfg(any(test, feature = "test-support"))]
            mirrors_built: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(any(test, feature = "test-support"))]
            full_reads: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(any(test, feature = "test-support"))]
            discontinuous_reads: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(any(test, feature = "test-support"))]
            mirror_reads: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(any(test, feature = "test-support"))]
            peer_replay_reads: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    /// The pane's screen, as an uncached replay of its retained history would render it.
    ///
    /// Never throttled: the answer and control flows read after their own keystrokes, and the
    /// mutation guards read before deciding to type.
    pub async fn read(
        self: &Arc<Self>,
        backend: &dyn RemoteSessionBackend,
        session_id: &str,
    ) -> Result<ReferenceScreenSnapshot, ReferenceScreenReadError> {
        self.read_with(backend, session_id, false).await
    }

    /// [`Self::read`] for a route that only polls the screen. Within [`WHOLE_HISTORY_THROTTLE`]
    /// of a whole-history answer it returns the memo, so it may be up to that long behind the
    /// pane. Never use it for a read that must observe input or decide whether to write.
    pub async fn read_passive(
        self: &Arc<Self>,
        backend: &dyn RemoteSessionBackend,
        session_id: &str,
    ) -> Result<ReferenceScreenSnapshot, ReferenceScreenReadError> {
        self.read_with(backend, session_id, true).await
    }

    fn hub_screen_snapshot(
        &self,
        backend: &dyn RemoteSessionBackend,
        session_id: &str,
    ) -> Option<ReferenceScreenSnapshot> {
        let (frame, title, incomplete) =
            backend.screen_hub(session_id)?.screen_frame(session_id)?;
        if incomplete {
            let revision = super::screen::reference_screen_revision(frame.cols, frame.rows, "");
            return Some(ReferenceScreenSnapshot {
                title,
                revision,
                text: String::new(),
                truncated: false,
                gap: true,
                cols: frame.cols,
                rows: frame.rows,
            });
        }
        let text = super::screen::render_mirror_frame_text(&frame);
        let revision = super::screen::reference_screen_revision(frame.cols, frame.rows, &text);
        let max_chars = super::screen::REFERENCE_SCREEN_MAX_CHARS
            .max(usize::from(frame.cols) * usize::from(frame.rows) + usize::from(frame.rows));
        let max_lines = super::screen::REFERENCE_SCREEN_MAX_LINES.max(usize::from(frame.rows));
        let (text, truncated) =
            super::screen::bound_reference_screen_text_within(&text, max_lines, max_chars);
        Some(ReferenceScreenSnapshot {
            title,
            revision,
            text,
            truncated,
            gap: false,
            cols: frame.cols,
            rows: frame.rows,
        })
    }

    async fn read_with(
        self: &Arc<Self>,
        backend: &dyn RemoteSessionBackend,
        session_id: &str,
        passive: bool,
    ) -> Result<ReferenceScreenSnapshot, ReferenceScreenReadError> {
        let details = backend
            .describe_session(session_id)
            .await
            .map_err(ReferenceScreenReadError::Describe)?;
        // A hub-owned session's screen already lives in the hub's shared screen mirror: read
        // that frame directly instead of attaching and replaying retained history into a
        // private parser. A busy SSH session's resume is answered with a full attach that the
        // replay path turned into a 10-15/s full-snapshot storm over the wire; the mirror read
        // costs nothing per poll and never storms.
        if details.hub_owned {
            if let Some(snapshot) = self.hub_screen_snapshot(backend, session_id) {
                self.count(Counter::ScreenMirror);
                return Ok(snapshot);
            }
            self.count(Counter::ScreenPeerReplay);
        }
        let geometry = (details.cols, details.rows);
        let slot = self.slot(session_id);
        let mut guard = slot.lock().await;
        let cached = guard.take().filter(|cached| cached.geometry == geometry);
        let mut empty_cached: Option<Reconstruction> = None;

        if let Some(mut cached) = cached {
            if passive
                && cached
                    .last_whole_at
                    .is_some_and(|answered| answered.elapsed() < WHOLE_HISTORY_THROTTLE)
            {
                increment(Counter::ScreenLegacyThrottled);
                let snapshot = cached.snapshot.clone();
                *guard = Some(cached);
                return Ok(snapshot);
            }
            if let Some(end) = cached.end_sequence {
                let history = backend
                    .snapshot_with_sequence(session_id, Some(end))
                    .await
                    .map_err(ReferenceScreenReadError::Attach)?;
                // The cached read was gapped and the history is still incomplete: a full replay
                // would attach every retained byte only to render the same gapped, empty screen
                // (`replay` feeds nothing without whole history). Keep the memo and move its
                // cursor; the full replay returns once a whole-screen reset completes history.
                if cached.snapshot.gap && history.history_incomplete {
                    increment(Counter::ScreenUnchanged);
                    cached.end_sequence = history.history_end_sequence.or(Some(end));
                    let snapshot = cached.snapshot.clone();
                    *guard = Some(cached);
                    return Ok(snapshot);
                }
                match classify_resume(history, end, cached.snapshot.gap) {
                    Resume::Unchanged => {
                        increment(Counter::ScreenUnchanged);
                        let snapshot = cached.snapshot.clone();
                        *guard = Some(cached);
                        return Ok(snapshot);
                    }
                    Resume::Delta(delta) => {
                        increment(Counter::ScreenDelta);
                        if let Some(mirror) = cached.mirror.take() {
                            let next = replay(mirror, geometry, delta).await?;
                            let snapshot = next.snapshot.clone();
                            *guard = Some(next);
                            return Ok(snapshot);
                        }
                        // The cached read kept no mirror (it was gapped or resized back): the
                        // delta cannot be replayed, so the read falls through to a full attach.
                        increment(Counter::ScreenMirrorMiss);
                    }
                    Resume::Whole(history) => {
                        // Counts every whole-history answer, including the shortcut below.
                        increment(Counter::ScreenWhole);
                        let answered = tokio::time::Instant::now();
                        if history.history_end_sequence == Some(end) {
                            // Nothing was published after the cached read: replaying the
                            // same history would rebuild the same screen.
                            increment(Counter::ScreenWholeShortcut);
                            cached.last_whole_at = Some(answered);
                            let snapshot = cached.snapshot.clone();
                            *guard = Some(cached);
                            return Ok(snapshot);
                        }
                        let mut next = self.full_replay(geometry, history).await?;
                        increment(Counter::ScreenWholeReplay);
                        next.last_whole_at = Some(answered);
                        let snapshot = next.snapshot.clone();
                        *guard = Some(next);
                        return Ok(snapshot);
                    }
                    Resume::Discontinuous => self.count(Counter::ScreenDiscontinuous),
                }
            } else if !cached.snapshot.gap {
                empty_cached = Some(cached);
            }
        }

        let history = backend
            .snapshot_with_sequence(session_id, None)
            .await
            .map_err(ReferenceScreenReadError::Attach)?;
        // A session that still has no output at all matches its cached empty screen: reuse the
        // memo instead of rebuilding a fresh VT parser on every poll.
        if let Some(cached) = empty_cached {
            if history.history_end_sequence.is_none()
                && history.gap.is_none()
                && !history.history_incomplete
                && history
                    .history_segments
                    .iter()
                    .all(|segment| segment.bytes.is_empty())
            {
                increment(Counter::ScreenUnchanged);
                let snapshot = cached.snapshot.clone();
                *guard = Some(cached);
                return Ok(snapshot);
            }
        }
        self.count(Counter::ScreenFull);
        let next = self.full_replay(geometry, history).await?;
        let snapshot = next.snapshot.clone();
        *guard = Some(next);
        Ok(snapshot)
    }

    async fn full_replay(
        &self,
        geometry: (u16, u16),
        history: AttachmentSnapshot,
    ) -> Result<Reconstruction, ReferenceScreenReadError> {
        let mirror = RemoteTerminalMirror::for_screen_reads(geometry.0, geometry.1)
            .map_err(|error| ReferenceScreenReadError::Replay(error.to_string()))?;
        #[cfg(any(test, feature = "test-support"))]
        self.mirrors_built
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        replay(mirror, geometry, history).await
    }

    /// The session's slot, marked read now; starts the sweeper when the memo becomes non-empty.
    fn slot(self: &Arc<Self>, session_id: &str) -> ReconstructionSlot {
        let now = Instant::now();
        let mut slots = self.slots.lock();
        sweep(&mut slots.by_session, now);
        let slot = slots
            .by_session
            .entry(session_id.to_string())
            .or_insert_with(|| Slot {
                last_read: now,
                reconstruction: Arc::default(),
            });
        slot.last_read = now;
        let reconstruction = Arc::clone(&slot.reconstruction);
        if !slots.sweeper_running {
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                slots.sweeper_running = true;
                runtime.spawn(ferryx_foundation::task::boxed(sweep_until_empty(
                    Arc::downgrade(self),
                )));
            }
        }
        reconstruction
    }

    fn count(&self, counter: Counter) {
        increment(counter);
        #[cfg(any(test, feature = "test-support"))]
        match counter {
            Counter::ScreenFull => &self.full_reads,
            Counter::ScreenDiscontinuous => &self.discontinuous_reads,
            Counter::ScreenMirror => &self.mirror_reads,
            Counter::ScreenPeerReplay => &self.peer_replay_reads,
            _ => return,
        }
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    /// How often this cache counted `counter` (per-cache test counters).
    #[cfg(any(test, feature = "test-support"))]
    pub fn counted(&self, counter: Counter) -> usize {
        match counter {
            Counter::ScreenFull => &self.full_reads,
            Counter::ScreenDiscontinuous => &self.discontinuous_reads,
            Counter::ScreenMirror => &self.mirror_reads,
            Counter::ScreenPeerReplay => &self.peer_replay_reads,
            _ => unreachable!("counter is not tracked per cache"),
        }
        .load(std::sync::atomic::Ordering::SeqCst)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn mirrors_built(&self) -> usize {
        self.mirrors_built.load(std::sync::atomic::Ordering::SeqCst)
    }

    #[cfg(test)]
    fn sweep_at(&self, now: Instant) -> usize {
        let mut slots = self.slots.lock();
        sweep(&mut slots.by_session, now);
        slots.by_session.len()
    }
}

/// Drops every reconstruction not read within the TTL; ends once the memo is empty or dropped.
async fn sweep_until_empty(cache: Weak<ReferenceScreenCache>) {
    loop {
        tokio::time::sleep(REFERENCE_SCREEN_CACHE_TTL).await;
        let Some(cache) = cache.upgrade() else {
            return;
        };
        let mut slots = cache.slots.lock();
        sweep(&mut slots.by_session, Instant::now());
        if slots.by_session.is_empty() {
            slots.sweeper_running = false;
            return;
        }
    }
}

fn sweep(slots: &mut HashMap<String, Slot>, now: Instant) {
    slots.retain(|_, slot| {
        now.saturating_duration_since(slot.last_read) < REFERENCE_SCREEN_CACHE_TTL
    });
}

fn classify_resume(mut snapshot: AttachmentSnapshot, end: u64, cached_was_gapped: bool) -> Resume {
    if snapshot.history_incomplete {
        return Resume::Discontinuous;
    }
    let synthetic_whole_replay_gap = !cached_was_gapped
        && snapshot.gap.as_ref().is_some_and(|gap| {
            gap.requested_after_sequence == end
                && snapshot
                    .history_start_sequence
                    .is_some_and(|start| start <= end && gap.available_from_sequence == start)
        });
    if synthetic_whole_replay_gap {
        snapshot.gap = None;
        return Resume::Whole(snapshot);
    }
    if snapshot.gap.is_some() {
        return Resume::Discontinuous;
    }
    match snapshot.history_start_sequence {
        // Nothing after `end`: the hub still ends where the cached read did.
        None if snapshot.history_end_sequence == Some(end)
            && snapshot
                .history_segments
                .iter()
                .all(|segment| segment.bytes.is_empty()) =>
        {
            Resume::Unchanged
        }
        Some(start) if start > end && snapshot.history_end_sequence >= Some(start) => {
            Resume::Delta(snapshot)
        }
        // A backend that does not resume by sequence answers with everything it retains.
        Some(start) if start <= end => Resume::Whole(snapshot),
        _ => Resume::Discontinuous,
    }
}

/// Feeds `history` into `mirror` (sized at `geometry`) off the reactor and reads the screen.
async fn replay(
    mut mirror: RemoteTerminalMirror,
    geometry: (u16, u16),
    history: AttachmentSnapshot,
) -> Result<Reconstruction, ReferenceScreenReadError> {
    // History that lost output to a replay gap, with no full-screen reset since, is not the
    // whole screen even on a full attach: it is read as gapped.
    let whole = history.gap.is_none() && !history.history_incomplete;
    let end_sequence = history.history_end_sequence;
    let segments = history.history_segments;
    ferryx_foundation::blocking::run_blocking(move || {
        Ok::<_, ferryx_foundation::ipc_error::IpcError>(
            (|| -> Result<Reconstruction, ReferenceScreenReadError> {
                let reusable = whole && replay_ends_at(&segments, geometry) == geometry;
                let snapshot = snapshot_reference_screen_segments(
                    &mut mirror,
                    whole.then_some(segments.as_slice()),
                )
                .map_err(ReferenceScreenReadError::Replay)?;
                Ok(Reconstruction {
                    geometry,
                    end_sequence,
                    mirror: reusable.then_some(mirror),
                    snapshot,
                    last_whole_at: None,
                })
            })(),
        )
    })
    .await
    .map_err(|error| ReferenceScreenReadError::Replay(error.message))?
}

/// The size a mirror at `start` is at after `segments` replay at their recorded geometry.
fn replay_ends_at(segments: &[HistorySegment], start: (u16, u16)) -> (u16, u16) {
    segments
        .iter()
        .rev()
        .find_map(|segment| segment.cols.zip(segment.rows))
        .unwrap_or(start)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferryx_terminal::{SessionAttachment, TerminalOutputHub, TerminalSignal};
    use ferryx_terminal_runtime::remote_backend::RemoteSessionDetails;
    use futures_util::future::BoxFuture;

    struct HubBackend {
        session_id: String,
        hub: TerminalOutputHub,
        geometry: std::sync::Mutex<(u16, u16)>,
    }

    impl HubBackend {
        fn new(session_id: &str, cols: u16, rows: u16) -> Self {
            let hub = TerminalOutputHub::default();
            hub.register_session(session_id);
            hub.record_initial_size(session_id, cols, rows);
            Self {
                session_id: session_id.to_string(),
                hub,
                geometry: std::sync::Mutex::new((cols, rows)),
            }
        }

        fn publish(&self, bytes: &[u8]) {
            self.hub
                .publish(&self.session_id, bytes.to_vec())
                .expect("published");
        }

        fn resize(&self, cols: u16, rows: u16) {
            self.hub.record_resize(&self.session_id, cols, rows);
            *self.geometry.lock().expect("geometry") = (cols, rows);
        }
    }

    impl RemoteSessionBackend for HubBackend {
        fn list_sessions(&self) -> BoxFuture<'_, Vec<String>> {
            Box::pin(async move { vec![self.session_id.clone()] })
        }
        fn describe_session<'a>(
            &'a self,
            session_id: &'a str,
        ) -> BoxFuture<'a, Result<RemoteSessionDetails, String>> {
            Box::pin(async move {
                if session_id != self.session_id {
                    return Err("unknown session".to_string());
                }
                let (cols, rows) = *self.geometry.lock().expect("geometry");
                Ok(RemoteSessionDetails {
                    session_id: self.session_id.clone(),
                    workspace_id: None,
                    worktree_label: None,
                    worktree_path: None,
                    running: true,
                    cols,
                    rows,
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
            _data: &'a [u8],
        ) -> BoxFuture<'a, Result<(), String>> {
            Box::pin(async { Err("read-only".to_string()) })
        }
        fn resize<'a>(
            &'a self,
            _session_id: &'a str,
            _cols: u16,
            _rows: u16,
        ) -> BoxFuture<'a, Result<(), String>> {
            Box::pin(async { Err("read-only".to_string()) })
        }
        fn signal<'a>(
            &'a self,
            _session_id: &'a str,
            _signal: TerminalSignal,
        ) -> BoxFuture<'a, Result<(), String>> {
            Box::pin(async { Err("read-only".to_string()) })
        }
    }

    /// The read before this change: a fresh mirror replaying the whole retained history.
    async fn uncached(backend: &HubBackend) -> ReferenceScreenSnapshot {
        let details = backend
            .describe_session(&backend.session_id)
            .await
            .expect("details");
        let attachment = backend
            .attach_with_sequence(&backend.session_id, None)
            .await
            .expect("attachment");
        let mut mirror = RemoteTerminalMirror::new(details.cols, details.rows).expect("mirror");
        let whole = attachment.snapshot.gap.is_none() && !attachment.snapshot.history_incomplete;
        snapshot_reference_screen_segments(
            &mut mirror,
            whole.then_some(attachment.snapshot.history_segments.as_slice()),
        )
        .expect("uncached snapshot")
    }

    const SESSION: &str = "reference-screen-cache";

    #[tokio::test]
    async fn reads_without_new_output_build_one_terminal_and_match_the_uncached_read() {
        let backend = HubBackend::new(SESSION, 60, 12);
        backend.publish(b"\x1b]2;agent\x07$ make\r\nbuilding...\r\n");
        backend.publish("Approve? \u{2502} 1. Yes  2. No\r\n> ".as_bytes());
        let cache = ReferenceScreenCache::new();
        let expected = uncached(&backend).await;

        for _ in 0..100 {
            let snapshot = cache.read(&backend, SESSION).await.expect("cached read");
            assert_eq!(snapshot, expected);
        }

        assert_eq!(
            cache.mirrors_built(),
            1,
            "100 unchanged reads built more than one terminal"
        );
    }

    #[tokio::test]
    async fn an_incremental_read_after_new_output_equals_a_fresh_full_replay() {
        let backend = HubBackend::new(SESSION, 40, 8);
        backend.publish(b"line one\r\nline two\r\n");
        let cache = ReferenceScreenCache::new();
        assert_eq!(
            cache.read(&backend, SESSION).await.expect("first"),
            uncached(&backend).await
        );

        backend.publish(b"\x1b]2;renamed\x07line three\r\n\x1b[2;1H\x1b[2Kreplaced two");
        let incremental = cache.read(&backend, SESSION).await.expect("incremental");
        assert_eq!(incremental, uncached(&backend).await);
        assert!(incremental.text.contains("replaced two"));
        assert_eq!(incremental.title, "renamed");

        // Alternate screen entered after the cached read: the read shows the alt screen.
        backend.publish(b"\x1b[?1049h\x1b[H\x1b[2Jalt screen menu\r\n> pick one");
        let alt = cache.read(&backend, SESSION).await.expect("alt read");
        assert_eq!(alt, uncached(&backend).await);
        println!(
            "L25_ALT {}",
            serde_json::json!({ "text": alt.text, "revision": alt.revision, "gap": alt.gap })
        );
        assert!(alt.text.starts_with("alt screen menu"), "{:?}", alt.text);
        assert!(!alt.text.contains("line three"));

        assert_eq!(
            cache.mirrors_built(),
            1,
            "new output was replayed from scratch"
        );
    }

    #[tokio::test]
    async fn a_resize_or_replay_gap_falls_back_to_a_full_replay() {
        let backend = HubBackend::new(SESSION, 40, 8);
        backend.publish(b"before resize\r\n");
        let cache = ReferenceScreenCache::new();
        cache.read(&backend, SESSION).await.expect("first");

        backend.resize(30, 6);
        backend.publish(b"after resize");
        let resized = cache.read(&backend, SESSION).await.expect("resized");
        assert_eq!(resized, uncached(&backend).await);
        assert_eq!((resized.cols, resized.rows), (30, 6));
        assert_eq!(cache.mirrors_built(), 2, "a new geometry is a new key");

        backend.hub.publish_gap(SESSION).expect("gap");
        backend.publish(b"\r\nafter gap");
        let gapped = cache.read(&backend, SESSION).await.expect("gapped");
        assert_eq!(gapped, uncached(&backend).await);
        assert!(gapped.gap, "a read across a replay gap must stay gapped");
        // Unchanged after the gap: served from the memo, still gapped.
        assert_eq!(cache.read(&backend, SESSION).await.expect("again"), gapped);
    }

    #[tokio::test]
    async fn a_reconstruction_is_dropped_after_the_ttl_without_reads() {
        let backend = HubBackend::new(SESSION, 20, 4);
        backend.publish(b"hello");
        let cache = ReferenceScreenCache::new();
        cache.read(&backend, SESSION).await.expect("read");
        let now = Instant::now();

        assert_eq!(cache.sweep_at(now), 1);
        assert_eq!(cache.sweep_at(now + REFERENCE_SCREEN_CACHE_TTL), 0);

        cache
            .read(&backend, SESSION)
            .await
            .expect("read after expiry");
        assert_eq!(
            cache.mirrors_built(),
            2,
            "an expired reconstruction was reused"
        );
    }

    #[tokio::test]
    async fn a_cached_reconstruction_bounds_its_scrollback_like_the_hub_mirror() {
        let backend = HubBackend::new(SESSION, 40, 8);
        backend.publish(b"hello\r\n");
        let cache = ReferenceScreenCache::new();
        cache.read(&backend, SESSION).await.expect("read");

        let slot = Arc::clone(
            &cache
                .slots
                .lock()
                .by_session
                .get(SESSION)
                .expect("slot")
                .reconstruction,
        );
        let reconstruction = slot.lock().await;
        let mirror = (*reconstruction)
            .as_ref()
            .and_then(|cached| cached.mirror.as_ref())
            .expect("a whole read keeps its mirror");
        assert_eq!(
            mirror.scrollback_limit_bytes().expect("limit"),
            Some(TerminalOutputHub::SCREEN_MIRROR_MAX_SCROLLBACK_BYTES)
        );
    }

    #[tokio::test]
    async fn incomplete_history_reads_reuse_the_gapped_screen_until_a_reset() {
        let backend = HubBackend::new(SESSION, 40, 8);
        backend.publish(b"before gap\r\n");
        backend.hub.publish_gap(SESSION).expect("gap");
        backend.publish(b"after gap\r\n");
        let cache = ReferenceScreenCache::new();
        let gapped = cache.read(&backend, SESSION).await.expect("gapped read");
        assert!(gapped.gap);
        assert_eq!(gapped, uncached(&backend).await);

        for line in 0..20 {
            backend.publish(format!("still incomplete {line}\r\n").as_bytes());
            let snapshot = cache.read(&backend, SESSION).await.expect("read");
            assert_eq!(snapshot, uncached(&backend).await);
        }
        assert_eq!(
            cache.mirrors_built(),
            1,
            "incomplete history was attached and replayed from scratch again"
        );

        // A whole-screen reset completes the history: the next read renders the real screen.
        backend.publish(b"\x1b[H\x1b[2Jfresh screen");
        let complete = cache.read(&backend, SESSION).await.expect("complete read");
        assert!(!complete.gap);
        assert!(
            complete.text.contains("fresh screen"),
            "{:?}",
            complete.text
        );
        assert_eq!(complete, uncached(&backend).await);
        assert_eq!(cache.mirrors_built(), 2);
    }

    /// A backend that does not resume by sequence, like a legacy-owned session: every attach
    /// answers with the whole retained history. Counts the attaches it serves.
    struct WholeHistoryBackend {
        inner: HubBackend,
        attaches: std::sync::atomic::AtomicUsize,
    }

    impl WholeHistoryBackend {
        fn new(cols: u16, rows: u16) -> Self {
            Self {
                inner: HubBackend::new(SESSION, cols, rows),
                attaches: std::sync::atomic::AtomicUsize::new(0),
            }
        }

        fn attaches(&self) -> usize {
            self.attaches.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl RemoteSessionBackend for WholeHistoryBackend {
        fn list_sessions(&self) -> BoxFuture<'_, Vec<String>> {
            self.inner.list_sessions()
        }
        fn describe_session<'a>(
            &'a self,
            session_id: &'a str,
        ) -> BoxFuture<'a, Result<RemoteSessionDetails, String>> {
            self.inner.describe_session(session_id)
        }
        fn attach_with_sequence<'a>(
            &'a self,
            session_id: &'a str,
            _after_sequence: Option<u64>,
        ) -> BoxFuture<'a, Result<SessionAttachment, String>> {
            self.attaches
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.attach_with_sequence(session_id, None)
        }
        /// Echoes the input as pane output, as a terminal does.
        fn write_input<'a>(
            &'a self,
            _session_id: &'a str,
            data: &'a [u8],
        ) -> BoxFuture<'a, Result<(), String>> {
            self.inner.publish(data);
            Box::pin(async { Ok(()) })
        }
        fn resize<'a>(
            &'a self,
            session_id: &'a str,
            cols: u16,
            rows: u16,
        ) -> BoxFuture<'a, Result<(), String>> {
            RemoteSessionBackend::resize(&self.inner, session_id, cols, rows)
        }
        fn signal<'a>(
            &'a self,
            session_id: &'a str,
            signal: TerminalSignal,
        ) -> BoxFuture<'a, Result<(), String>> {
            self.inner.signal(session_id, signal)
        }
    }

    #[tokio::test(start_paused = true)]
    async fn whole_history_reads_without_new_output_build_one_terminal() {
        let backend = WholeHistoryBackend::new(50, 10);
        backend
            .inner
            .publish(b"$ cargo build\r\n   Compiling ferryx\r\n> ");
        let cache = ReferenceScreenCache::new();
        let expected = uncached(&backend.inner).await;

        for _ in 0..100 {
            assert_eq!(
                cache.read_passive(&backend, SESSION).await.expect("read"),
                expected
            );
            tokio::time::sleep(Duration::from_secs(3)).await;
        }

        assert_eq!(
            cache.mirrors_built(),
            1,
            "an unchanged whole history was replayed again"
        );
        assert_eq!(
            backend.attaches(),
            100,
            "reads 3 s apart must each ask the backend"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn whole_history_reads_within_the_throttle_make_one_attach() {
        let backend = WholeHistoryBackend::new(50, 10);
        backend.inner.publish(b"waiting for input\r\n> ");
        let cache = ReferenceScreenCache::new();
        let expected = uncached(&backend.inner).await;
        cache.read(&backend, SESSION).await.expect("warm read");
        backend
            .attaches
            .store(0, std::sync::atomic::Ordering::SeqCst);

        let started = tokio::time::Instant::now();
        for _ in 0..100 {
            assert_eq!(
                cache.read_passive(&backend, SESSION).await.expect("read"),
                expected
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        assert!(started.elapsed() < WHOLE_HISTORY_THROTTLE);
        assert_eq!(
            backend.attaches(),
            1,
            "reads within the throttle asked the backend again"
        );
        assert_eq!(cache.mirrors_built(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn whole_history_with_new_output_equals_the_uncached_read() {
        let backend = WholeHistoryBackend::new(40, 8);
        backend.inner.publish(b"line one\r\nline two\r\n");
        let cache = ReferenceScreenCache::new();
        cache.read_passive(&backend, SESSION).await.expect("first");
        tokio::time::sleep(Duration::from_secs(3)).await;

        backend
            .inner
            .publish(b"\x1b]2;renamed\x07line three\r\n\x1b[2;1H\x1b[2Kreplaced two");
        let changed = cache
            .read_passive(&backend, SESSION)
            .await
            .expect("changed");
        assert_eq!(changed, uncached(&backend.inner).await);
        assert!(changed.text.contains("replaced two"));
        assert_eq!(
            cache.mirrors_built(),
            2,
            "a whole history that ends later is replayed"
        );

        // Inside the throttle a passive poll gets the memo, even though output arrived...
        backend.inner.publish(b"\r\nline four");
        assert_eq!(
            cache
                .read_passive(&backend, SESSION)
                .await
                .expect("throttled"),
            changed
        );
        // ...and once it has passed, the poll catches up.
        tokio::time::sleep(WHOLE_HISTORY_THROTTLE).await;
        let caught_up = cache
            .read_passive(&backend, SESSION)
            .await
            .expect("caught up");
        assert_eq!(caught_up, uncached(&backend.inner).await);
        assert!(caught_up.text.contains("line four"));

        // An interactive read is never throttled, even right after a whole-history answer.
        backend.inner.publish(b"\r\nline five");
        let interactive = cache.read(&backend, SESSION).await.expect("interactive");
        assert_eq!(interactive, uncached(&backend.inner).await);
        assert!(interactive.text.contains("line five"));
    }

    /// A hub backend: `describe_session` answers `hub_owned: true`, so reads must be served
    /// from the hub's shared screen mirror with no attach at all. Counts its attaches like
    /// [`WholeHistoryBackend`]; any attach is a regression.
    struct HubOwnedBackend {
        inner: HubBackend,
        hub: std::sync::Arc<TerminalOutputHub>,
        attaches: std::sync::atomic::AtomicUsize,
    }

    impl HubOwnedBackend {
        fn new(cols: u16, rows: u16) -> Self {
            Self {
                inner: HubBackend::new(SESSION, cols, rows),
                hub: std::sync::Arc::new(TerminalOutputHub::default()),
                attaches: std::sync::atomic::AtomicUsize::new(0),
            }
        }

        fn attaches(&self) -> usize {
            self.attaches.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl RemoteSessionBackend for HubOwnedBackend {
        fn list_sessions(&self) -> BoxFuture<'_, Vec<String>> {
            self.inner.list_sessions()
        }
        fn grid_hub(&self, _session_id: &str) -> Option<std::sync::Arc<TerminalOutputHub>> {
            Some(std::sync::Arc::clone(&self.hub))
        }
        fn describe_session<'a>(
            &'a self,
            session_id: &'a str,
        ) -> BoxFuture<'a, Result<RemoteSessionDetails, String>> {
            Box::pin(async move {
                let mut details = self.inner.describe_session(session_id).await?;
                details.hub_owned = true;
                Ok(details)
            })
        }
        fn attach_with_sequence<'a>(
            &'a self,
            session_id: &'a str,
            after_sequence: Option<u64>,
        ) -> BoxFuture<'a, Result<SessionAttachment, String>> {
            self.attaches
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.attach_with_sequence(session_id, after_sequence)
        }
        fn write_input<'a>(
            &'a self,
            _session_id: &'a str,
            data: &'a [u8],
        ) -> BoxFuture<'a, Result<(), String>> {
            self.inner.publish(data);
            Box::pin(async { Ok(()) })
        }
        fn resize<'a>(
            &'a self,
            session_id: &'a str,
            cols: u16,
            rows: u16,
        ) -> BoxFuture<'a, Result<(), String>> {
            RemoteSessionBackend::resize(&self.inner, session_id, cols, rows)
        }
        fn signal<'a>(
            &'a self,
            session_id: &'a str,
            signal: TerminalSignal,
        ) -> BoxFuture<'a, Result<(), String>> {
            self.inner.signal(session_id, signal)
        }
    }

    /// The DERP regression: screen reads of a hub-owned session (an SSH pane's daemon-side
    /// view) must come from the hub's shared screen mirror. Before this change every poll
    /// attached and replayed, and a busy resume answered with a full attach: the
    /// `screen_discontinuous`/`screen_full` storm that starved the focused pane's first
    /// frame on a narrow link. A hub-owned read never attaches and never replays.
    #[tokio::test]
    async fn a_hub_owned_read_is_served_from_the_shared_mirror_without_an_attach() {
        let backend = HubOwnedBackend::new(50, 10);
        backend.hub.register_session(SESSION);
        backend
            .hub
            .publish(
                SESSION,
                b"$ cargo build\r\n   Compiling ferryx\r\n> ".to_vec(),
            )
            .expect("published");
        let cache = ReferenceScreenCache::new();
        cache.read(&backend, SESSION).await.expect("hub read");

        for _ in 0..100 {
            backend
                .hub
                .publish(SESSION, b"\x1b[2K\x1b[1;1Hworking...\r\n> ".to_vec())
                .expect("published");
            let snapshot = cache.read(&backend, SESSION).await.expect("hub read");
            assert!(
                snapshot.text.contains("working..."),
                "the mirror read missed the pane's live output: {:?}",
                snapshot.text
            );
        }

        assert_eq!(
            backend.attaches(),
            0,
            "a hub-owned screen read attached to the session"
        );
        assert_eq!(
            cache.mirrors_built(),
            0,
            "a hub-owned screen read replayed history into a private mirror"
        );
        assert_eq!(
            cache.counted(Counter::ScreenDiscontinuous),
            0,
            "a hub-owned screen read stormed screen_discontinuous"
        );
    }

    /// The same-read-equality contract the interactive answer flow relies on: a hub-mirror
    /// read equals what an uncached full replay would render, including titles and prompts.
    #[tokio::test]
    async fn a_hub_owned_read_matches_the_uncached_replay() {
        let backend = HubOwnedBackend::new(60, 12);
        backend.hub.register_session(SESSION);
        backend
            .hub
            .publish(
                SESSION,
                b"\x1b]2;agent\x07$ make\r\nbuilding...\r\n".to_vec(),
            )
            .expect("published");
        backend
            .hub
            .publish(
                SESSION,
                "Approve? \u{2502} 1. Yes  2. No\r\n> ".as_bytes().to_vec(),
            )
            .expect("published");
        let cache = ReferenceScreenCache::new();
        // The replay the cache would have built, over the same bytes, at the hub mirror's
        // default registration size (the daemon registers every session at 80x24).
        let mut expected_mirror = RemoteTerminalMirror::for_screen_reads(80, 24).expect("mirror");
        let expected = super::super::screen::snapshot_reference_screen_segments(
            &mut expected_mirror,
            Some(
                &backend
                    .hub
                    .subscribe_with_sequence(SESSION, None)
                    .expect("attachment")
                    .snapshot
                    .history_segments,
            ),
        )
        .expect("expected snapshot");

        let snapshot = cache.read(&backend, SESSION).await.expect("hub read");

        assert_eq!(snapshot, expected);
        assert_eq!(snapshot.title, "agent");
        assert!(!snapshot.gap);
    }

    /// A gapped hub history reports the mirror read as gapped, exactly as a replayed read
    /// would, so an answer is never validated against an incomplete screen.
    #[tokio::test]
    async fn a_hub_owned_read_over_a_history_gap_stays_gapped() {
        let backend = HubOwnedBackend::new(40, 8);
        backend.hub.register_session(SESSION);
        backend
            .hub
            .publish(SESSION, b"before gap\r\n".to_vec())
            .expect("published");
        backend.hub.publish_gap(SESSION).expect("gap");
        backend
            .hub
            .publish(SESSION, b"after gap\r\n".to_vec())
            .expect("published");
        let cache = ReferenceScreenCache::new();

        let snapshot = cache.read(&backend, SESSION).await.expect("hub read");

        assert!(snapshot.gap, "an incomplete hub history must stay gapped");
        assert_eq!(backend.attaches(), 0);
    }

    /// The DERP regression, end to end: many background sessions publishing at high frequency
    /// must not starve the active pane's screen reads. Before the hub-mirror read, every one
    /// of those polls was an attach + replay over the shared link; a busy resume answered with
    /// a full attach each time, which is the storm that head-of-line blocked the active pane's
    /// first frame on a narrow link. With 20 busy sessions plus the active one, hub-owned
    /// reads must (a) never attach, (b) never build a replay mirror and (c) never count a
    /// discontinuity, however much output the background sessions push.
    #[tokio::test]
    async fn busy_background_sessions_never_storm_the_active_panes_screen_reads() {
        const BACKGROUND: usize = 20;
        let hub = std::sync::Arc::new(TerminalOutputHub::default());
        let mut backends = Vec::new();
        for index in 0..BACKGROUND {
            let id = format!("background-{index}");
            hub.register_session(&id);
            let backend = HubOwnedBackend::new(80, 24);
            backend.hub.register_session(&id);
            backends.push((id, backend));
        }
        let active = HubOwnedBackend::new(80, 24);
        active.hub.register_session(SESSION);
        let cache = ReferenceScreenCache::new();

        // 50 rounds: every background session publishes, then the active pane is read.
        for round in 0..50 {
            for (id, _) in &backends {
                hub.publish(id, format!("bg {id} round {round}\\r\\n").into_bytes())
                    .expect("published");
            }
            active
                .hub
                .publish(
                    SESSION,
                    format!("active round {round}\\r\\n> ").into_bytes(),
                )
                .expect("published");
            let snapshot = cache.read(&active, SESSION).await.expect("active read");
            assert!(
                snapshot.text.contains("active round"),
                "the active pane's read was starved by background output: {:?}",
                snapshot.text
            );
        }

        let background_attaches: usize = backends.iter().map(|(_, b)| b.attaches()).sum();
        assert_eq!(
            background_attaches, 0,
            "a background hub-owned session was attached"
        );
        assert_eq!(active.attaches(), 0, "the active session was attached");
        assert_eq!(
            cache.mirrors_built(),
            0,
            "a hub-owned read replayed history into a private mirror"
        );
        assert_eq!(
            cache.counted(Counter::ScreenDiscontinuous),
            0,
            "screen_discontinuous stormed under background output"
        );
        assert_eq!(
            cache.counted(Counter::ScreenFull),
            0,
            "a full snapshot stormed under background output"
        );
    }

    /// A hub-owned describe whose mirror is unavailable falls back to the attach/replay path
    /// and counts it, so the regression is visible instead of silent.
    #[tokio::test]
    async fn a_hub_owned_read_without_a_hub_falls_back_to_the_replay_path() {
        struct NoHubBackend(HubOwnedBackend);
        impl RemoteSessionBackend for NoHubBackend {
            fn list_sessions(&self) -> BoxFuture<'_, Vec<String>> {
                self.0.list_sessions()
            }
            fn describe_session<'a>(
                &'a self,
                session_id: &'a str,
            ) -> BoxFuture<'a, Result<RemoteSessionDetails, String>> {
                self.0.describe_session(session_id)
            }
            fn attach_with_sequence<'a>(
                &'a self,
                session_id: &'a str,
                after_sequence: Option<u64>,
            ) -> BoxFuture<'a, Result<SessionAttachment, String>> {
                self.0.attach_with_sequence(session_id, after_sequence)
            }
            fn write_input<'a>(
                &'a self,
                session_id: &'a str,
                data: &'a [u8],
            ) -> BoxFuture<'a, Result<(), String>> {
                self.0.write_input(session_id, data)
            }
            fn resize<'a>(
                &'a self,
                session_id: &'a str,
                cols: u16,
                rows: u16,
            ) -> BoxFuture<'a, Result<(), String>> {
                self.0.resize(session_id, cols, rows)
            }
            fn signal<'a>(
                &'a self,
                session_id: &'a str,
                signal: TerminalSignal,
            ) -> BoxFuture<'a, Result<(), String>> {
                self.0.signal(session_id, signal)
            }
        }
        let backend = NoHubBackend(HubOwnedBackend::new(40, 8));
        backend.0.inner.publish(b"fallback path\r\n> ");
        let cache = ReferenceScreenCache::new();
        let peer_replay_before =
            ferryx_foundation::perf_counters::counter_value(Counter::ScreenPeerReplay);

        let snapshot = cache.read(&backend, SESSION).await.expect("fallback read");

        assert!(!snapshot.gap);
        assert!(snapshot.text.contains("fallback path"));
        assert!(
            ferryx_foundation::perf_counters::counter_value(Counter::ScreenPeerReplay)
                > peer_replay_before,
            "the fallback was not counted"
        );
    }

    /// The answer flow: a fresh read, a keystroke, then polls every 50 ms for up to 1.5 s until
    /// the form opens. On a legacy-owned session every one of those reads lands inside the
    /// throttle window of the read before it, and each must still show the pane as it is.
    #[tokio::test(start_paused = true)]
    async fn an_interactive_read_after_an_input_write_sees_the_new_screen_inside_the_throttle() {
        let backend = WholeHistoryBackend::new(50, 10);
        backend
            .inner
            .publish(b"Approve the command?\r\n> 1. Yes\r\n  2. No\r\n");
        let cache = ReferenceScreenCache::new();
        cache.read_passive(&backend, SESSION).await.expect("poll");
        let before = cache
            .read_passive(&backend, SESSION)
            .await
            .expect("whole answer arms the throttle");
        let before_answer = cache
            .read(&backend, SESSION)
            .await
            .expect("fresh read before the keystroke");
        assert_eq!(before_answer, before);

        backend
            .write_input(SESSION, b"\r\nanswered: yes\r\n$ ")
            .await
            .expect("keystroke");
        let mut seen = None;
        for poll in 1..=30 {
            let screen = cache
                .read(&backend, SESSION)
                .await
                .expect("poll after the keystroke");
            if screen.text.contains("answered: yes") {
                seen = Some((poll, screen));
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        let (poll, after) = seen.expect("the answer flow never saw its own keystroke within 1.5 s");
        assert_eq!(
            poll, 1,
            "the first read after the keystroke was served from the memo"
        );
        assert_ne!(after, before);
        assert_eq!(after, uncached(&backend.inner).await);
        // A passive poll right after is served the newer screen, not the pre-keystroke one.
        assert_eq!(
            cache
                .read_passive(&backend, SESSION)
                .await
                .expect("passive poll"),
            after
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_resize_inside_the_whole_history_throttle_forces_a_full_replay() {
        let backend = WholeHistoryBackend::new(40, 8);
        backend.inner.publish(b"before resize\r\n");
        let cache = ReferenceScreenCache::new();
        cache.read_passive(&backend, SESSION).await.expect("first");
        cache
            .read_passive(&backend, SESSION)
            .await
            .expect("whole answer arms the throttle");

        backend.inner.resize(30, 6);
        backend.inner.publish(b"after resize");
        let resized = cache
            .read_passive(&backend, SESSION)
            .await
            .expect("resized");

        assert_eq!(resized, uncached(&backend.inner).await);
        assert_eq!((resized.cols, resized.rows), (30, 6));
        assert_eq!(
            cache.mirrors_built(),
            2,
            "a new geometry must not be throttled"
        );
    }

    /// Mimics `daemon/server.rs`'s `Attach` response for a remote/legacy-peer session where an
    /// incremental `after_sequence = Some(end)` request falls back to a whole-history replay and
    /// sets a synthetic `ReplayGap { requested_after_sequence: end, available_from_sequence: start }`
    /// with `history_incomplete = false` and `start <= end`.
    struct SyntheticGapPeerBackend {
        inner: HubBackend,
    }

    impl SyntheticGapPeerBackend {
        fn new(cols: u16, rows: u16) -> Self {
            Self {
                inner: HubBackend::new(SESSION, cols, rows),
            }
        }
    }

    impl RemoteSessionBackend for SyntheticGapPeerBackend {
        fn list_sessions(&self) -> BoxFuture<'_, Vec<String>> {
            self.inner.list_sessions()
        }
        fn describe_session<'a>(
            &'a self,
            session_id: &'a str,
        ) -> BoxFuture<'a, Result<RemoteSessionDetails, String>> {
            self.inner.describe_session(session_id)
        }
        fn attach_with_sequence<'a>(
            &'a self,
            session_id: &'a str,
            after_sequence: Option<u64>,
        ) -> BoxFuture<'a, Result<SessionAttachment, String>> {
            let fut = self.inner.attach_with_sequence(session_id, None);
            Box::pin(async move {
                let mut att = fut.await?;
                if let Some(after) = after_sequence {
                    if let Some(start) = att.snapshot.history_start_sequence {
                        if start <= after {
                            att.snapshot.gap = Some(ferryx_terminal::ReplayGap {
                                requested_after_sequence: after,
                                available_from_sequence: start,
                            });
                            att.snapshot.history_incomplete = false;
                        }
                    }
                }
                Ok(att)
            })
        }
        fn write_input<'a>(
            &'a self,
            session_id: &'a str,
            data: &'a [u8],
        ) -> BoxFuture<'a, Result<(), String>> {
            self.inner.write_input(session_id, data)
        }
        fn resize<'a>(
            &'a self,
            session_id: &'a str,
            cols: u16,
            rows: u16,
        ) -> BoxFuture<'a, Result<(), String>> {
            RemoteSessionBackend::resize(&self.inner, session_id, cols, rows)
        }
        fn signal<'a>(
            &'a self,
            session_id: &'a str,
            signal: TerminalSignal,
        ) -> BoxFuture<'a, Result<(), String>> {
            self.inner.signal(session_id, signal)
        }
    }

    #[tokio::test(start_paused = true)]
    async fn synthetic_whole_replay_gap_on_remote_peer_does_not_storm_discontinuous() {
        let backend = SyntheticGapPeerBackend::new(80, 24);
        backend.inner.publish(b"initial prompt $ \r\n");

        let cache = ReferenceScreenCache::new();
        let first = cache.read_passive(&backend, SESSION).await.expect("first");
        assert!(first.text.contains("initial prompt $"));
        assert_eq!(cache.counted(Counter::ScreenDiscontinuous), 0);

        // Simulate 15 rapid polls (e.g. 10-15/sec from reference-chat) while output arrives on
        // a remote/peer session whose daemon returns a whole-history replay tagged with a
        // synthetic ReplayGap (requested_after_sequence == end, start <= end).
        for i in 1..=15 {
            backend
                .inner
                .publish(format!("stream line {i:02}\r\n").as_bytes());
            let _ = cache.read_passive(&backend, SESSION).await.expect("poll");
        }

        let discontinuous_delta = cache.counted(Counter::ScreenDiscontinuous);
        let full_delta = cache.counted(Counter::ScreenFull);
        assert_eq!(
            discontinuous_delta, 0,
            "synthetic whole-replay gap on a non-gapped remote peer must classify as Whole, not Discontinuous"
        );
        // Passive whole-history throttle collapses the 15 rapid polls instead of rebuilding the
        // full screen on every single call.
        assert!(
            full_delta <= 3,
            "expected throttled full snapshots, got {full_delta}"
        );
        assert!(
            cache.mirrors_built() <= 3,
            "expected throttled mirror rebuilds, got {}",
            cache.mirrors_built()
        );

        // After the throttle window passes, the latest line is reflected cleanly.
        tokio::time::advance(Duration::from_secs(2)).await;
        let latest = cache.read_passive(&backend, SESSION).await.expect("latest");
        assert!(latest.text.contains("stream line 15"), "{:?}", latest.text);
        assert_eq!(cache.counted(Counter::ScreenDiscontinuous), 0);
    }

    #[test]
    fn hub_screen_snapshot_incomplete_matches_empty_gapped_semantics() {
        let backend = HubOwnedBackend::new(80, 24);
        backend.hub.register_session(SESSION);
        backend.hub.record_initial_size(SESSION, 80, 24);
        backend
            .hub
            .publish(SESSION, b"before gap\r\n".to_vec())
            .expect("published");
        backend.hub.publish_gap(SESSION);
        let cache = ReferenceScreenCache::new();
        let screen = cache
            .hub_screen_snapshot(&backend, SESSION)
            .expect("hub snapshot");
        assert!(screen.gap, "gapped session must report gap=true");
        assert!(
            screen.text.is_empty(),
            "incomplete hub snapshot must return empty text like snapshot_reference_screen(..., None)"
        );
        assert!(!screen.truncated);
    }

    #[tokio::test]
    async fn screen_hub_serves_hub_owned_reads_even_when_grid_hub_is_none() {
        struct ScreenHubOnlyBackend(HubOwnedBackend);
        impl RemoteSessionBackend for ScreenHubOnlyBackend {
            fn list_sessions(&self) -> BoxFuture<'_, Vec<String>> {
                self.0.list_sessions()
            }
            fn grid_hub(&self, _session_id: &str) -> Option<std::sync::Arc<TerminalOutputHub>> {
                None
            }
            fn screen_hub(&self, session_id: &str) -> Option<std::sync::Arc<TerminalOutputHub>> {
                self.0.grid_hub(session_id)
            }
            fn describe_session<'a>(
                &'a self,
                session_id: &'a str,
            ) -> BoxFuture<'a, Result<RemoteSessionDetails, String>> {
                self.0.describe_session(session_id)
            }
            fn attach_with_sequence<'a>(
                &'a self,
                session_id: &'a str,
                after_sequence: Option<u64>,
            ) -> BoxFuture<'a, Result<SessionAttachment, String>> {
                self.0.attach_with_sequence(session_id, after_sequence)
            }
            fn write_input<'a>(
                &'a self,
                session_id: &'a str,
                data: &'a [u8],
            ) -> BoxFuture<'a, Result<(), String>> {
                self.0.write_input(session_id, data)
            }
            fn resize<'a>(
                &'a self,
                session_id: &'a str,
                cols: u16,
                rows: u16,
            ) -> BoxFuture<'a, Result<(), String>> {
                self.0.resize(session_id, cols, rows)
            }
            fn signal<'a>(
                &'a self,
                session_id: &'a str,
                signal: TerminalSignal,
            ) -> BoxFuture<'a, Result<(), String>> {
                self.0.signal(session_id, signal)
            }
        }

        let backend = ScreenHubOnlyBackend(HubOwnedBackend::new(80, 24));
        backend.0.hub.register_session(SESSION);
        backend.0.hub.record_initial_size(SESSION, 80, 24);
        backend
            .0
            .hub
            .publish(SESSION, b"ssh mirror frame\r\n> ".to_vec())
            .expect("published");
        let cache = ReferenceScreenCache::new();

        for _ in 0..5 {
            let snap = cache.read(&backend, SESSION).await.expect("mirror read");
            assert!(snap.text.contains("ssh mirror frame"), "{:?}", snap.text);
        }

        assert_eq!(backend.0.attaches(), 0);
        assert_eq!(cache.counted(Counter::ScreenMirror), 5);
        assert_eq!(cache.counted(Counter::ScreenPeerReplay), 0);
        assert_eq!(cache.counted(Counter::ScreenFull), 0);
        assert_eq!(cache.mirrors_built(), 0);
    }

    #[tokio::test]
    async fn empty_fallback_session_reuses_memo_until_first_output_arrives() {
        let backend = HubBackend::new(SESSION, 80, 24);
        let cache = ReferenceScreenCache::new();

        let first = cache.read_passive(&backend, SESSION).await.expect("first");
        assert!(first.text.is_empty());
        assert_eq!(cache.counted(Counter::ScreenFull), 1);
        assert_eq!(cache.mirrors_built(), 1);

        // Repeated reads while no output has arrived yet must not rebuild a fresh VT mirror.
        for _ in 0..5 {
            let repeat = cache.read_passive(&backend, SESSION).await.expect("repeat");
            assert_eq!(repeat, first);
        }
        assert_eq!(cache.counted(Counter::ScreenFull), 1);
        assert_eq!(cache.mirrors_built(), 1);

        // Once the first output arrives, the next read replays and sees it immediately.
        backend.publish(b"hello after empty\r\n");
        let after = cache.read_passive(&backend, SESSION).await.expect("after");
        assert!(after.text.contains("hello after empty"), "{:?}", after.text);
        assert_eq!(cache.counted(Counter::ScreenFull), 2);
        assert_eq!(cache.mirrors_built(), 2);
    }

    #[cfg(target_os = "linux")]
    fn process_cpu_ticks() -> u64 {
        let stat = std::fs::read_to_string("/proc/self/stat").expect("stat");
        let fields: Vec<&str> = stat
            .rsplit_once(')')
            .expect("comm")
            .1
            .split_whitespace()
            .collect();
        fields[11].parse::<u64>().expect("utime") + fields[12].parse::<u64>().expect("stime")
    }

    /// QA evidence for todo 25: process CPU for 100 screen reads of a busy pane, cached and not.
    #[tokio::test]
    #[cfg(target_os = "linux")]
    #[ignore = "measurement: run alone with --ignored --test-threads=1"]
    async fn measure_cpu_of_one_hundred_screen_reads() {
        let backend = HubBackend::new(SESSION, 120, 40);
        for line in 0..6_000 {
            backend.publish(
                format!("\x1b[3{}m{line:05} build output with some colour and width \u{2502} \u{d55c}\u{ae00}\x1b[0m\r\n", line % 8)
                    .as_bytes(),
            );
        }
        backend.publish(b"\x1b[?1049h\x1b[H\x1b[2JApprove the command?\r\n> 1. Yes\r\n  2. No");
        let history_bytes = backend
            .hub
            .subscribe_with_sequence(SESSION, None)
            .expect("attachment")
            .snapshot
            .history
            .len();
        let cache = ReferenceScreenCache::new();
        let expected = uncached(&backend).await;

        let started = process_cpu_ticks();
        let wall = Instant::now();
        for _ in 0..100 {
            assert_eq!(
                cache.read(&backend, SESSION).await.expect("cached read"),
                expected
            );
        }
        let cached_ticks = process_cpu_ticks() - started;
        let cached_wall = wall.elapsed();

        let started = process_cpu_ticks();
        for _ in 0..100 {
            assert_eq!(uncached(&backend).await, expected);
        }
        let uncached_ticks = process_cpu_ticks() - started;

        // SAFETY: sysconf has no preconditions.
        let hz = u64::try_from(unsafe { libc::sysconf(libc::_SC_CLK_TCK) }).expect("clock ticks");
        let cached_seconds = cached_ticks as f64 / hz as f64;
        println!(
            "L25_CPU {}",
            serde_json::json!({
                "reads": 100,
                "history_bytes": history_bytes,
                "clk_tck": hz,
                "cached_cpu_ticks": cached_ticks,
                "cached_cpu_seconds": cached_seconds,
                "cached_wall_ms": cached_wall.as_millis(),
                "terminals_built": cache.mirrors_built(),
                "uncached_cpu_ticks": uncached_ticks,
                "uncached_cpu_seconds": uncached_ticks as f64 / hz as f64,
                "screen": expected.text,
            })
        );
        assert_eq!(cache.mirrors_built(), 1);
        assert!(
            cached_seconds < 1.0,
            "100 cached reads took {cached_seconds}s of CPU"
        );
        assert!(
            expected.text.starts_with("Approve the command?"),
            "{:?}",
            expected.text
        );
    }
}
