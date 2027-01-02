//! Machine-only output admission. No producer waits for socket progress.
use super::{
    AttachmentSnapshot, HistoryRange, OutputChunk, ResizePoint, SessionAttachment,
    TerminalOutputHub,
};
use crate::screen_mirror::ScreenMirror;
use std::sync::Arc;
use tokio::sync::{mpsc, watch, OwnedSemaphorePermit, Semaphore};

pub const MACHINE_OUTPUT_BYTES: usize = 1024 * 1024;
/// Conservative allowance for OSC metadata, reset, and WebSocket header.
pub const MACHINE_FRAME_OVERHEAD: usize = 512;
/// Reserved for the initial attached JSON and other serialized socket controls.
pub const MACHINE_CONTROL_BYTES: usize = 16 * 1024;
const MAX_ENTRIES: usize = 1024;
/// RIS: what follows replaces the screen.
const RESET: &[u8] = b"\x1bc";
/// Room kept in a truncated replay for the terminal state its dropped prefix established.
const TAIL_PRELUDE_RESERVE: usize = 4 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum MachineOutputError {
    #[error("machine output budget exceeded")]
    Overflow,
    #[error("machine output closed")]
    Closed,
}

/// Keep this value alive until its encoded frame has been flushed or discarded.
/// Cloning payloads into another pending queue and dropping this guard is forbidden.
#[derive(Debug)]
pub struct ChargedOutput<T> {
    pub value: T,
    _charge: OwnedSemaphorePermit,
}

#[derive(Debug)]
pub struct MachineAttachment {
    pub snapshot: ChargedOutput<AttachmentSnapshot>,
    pub receiver: MachineReceiver,
    pub history_ranges: Vec<HistoryRange>,
    /// The whole replay, held back when it did not fit the budget. `snapshot` then carries
    /// only its newest tail behind a gap, and this is delivered later in budgeted chunks to a
    /// client that asks for it. It is never charged: it is not queued output.
    pub deferred: Option<DeferredHistory>,
    /// Whether `snapshot` is a contiguous resume delta (no gap) rather than a replay from the
    /// start. A contiguous delta is rendered only when `whole` was captured for it.
    contiguous_delta: bool,
    /// For a client that lacks output written at several sizes: the replay from the start, which
    /// takes the place of that output once it is rendered. Uncharged, like `deferred`.
    whole: Option<WholeReplay>,
}

#[derive(Debug)]
struct WholeReplay {
    history: Vec<u8>,
    ranges: Vec<HistoryRange>,
    start_sequence: Option<u64>,
}

impl MachineAttachment {
    /// A grid viewer is sent the current screen, never history. Its replay is released before
    /// the socket starts, so a session with a long history leaves the budget to the screen
    /// frame and to live output instead of closing the socket on the first charge.
    pub fn without_history(mut self) -> Self {
        self.snapshot.value.history = Vec::new();
        self.snapshot.value.gap = None;
        let charged = self.snapshot._charge.num_permits();
        drop(self.snapshot._charge.split(charged));
        self.deferred = None;
        self.whole = None;
        self
    }

    /// The wire names one size for a replay, but each part was written for the size the terminal
    /// had then, and a shell's redraw at another size erases rows above it. A replay from the
    /// start is therefore rendered part by part and sent as the resulting screen and scrollback.
    /// What a returning client lacks cannot be rendered without the screen it follows, so that
    /// client gets the whole replay, led by a reset. A replay that cannot be rendered stays as it is.
    pub fn at_session_size(mut self) -> Self {
        let snapshot = &self.snapshot.value;
        let whole = self.whole.take();
        if snapshot.history_start_sequence.is_none() || self.deferred.is_some() {
            return self;
        }
        let rendered = match &whole {
            // The frame of a gap already starts with the reset.
            Some(whole) => render_parts(&whole.history, &whole.ranges).map(|screen| {
                let reset = if snapshot.gap.is_none() { RESET } else { b"" };
                [reset, &screen].concat()
            }),
            None if self.contiguous_delta || !spans_sizes(&self.history_ranges) => return self,
            None => render_parts(&snapshot.history, &self.history_ranges),
        };
        let Some(history) = rendered else {
            return self;
        };
        let grown = history.len().saturating_sub(snapshot.history.len());
        let Ok(charge) = self.receiver.try_charge(grown) else {
            return self;
        };
        self.snapshot._charge.merge(charge);
        if let Some(whole) = whole {
            self.snapshot.value.history_start_sequence = whole.start_sequence;
        }
        self.history_ranges = vec![HistoryRange {
            start: 0,
            end: history.len(),
            ..self
                .history_ranges
                .pop()
                .expect("a replay of several sizes")
        }];
        self.snapshot.value.history = history;
        self
    }
}

/// Whether a part of the replay was written for another size than the terminal has at its end.
fn spans_sizes(ranges: &[HistoryRange]) -> bool {
    let size = |range: &HistoryRange| range.cols.zip(range.rows);
    let Some(end) = ranges.last().and_then(size) else {
        return false;
    };
    ranges
        .iter()
        .filter(|range| range.start < range.end)
        .any(|range| size(range).is_some_and(|size| size != end))
}

/// Whether a contiguous delta needs a rendered full replay instead of raw bytes.
/// Send a delta raw only when all of its written output was produced at the terminal's
/// end size, or all of it was produced at the single size in force at the client's cursor.
fn delta_needs_whole(ranges: &[HistoryRange], cursor_size: Option<(u16, u16)>) -> bool {
    if !spans_sizes(ranges) {
        return false;
    }
    let mut sizes = ranges
        .iter()
        .filter(|range| range.start < range.end)
        .filter_map(|range| range.cols.zip(range.rows));
    let Some(first) = sizes.next() else {
        return false;
    };
    sizes.any(|size| size != first) || cursor_size != Some(first)
}

fn size_at_sequence(ledger: &[ResizePoint], sequence: u64) -> Option<(u16, u16)> {
    ledger
        .iter()
        .rev()
        .find(|point| point.sequence <= sequence)
        .map(|point| (point.cols, point.rows))
}

fn render_parts(history: &[u8], ranges: &[HistoryRange]) -> Option<Vec<u8>> {
    if contains_image(history) {
        return None;
    }
    let (cols, rows) = ranges.iter().find_map(|range| range.cols.zip(range.rows))?;
    let mut screen = ScreenMirror::new(cols, rows)?;
    screen.set_grid_history_unlimited().ok()?;
    for range in ranges {
        if let Some((cols, rows)) = range.cols.zip(range.rows) {
            screen.resize(cols, rows);
        }
        screen.feed_replay(&history[range.start..range.end]);
    }
    screen.repaint()
}

/// Kitty and Sixel images have no text form, so output that draws one is not rendered to text.
pub fn contains_image(bytes: &[u8]) -> bool {
    let mut index = 0;
    while index + 2 < bytes.len() {
        if bytes[index] != 0x1b {
            index += 1;
            continue;
        }
        match bytes[index + 1] {
            b'_' if bytes[index + 2] == b'G' => return true,
            b'P' => {
                let mut cursor = index + 2;
                while cursor < bytes.len()
                    && (bytes[cursor].is_ascii_digit() || bytes[cursor] == b';')
                {
                    cursor += 1;
                }
                if bytes.get(cursor) == Some(&b'q') {
                    return true;
                }
                index = cursor;
                continue;
            }
            _ => {}
        }
        index += 1;
    }
    false
}

/// The full cleaned replay of an attach whose replay was over budget. It ends at the same
/// sequence as the tail sent in its place, so live output after it continues both.
#[derive(Debug)]
pub struct DeferredHistory {
    pub history: Vec<u8>,
    pub start_sequence: Option<u64>,
    pub end_sequence: Option<u64>,
}

#[derive(Debug)]
pub struct MachineReceiver {
    receiver: mpsc::Receiver<ChargedOutput<OutputChunk>>,
    status: watch::Receiver<Option<MachineOutputError>>,
    budget: Arc<Semaphore>,
    _controls: OwnedSemaphorePermit,
}

impl MachineReceiver {
    /// Clone before borrowing `recv`, and select this signal against EVERY write.
    /// `wait_for(|state| state.is_some())` also observes an already-fired overflow.
    pub fn termination(&self) -> watch::Receiver<Option<MachineOutputError>> {
        self.status.clone()
    }

    pub fn pending_bytes(&self) -> usize {
        MACHINE_OUTPUT_BYTES - self.budget.available_permits()
    }

    pub fn try_charge(&self, bytes: usize) -> Result<OwnedSemaphorePermit, MachineOutputError> {
        charge(&self.budget, bytes)
    }

    pub async fn recv(&mut self) -> Result<ChargedOutput<OutputChunk>, MachineOutputError> {
        if let Some(error) = *self.status.borrow() {
            self.receiver.close();
            while self.receiver.try_recv().is_ok() {}
            return Err(error);
        }
        tokio::select! {
            biased;
            changed = self.status.changed() => {
                let error = match changed {
                    Ok(()) => (*self.status.borrow()).unwrap_or(MachineOutputError::Closed),
                    Err(_) => MachineOutputError::Closed,
                };
                self.receiver.close();
                while self.receiver.try_recv().is_ok() {}
                Err(error)
            }
            output = self.receiver.recv() => output.ok_or(MachineOutputError::Closed),
        }
    }

    /// An already-queued chunk, without waiting: `Ok(None)` when nothing is queued. Like
    /// [`Self::recv`], a fired overflow or close wins over queued output.
    pub fn try_recv(&mut self) -> Result<Option<ChargedOutput<OutputChunk>>, MachineOutputError> {
        if let Some(error) = *self.status.borrow() {
            self.receiver.close();
            while self.receiver.try_recv().is_ok() {}
            return Err(error);
        }
        match self.receiver.try_recv() {
            Ok(output) => Ok(Some(output)),
            Err(mpsc::error::TryRecvError::Empty) => Ok(None),
            Err(mpsc::error::TryRecvError::Disconnected) => Err(MachineOutputError::Closed),
        }
    }
}

pub(super) struct MachineSender {
    sender: mpsc::Sender<ChargedOutput<OutputChunk>>,
    status: watch::Sender<Option<MachineOutputError>>,
    budget: Arc<Semaphore>,
}

fn charge(
    budget: &Arc<Semaphore>,
    bytes: usize,
) -> Result<OwnedSemaphorePermit, MachineOutputError> {
    let permits = u32::try_from(bytes).map_err(|_| MachineOutputError::Overflow)?;
    Arc::clone(budget)
        .try_acquire_many_owned(permits)
        .map_err(|_| MachineOutputError::Overflow)
}

impl MachineSender {
    pub(super) fn publish(&self, chunk: &OutputChunk) -> bool {
        if self.sender.is_closed() {
            return false;
        }
        let result = chunk
            .bytes
            .len()
            .checked_add(MACHINE_FRAME_OVERHEAD)
            .ok_or(MachineOutputError::Overflow)
            .and_then(|size| charge(&self.budget, size));
        match result {
            Ok(permit) => {
                let output = ChargedOutput {
                    value: chunk.clone(),
                    _charge: permit,
                };
                if self.sender.try_send(output).is_ok() {
                    return true;
                }
            }
            Err(MachineOutputError::Overflow) => {}
            Err(MachineOutputError::Closed) => return false,
        }
        self.status.send_replace(Some(MachineOutputError::Overflow));
        false
    }
}

impl Drop for MachineSender {
    fn drop(&mut self) {
        self.status.send_if_modified(|status| {
            if status.is_none() {
                *status = Some(MachineOutputError::Closed);
                true
            } else {
                false
            }
        });
    }
}

impl TerminalOutputHub {
    /// Atomic machine subscription plus replay. Missing session is `None`.
    /// A replay over the byte budget is never refused and never truncated silently: the
    /// snapshot carries its newest tail behind a replay gap, and the whole replay comes back
    /// in [`MachineAttachment::deferred`].
    /// Machine wire uses flat history; segmented Local/SSH snapshots are unchanged.
    pub fn subscribe_machine(
        &self,
        session_id: &str,
        after_sequence: Option<u64>,
    ) -> Option<Result<MachineAttachment, MachineOutputError>> {
        let session = self.sessions.read().get(session_id).cloned()?;
        let mut hub = session.write();
        let budget = Arc::new(Semaphore::new(MACHINE_OUTPUT_BYTES));
        let (sender, receiver) = mpsc::channel(MAX_ENTRIES);
        let (status_tx, status) = watch::channel(None);
        // Install before snapshot, under the same publisher lock.
        hub.machine_senders
            .retain(|sender| !sender.sender.is_closed());
        hub.machine_senders.push(MachineSender {
            sender,
            status: status_tx,
            budget: Arc::clone(&budget),
        });
        // One slice for the range walk; resizes keep their O(1) ring eviction.
        hub.resize_ledger.make_contiguous();
        let range_count = hub.resize_ledger.len().saturating_add(1);
        let range_capacity = range_count.next_power_of_two().max(4);
        let max_range_bytes = range_capacity.saturating_mul(std::mem::size_of::<HistoryRange>());
        let replay_overhead = 8 + MACHINE_FRAME_OVERHEAD + max_range_bytes;
        let replay = |after: Option<u64>| {
            let (history, history_ranges, history_start_sequence, history_end_sequence, gap) = hub
                .buffer
                .snapshot_after_ranges(after, hub.resize_ledger.as_slices().0);
            let gap = gap.or_else(|| {
                hub.replay_gap
                    .clone()
                    .filter(|gap| after.is_none_or(|after| after < gap.available_from_sequence - 1))
            });
            let mut replay = SessionAttachment {
                snapshot: AttachmentSnapshot {
                    session_id: session_id.to_owned(),
                    history_start_sequence,
                    history_end_sequence,
                    history,
                    history_segments: Vec::new(),
                    gap,
                    history_incomplete: hub.history_incomplete(),
                },
                // The shared replay boundary accepts a SessionAttachment; live machine
                // output still uses only the charged receiver installed above.
                receiver: hub.sender.subscribe(),
            };
            let history_ranges = super::clean_replay(&mut replay, history_ranges, after);
            (replay.snapshot, history_ranges)
        };
        let build = || {
            let controls = charge(&budget, MACHINE_CONTROL_BYTES)?;
            let payload = MACHINE_OUTPUT_BYTES
                .saturating_sub(MACHINE_CONTROL_BYTES)
                .saturating_sub(replay_overhead);
            let (mut snapshot, mut history_ranges) = replay(after_sequence);
            let mut deferred = None;
            let contiguous_delta = after_sequence.is_some() && snapshot.gap.is_none();
            let cursor_size = after_sequence
                .and_then(|after| size_at_sequence(hub.resize_ledger.as_slices().0, after));
            // The client holds the screen before this delta but not the sizes its parts were
            // written for ([`MachineAttachment::at_session_size`]).
            let whole = (contiguous_delta && delta_needs_whole(&history_ranges, cursor_size))
                .then(|| replay(None))
                .map(|(whole, ranges)| WholeReplay {
                    history: whole.history,
                    ranges,
                    start_sequence: whole.history_start_sequence,
                });
            if snapshot.history.len() > payload
                || whole
                    .as_ref()
                    .is_some_and(|whole| whole.history.len() > payload)
            {
                // A delta this large is no cheaper than a rebuild: hold back the full replay.
                if after_sequence.is_some() {
                    (snapshot, history_ranges) = replay(None);
                }
                // Cut out of output of several sizes, the newest part would erase its own rows.
                let screen = spans_sizes(&history_ranges)
                    .then(|| hub.screen_seed())
                    .flatten()
                    .filter(|seed| seed.bytes.len() <= payload);
                let (tail, tail_ranges) = match screen {
                    Some(seed) => {
                        let range = HistoryRange {
                            cols: Some(seed.cols),
                            rows: Some(seed.rows),
                            start: 0,
                            end: seed.bytes.len(),
                        };
                        (seed.bytes, vec![range])
                    }
                    None => newest_tail(&snapshot.history, &history_ranges, payload),
                };
                history_ranges = tail_ranges;
                deferred = Some(DeferredHistory {
                    history: std::mem::replace(&mut snapshot.history, tail),
                    start_sequence: snapshot.history_start_sequence,
                    end_sequence: snapshot.history_end_sequence,
                });
                // The gap makes every client reset before the tail instead of appending it.
                snapshot.gap = Some(super::ReplayGap {
                    requested_after_sequence: after_sequence.unwrap_or(0),
                    available_from_sequence: snapshot
                        .history_end_sequence
                        .unwrap_or_else(|| hub.buffer.next_sequence()),
                });
            }
            // Charge the actual outgoing history, including retained prelude bytes,
            // after cleanup has remapped the ranges. Never estimate from raw ring chunks.
            let permit = charge(
                &budget,
                snapshot.history.len().saturating_add(replay_overhead),
            )?;
            Ok(MachineAttachment {
                snapshot: ChargedOutput {
                    value: snapshot,
                    _charge: permit,
                },
                receiver: MachineReceiver {
                    receiver,
                    status,
                    budget: Arc::clone(&budget),
                    _controls: controls,
                },
                history_ranges,
                deferred,
                contiguous_delta,
                whole,
            })
        };
        let result = build();
        if result.is_err() {
            hub.machine_senders.pop();
        } else {
            hub.subscribed = true;
            if hub.ended {
                drop(hub);
                self.remove_ended_session(session_id);
            }
        }
        Some(result)
    }
}

/// The newest part of a full replay that fits `payload` bytes, led by the terminal state the
/// dropped prefix established, with `ranges` remapped onto it.
///
/// The cut never splits a UTF-8 character, a control string or, where it can be avoided, a chunked
/// image ([`super::vt_stream::replay_cut`]). A prelude too large for its reserve is
/// dropped: the client resets before the tail and the deferred history restores the state.
fn newest_tail(
    history: &[u8],
    ranges: &[HistoryRange],
    payload: usize,
) -> (Vec<u8>, Vec<HistoryRange>) {
    let earliest = history
        .len()
        .saturating_sub(payload.saturating_sub(TAIL_PRELUDE_RESERVE));
    let super::vt_stream::ReplayCut {
        at: cut,
        reopen_string,
    } = super::vt_stream::replay_cut(history, earliest);
    let mut recorder = super::vt_state::TerminalStateRecorder::new();
    recorder.observe(&history[..cut]);
    let mut tail = recorder.prelude().encode();
    if tail.len() > TAIL_PRELUDE_RESERVE {
        tail.clear();
    }
    if let Some(introducer) = reopen_string {
        // Live output continues this string: reopen it, or its payload is drawn as text.
        tail.extend_from_slice(&[0x1b, introducer]);
    }
    let prelude = tail.len();
    tail.extend_from_slice(&history[cut..]);
    let mut tail_ranges: Vec<HistoryRange> = ranges
        .iter()
        .filter(|range| range.end > cut)
        .map(|range| HistoryRange {
            start: range.start.max(cut) - cut + prelude,
            end: range.end - cut + prelude,
            ..*range
        })
        .collect();
    if let Some(first) = tail_ranges.first_mut() {
        first.start = 0;
    }
    (tail, tail_ranges)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn machine_try_recv_drains_queued_output_until_overflow_or_close() {
        let hub = TerminalOutputHub::new(4096);
        hub.register_session("drain");
        let mut attachment = hub
            .subscribe_machine("drain", None)
            .expect("session exists")
            .expect("attach admitted");
        let receiver = &mut attachment.receiver;
        assert!(receiver.try_recv().expect("open").is_none());
        hub.publish("drain", b"one".to_vec());
        hub.publish("drain", b"two".to_vec());
        let first = receiver.try_recv().expect("open").expect("queued");
        let second = receiver.try_recv().expect("open").expect("queued");
        assert_eq!(first.value.bytes.as_ref(), b"one");
        assert_eq!(second.value.bytes.as_ref(), b"two");
        assert!(receiver.try_recv().expect("open").is_none());

        // A close wins over output still queued, exactly as `recv` reports it.
        hub.publish("drain", b"three".to_vec());
        hub.remove_session("drain");
        assert_eq!(
            receiver.try_recv().expect_err("closed"),
            MachineOutputError::Closed
        );
    }

    /// What bash writes when its terminal goes from 62 to 45 columns and back: at 45 its prompt
    /// takes two rows, so it starts one row up.
    #[test]
    fn a_replay_written_at_several_sizes_keeps_the_rows_above_the_prompt() {
        const PROMPT: &str = "root@ab8b19fe38c1:~/project/.ferryx-worktrees/project/third# ";
        let hub = TerminalOutputHub::new(64 * 1024);
        hub.register_session("sizes");
        hub.record_initial_size("sizes", 62, 40);
        let held = hub.publish("sizes", PROMPT.as_bytes().to_vec()).unwrap();
        for word in ["first", "second", "third"] {
            let ran = format!("echo {word}\r\n{word}\r\n\r\n{PROMPT}");
            hub.publish("sizes", ran.into_bytes());
            hub.record_resize("sizes", 45, 20);
            hub.publish("sizes", format!("\r\x1b[K\r{PROMPT}").into_bytes());
            let redrawn = format!("\r\x1b[K\r\x1b[A\x1b[K\r{PROMPT}");
            for (cols, rows) in [(45, 24), (62, 40)] {
                hub.record_resize("sizes", cols, rows);
                hub.publish("sizes", redrawn.clone().into_bytes());
            }
        }
        for after in [None, Some(held.sequence)] {
            let attachment = hub
                .subscribe_machine("sizes", after)
                .expect("session exists")
                .expect("attach admitted")
                .at_session_size();
            let mut client = ScreenMirror::new(62, 40).unwrap();
            client.feed(PROMPT.as_bytes());
            if after.is_none() {
                client.feed(RESET);
            }
            client.feed(&attachment.snapshot.value.history);
            let shown = client.visible_rows().unwrap().into_screen().text;
            for word in ["first", "second", "third"] {
                assert!(
                    shown.lines().any(|line| line.trim_end() == word),
                    "after {after:?}, {word} is missing: {shown}"
                );
            }
        }
    }

    fn attach(hub: &TerminalOutputHub, session: &str, after: Option<u64>) -> MachineAttachment {
        hub.subscribe_machine(session, after)
            .expect("session exists")
            .expect("attach admitted")
            .at_session_size()
    }

    /// Another device had the terminal while this one was away and gave it back at the same size.
    fn given_back(hub: &TerminalOutputHub, session: &str, ran: &str) {
        hub.record_resize(session, 45, 20);
        hub.publish(session, ran.as_bytes().to_vec());
        hub.record_resize(session, 62, 40);
        hub.publish(session, b"$ ".to_vec());
    }

    #[test]
    fn a_catch_up_over_several_sizes_brings_the_whole_history() {
        let hub = TerminalOutputHub::new(256 * 1024);
        hub.register_session("long");
        hub.record_initial_size("long", 62, 40);
        let lines: String = (0..4000).map(|line| format!("line {line}\r\n")).collect();
        // In parts, as a shell writes: a chunk near the size of the ring would leave a gap.
        let held = (lines.as_bytes().chunks(4096))
            .map(|part| hub.publish("long", part.to_vec()).unwrap())
            .last()
            .unwrap();
        given_back(&hub, "long", "after\r\n");
        let attachment = attach(&hub, "long", Some(held.sequence));
        let snapshot = &attachment.snapshot.value;
        assert!(snapshot.history.starts_with(RESET));
        assert!(snapshot.gap.is_none() && attachment.deferred.is_none());
        assert_eq!(snapshot.history_start_sequence, Some(1));
        assert!(attachment.receiver.pending_bytes() >= snapshot.history.len());
        let mut client = ScreenMirror::new(62, 40).unwrap();
        client.set_grid_history_unlimited().unwrap();
        client.feed(lines.as_bytes());
        client.feed(&snapshot.history);
        assert_eq!(client.grid_history_rows().unwrap(), 4001 - 39);
        let shown = client.visible_rows().unwrap().into_screen().text;
        assert!(shown.trim_end().ends_with("line 3999\nafter\n$"), "{shown}");
    }

    /// The screen alone is sent, and the client can ask for the rest.
    #[test]
    fn a_catch_up_over_several_sizes_past_the_budget_offers_the_history() {
        let hub = TerminalOutputHub::new(4 * MACHINE_OUTPUT_BYTES);
        hub.register_session("huge");
        hub.record_initial_size("huge", 62, 40);
        let line = format!("{}\r\n", "x".repeat(500));
        let held = (0..40)
            .map(|_| hub.publish("huge", line.repeat(100).into_bytes()).unwrap())
            .last()
            .unwrap();
        let prompt = format!("{}# ", "p".repeat(58));
        let redraw = format!("\r\x1b[K\r\x1b[A\x1b[K\r{prompt}");
        hub.publish("huge", format!("after\r\n\r\n{prompt}").into_bytes());
        for (cols, rows) in [(45, 20), (62, 40)] {
            hub.record_resize("huge", cols, rows);
            hub.publish("huge", redraw.clone().into_bytes());
        }
        let attachment = attach(&hub, "huge", Some(held.sequence));
        assert!(attachment.snapshot.value.gap.is_some());
        assert!(attachment.deferred.unwrap().history.len() > MACHINE_OUTPUT_BYTES);
        let mut client = ScreenMirror::new(62, 40).unwrap();
        client.feed(&attachment.snapshot.value.history);
        let shown = client.visible_rows().unwrap().into_screen().text;
        let end = format!("after\n{}", prompt.trim_end());
        assert!(shown.trim_end().ends_with(&end), "{shown}");
    }

    /// Neither an image nor a full-screen program can be put into text: what the client holds stays,
    /// and the output follows it as it was written.
    #[test]
    fn a_catch_up_that_cannot_be_rendered_follows_what_the_client_holds() {
        let image = "before-0\r\n\x1b_Ga=T,f=32,s=1,v=1;AAAAAA==\x1b\\\r\nbefore-1\r\n";
        for (held, ran) in [
            (image, "after-1\r\n"),
            ("before-0\r\n", "\x1b[?1049hafter-1"),
        ] {
            let hub = TerminalOutputHub::new(64 * 1024);
            hub.register_session("drawn");
            hub.record_initial_size("drawn", 62, 40);
            let end = hub.publish("drawn", held.as_bytes().to_vec()).unwrap();
            given_back(&hub, "drawn", ran);
            let attachment = attach(&hub, "drawn", Some(end.sequence));
            let delta = format!("{ran}$ ");
            assert_eq!(attachment.snapshot.value.history, delta.as_bytes());
            let full = attach(&hub, "drawn", None);
            assert_eq!(
                full.snapshot.value.history,
                format!("{held}{delta}").as_bytes()
            );
        }
    }

    #[test]
    fn a_resume_after_a_trailing_resize_without_new_output_sends_only_the_delta() {
        for (name, capacity, chunk_bytes, prior_chunks) in [
            ("trailing-small", 64 * 1024, 1024usize, 1usize),
            ("trailing-big", 2 * MACHINE_OUTPUT_BYTES, 64 * 1024, 17usize),
        ] {
            let hub = TerminalOutputHub::new(capacity);
            hub.register_session(name);
            hub.record_initial_size(name, 80, 24);
            hub.record_resize(name, 103, 37);
            for _ in 0..prior_chunks {
                hub.publish(name, vec![b'x'; chunk_bytes]);
            }
            let before = hub
                .publish(name, b"BEFORE_CURSOR".to_vec())
                .expect("publish before")
                .sequence;
            hub.publish(name, b"DELTA_SUFFIX".to_vec())
                .expect("publish suffix");
            // Controller disconnect restores desktop geometry with no output at the new size.
            hub.record_resize(name, 80, 24);
            let attachment = attach(&hub, name, Some(before));
            assert!(
                attachment.snapshot.value.gap.is_none(),
                "{name}: contiguous delta must not fabricate a gap"
            );
            assert!(attachment.deferred.is_none());
            assert_eq!(attachment.snapshot.value.history, b"DELTA_SUFFIX");
        }
    }

    #[test]
    fn a_gap_replay_across_sizes_ends_with_the_newest_output() {
        const PROMPT: &str = "root@ab8b19fe38c1:~/project/.ferryx-worktrees/project/third# ";
        let hub = TerminalOutputHub::new(64 * 1024);
        hub.register_session("gap-sizes");
        hub.record_initial_size("gap-sizes", 62, 40);
        hub.publish(
            "gap-sizes",
            format!("{PROMPT}echo kept\r\nkept\r\n\r\n{PROMPT}").into_bytes(),
        );
        hub.record_resize("gap-sizes", 45, 20);
        hub.publish("gap-sizes", format!("\r\x1b[K\r{PROMPT}").into_bytes());
        hub.record_resize("gap-sizes", 101, 31);
        hub.publish_gap("gap-sizes").expect("publish gap");
        hub.publish("gap-sizes", b"AFTER_GAP".to_vec())
            .expect("publish after gap");
        let attachment = attach(&hub, "gap-sizes", Some(0));
        assert!(attachment.snapshot.value.gap.is_some());
        // Rendered replays end with the formatter's closing SGR reset, which draws nothing.
        let rendered = attachment
            .snapshot
            .value
            .history
            .strip_suffix(b"\x1b[0m")
            .unwrap_or(attachment.snapshot.value.history.as_slice());
        assert!(
            rendered.ends_with(b"AFTER_GAP"),
            "gap replay must end with the newest output"
        );
        let mut client = ScreenMirror::new(101, 31).unwrap();
        client.feed(&attachment.snapshot.value.history);
        let shown = client.visible_rows().unwrap().into_screen().text;
        assert!(
            shown.lines().any(|line| line.trim_end() == "kept"),
            "earlier output lost: {shown}"
        );
        assert!(
            shown.lines().any(|line| line.trim_end() == "AFTER_GAP"),
            "newest output lost: {shown}"
        );

        // Over-budget gap replay across sizes uses the screen seed and still ends with the
        // newest output without a redundant trailing cursor move.
        let big = TerminalOutputHub::new(4 * MACHINE_OUTPUT_BYTES);
        big.register_session("gap-sizes-big");
        big.record_initial_size("gap-sizes-big", 80, 24);
        big.record_resize("gap-sizes-big", 103, 37);
        let line = format!("{}\r\n", "x".repeat(500));
        for _ in 0..40 {
            big.publish("gap-sizes-big", line.repeat(60).into_bytes());
        }
        big.record_resize("gap-sizes-big", 80, 24);
        big.publish_gap("gap-sizes-big").expect("publish big gap");
        big.publish("gap-sizes-big", b"AFTER_GAP_BIG".to_vec())
            .expect("publish after big gap");
        let attachment = attach(&big, "gap-sizes-big", Some(0));
        assert!(attachment.snapshot.value.gap.is_some());
        assert!(attachment.deferred.is_some());
        // Rendered replays end with the formatter's closing SGR reset, which draws nothing.
        let rendered = attachment
            .snapshot
            .value
            .history
            .strip_suffix(b"\x1b[0m")
            .unwrap_or(attachment.snapshot.value.history.as_slice());
        assert!(
            rendered.ends_with(b"AFTER_GAP_BIG"),
            "over-budget gap replay must end with the newest output"
        );
    }

    #[test]
    fn a_full_replay_written_only_at_an_old_size_is_rendered_at_that_size() {
        let hub = TerminalOutputHub::new(64 * 1024);
        hub.register_session("old-only");
        hub.record_initial_size("old-only", 45, 20);
        let line = "a".repeat(60);
        let output = format!("kept\r\n{line}\r\x1b[A\x1b[K{line}");
        hub.publish("old-only", output.as_bytes().to_vec());
        hub.record_resize("old-only", 80, 24);
        let attachment = attach(&hub, "old-only", None);
        assert_ne!(
            attachment.snapshot.value.history,
            output.as_bytes(),
            "output written at 45 columns must be rendered before sending at 80"
        );
        let mut client = ScreenMirror::new(80, 24).unwrap();
        client.feed(&attachment.snapshot.value.history);
        let shown = client.visible_rows().unwrap().into_screen().text;
        assert!(
            shown.lines().any(|row| row.trim_end() == "kept"),
            "kept row erased at 80 columns: {shown}"
        );
        assert!(
            shown.lines().any(|row| row.trim_end() == line),
            "redrawn line missing: {shown}"
        );
    }

    #[test]
    fn a_resume_delta_at_one_size_renders_only_when_it_differs_from_cursor_and_end() {
        let hub = TerminalOutputHub::new(64 * 1024);
        hub.register_session("delta-one");
        hub.record_initial_size("delta-one", 80, 24);
        let held = hub.publish("delta-one", b"kept\r\n".to_vec()).unwrap();
        hub.record_resize("delta-one", 45, 20);
        let line = "b".repeat(60);
        let at_45 = hub
            .publish(
                "delta-one",
                format!("{line}\r\x1b[A\x1b[K{line}").into_bytes(),
            )
            .unwrap();
        hub.record_resize("delta-one", 80, 24);

        // Cursor was at 80x24, delta was written only at 45x20, and the end size is 80x24:
        // sending the delta raw would erase "kept" at 80 columns.
        let attachment = attach(&hub, "delta-one", Some(held.sequence));
        assert!(attachment.snapshot.value.gap.is_none());
        assert!(attachment.snapshot.value.history.starts_with(RESET));
        let mut client = ScreenMirror::new(80, 24).unwrap();
        client.feed(b"kept\r\n");
        client.feed(&attachment.snapshot.value.history);
        let shown = client.visible_rows().unwrap().into_screen().text;
        assert!(
            shown.lines().any(|row| row.trim_end() == "kept"),
            "kept row erased by single-size delta: {shown}"
        );
        assert!(
            shown.lines().any(|row| row.trim_end() == line),
            "redrawn line missing: {shown}"
        );

        // Cursor was at 45x20, but the entire delta was written at the 80x24 end size: send raw.
        hub.publish("delta-one", b"\r\nat-end".to_vec()).unwrap();
        let at_end = attach(&hub, "delta-one", Some(at_45.sequence));
        assert!(at_end.snapshot.value.gap.is_none());
        assert_eq!(at_end.snapshot.value.history, b"\r\nat-end");
    }

    #[test]
    fn an_alternate_screen_open_at_resize_and_closed_after_still_renders() {
        let hub = TerminalOutputHub::new(64 * 1024);
        hub.register_session("alt-resize");
        hub.record_initial_size("alt-resize", 62, 40);
        let held = hub.publish("alt-resize", b"kept\r\n".to_vec()).unwrap();
        hub.record_resize("alt-resize", 45, 20);
        let line = "c".repeat(60);
        hub.publish(
            "alt-resize",
            format!("{line}\r\x1b[A\x1b[K{line}\r\n\x1b[?1049hpage-in-less").into_bytes(),
        );
        hub.record_resize("alt-resize", 62, 40);
        hub.publish("alt-resize", b"redrawn-in-less\x1b[?1049l$ ".to_vec());

        for after in [None, Some(held.sequence)] {
            let attachment = attach(&hub, "alt-resize", after);
            if after.is_some() {
                assert!(attachment.snapshot.value.history.starts_with(RESET));
            }
            let mut client = ScreenMirror::new(62, 40).unwrap();
            if after.is_some() {
                client.feed(b"kept\r\n");
            }
            client.feed(&attachment.snapshot.value.history);
            let shown = client.visible_rows().unwrap().into_screen().text;
            assert!(
                shown.lines().any(|row| row.trim_end() == "kept"),
                "after {after:?}, kept row erased: {shown}"
            );
            assert!(
                shown.lines().any(|row| row.trim_end() == line),
                "after {after:?}, redrawn line missing: {shown}"
            );
            assert!(
                shown.lines().any(|row| row.trim_end() == "$"),
                "after {after:?}, prompt missing: {shown}"
            );
            assert!(!shown.contains("page-in-less"), "{shown}");
            assert!(!shown.contains("redrawn-in-less"), "{shown}");
        }
    }

    #[test]
    fn machine_full_replay_strips_device_queries_and_remaps_ranges() {
        let hub = TerminalOutputHub::new(4096);
        hub.register_session("full");
        hub.publish("full", b"first\x1b[5n\x1b]11;?\x07".to_vec());
        hub.record_resize("full", 120, 40);
        hub.publish("full", b"second\x1b[c\x1b[6n\x1b[?6n\x1b[1;1R".to_vec());
        let attachment = hub
            .subscribe_machine("full", None)
            .expect("session exists")
            .expect("attach admitted");
        assert_eq!(
            attachment.snapshot.value.history,
            b"firstsecond\x1b[6n\x1b[?6n\x1b[1;1R"
        );
        assert_eq!(attachment.history_ranges.len(), 2);
        let history = &attachment.snapshot.value.history;
        let first = &attachment.history_ranges[0];
        let second = &attachment.history_ranges[1];
        assert_eq!(&history[first.start..first.end], b"first");
        assert_eq!(
            &history[second.start..second.end],
            b"second\x1b[6n\x1b[?6n\x1b[1;1R"
        );
        assert_eq!((second.cols, second.rows), (Some(120), Some(40)));
    }

    #[test]
    fn machine_delta_replay_preserves_utf8_boundary_even_with_gap() {
        let hub = TerminalOutputHub::new(4096);
        hub.register_session("delta");
        let lead = hub
            .publish("delta", vec![0xe2])
            .expect("publish lead")
            .sequence;
        let tail = b"\x82\xac\x1b[5n";
        hub.publish("delta", tail.to_vec());
        // A cursor older than the retained head still classifies as a delta.
        for after in [lead, 0] {
            if after == 0 {
                let session = hub
                    .sessions
                    .read()
                    .get("delta")
                    .cloned()
                    .expect("session exists");
                session.write().replay_gap = Some(super::super::ReplayGap {
                    requested_after_sequence: 0,
                    available_from_sequence: 2,
                });
            }
            let attachment = hub
                .subscribe_machine("delta", Some(after))
                .expect("session exists")
                .expect("attach admitted");
            if after == lead {
                assert_eq!(attachment.snapshot.value.history, tail);
                let mut joined = vec![0xe2];
                joined.extend_from_slice(&attachment.snapshot.value.history[..2]);
                assert_eq!(String::from_utf8(joined).expect("valid UTF-8"), "\u{20ac}");
            } else {
                assert!(attachment.snapshot.value.gap.is_some());
                assert_eq!(attachment.snapshot.value.history, b"\xe2\x82\xac\x1b[5n");
            }
        }
    }

    #[test]
    fn machine_replay_admission_uses_post_clean_size_at_the_byte_cap() {
        let overhead = MACHINE_CONTROL_BYTES
            + 8
            + MACHINE_FRAME_OVERHEAD
            + 4 * std::mem::size_of::<HistoryRange>();
        let payload_limit = MACHINE_OUTPUT_BYTES - overhead;
        let hub = TerminalOutputHub::new(2 * MACHINE_OUTPUT_BYTES);
        hub.register_session("fits");
        let mut raw = vec![b'x'; payload_limit];
        raw.extend_from_slice(&b"\x1b[5n".repeat(8192));
        assert!(raw.len() > MACHINE_OUTPUT_BYTES);
        hub.publish("fits", raw);
        let attachment = hub
            .subscribe_machine("fits", None)
            .expect("session exists")
            .expect("cleaned replay fits exactly");
        assert_eq!(attachment.snapshot.value.history, vec![b'x'; payload_limit]);
        assert_eq!(attachment.receiver.pending_bytes(), MACHINE_OUTPUT_BYTES);
        assert_eq!(
            attachment
                .receiver
                .try_charge(1)
                .expect_err("cap exhausted"),
            MachineOutputError::Overflow
        );
        // A grid viewer gives the replay back, so its first screen fits.
        let attachment = attachment.without_history();
        assert!(attachment.snapshot.value.history.is_empty());
        assert_eq!(attachment.receiver.pending_bytes(), MACHINE_CONTROL_BYTES);

        hub.register_session("oversize");
        // Bracketed paste and red text are set once, in the first line, long before the tail.
        hub.publish("oversize", b"\x1b[?2004h\x1b[31mfirst\r\n".to_vec());
        let line = |index: usize| format!("line-{index:05}-{}\r\n", "y".repeat(290));
        for index in 0..4000 {
            hub.publish("oversize", line(index).into_bytes());
        }
        let attachment = hub
            .subscribe_machine("oversize", None)
            .expect("session exists")
            .expect("an over-budget replay is admitted, never refused");
        let deferred = attachment.deferred.as_ref().expect("full replay held back");
        assert!(deferred.history.len() > payload_limit);
        assert!(deferred
            .history
            .starts_with(b"\x1b[?2004h\x1b[31mfirst\r\n"));
        assert!(deferred.history.ends_with(line(3999).as_bytes()));
        let tail = &attachment.snapshot.value;
        assert!(tail.gap.is_some(), "the client must reset before the tail");
        assert_eq!(deferred.end_sequence, tail.history_end_sequence);
        assert!(tail.history.len() <= payload_limit);
        assert!(tail.history.ends_with(line(3999).as_bytes()));
        // The dropped prefix's modes lead the tail, which starts on a whole line.
        let body = tail
            .history
            .windows(5)
            .position(|window| window == b"line-")
            .expect("tail carries lines");
        let prelude = &tail.history[..body];
        assert!(prelude.windows(8).any(|window| window == b"\x1b[?2004h"));
        assert!(prelude.windows(5).any(|window| window == b"\x1b[31m"));
        assert!(deferred.history.ends_with(&tail.history[body..]));
        assert_eq!(
            attachment.receiver.pending_bytes(),
            tail.history.len() + overhead
        );
        let session = hub
            .sessions
            .read()
            .get("oversize")
            .cloned()
            .expect("session exists");
        assert_eq!(session.read().machine_senders.len(), 1);

        // A cursor whose delta is itself over budget gets the same rebuild, not a refusal.
        let delta = hub
            .subscribe_machine("oversize", Some(1))
            .expect("session exists")
            .expect("an over-budget delta is admitted");
        let rebuilt = delta.deferred.expect("full replay held back");
        assert!(rebuilt.history.starts_with(b"\x1b[?2004h\x1b[31mfirst\r\n"));
        let gap = delta.snapshot.value.gap.expect("reset before the tail");
        assert_eq!(gap.requested_after_sequence, 1);
    }

    #[test]
    fn machine_replay_over_budget_from_retained_history_defers_it() {
        let hub = TerminalOutputHub::new_with_retention(
            1024,
            super::super::retained_history::RetentionBudget::from_text_capacity(
                2 * MACHINE_OUTPUT_BYTES,
            ),
        );
        hub.register_session("retained");
        hub.publish("retained", vec![b'x'; MACHINE_OUTPUT_BYTES]);
        hub.publish("retained", b"tail\x1b[5n".to_vec());
        let attachment = hub
            .subscribe_machine("retained", None)
            .expect("session exists")
            .expect("retained replay over the cap is admitted");
        let deferred = attachment.deferred.expect("full replay held back");
        let mut expected = vec![b'x'; MACHINE_OUTPUT_BYTES];
        expected.extend_from_slice(b"tail");
        assert_eq!(deferred.history, expected, "queries are cleaned from it");
        let tail = attachment.snapshot.value;
        assert!(tail.gap.is_some());
        assert!(!tail.history.is_empty());
        assert!(tail.history.len() < MACHINE_OUTPUT_BYTES - MACHINE_CONTROL_BYTES);
        assert!(tail.history.ends_with(b"xtail"));
    }

    #[test]
    fn machine_cursor_far_behind_attaches_from_the_fitting_tail_with_a_gap() {
        const CHUNK: usize = 64 * 1024;
        let hub = TerminalOutputHub::new(4 * MACHINE_OUTPUT_BYTES);
        hub.register_session("behind");
        let cursor = hub
            .publish("behind", b"seen".to_vec())
            .expect("publish cursor")
            .sequence;
        let mut last = cursor;
        for index in 0..40u8 {
            last = hub
                .publish("behind", vec![b'a' + index % 26; CHUNK])
                .expect("publish backlog")
                .sequence;
        }
        let mut attachment = hub
            .subscribe_machine("behind", Some(cursor))
            .expect("session exists")
            .expect("a cursor more than the budget behind still attaches");
        let snapshot = &attachment.snapshot.value;
        assert_eq!(snapshot.history_end_sequence, Some(last));
        assert!(snapshot.history.len() + MACHINE_CONTROL_BYTES <= MACHINE_OUTPUT_BYTES);
        assert!(snapshot.history.ends_with(&vec![b'a' + 39 % 26; CHUNK / 2]));
        let gap = snapshot
            .gap
            .as_ref()
            .expect("the client resets before the tail");
        assert_eq!(gap.requested_after_sequence, cursor);
        assert!(attachment.receiver.pending_bytes() <= MACHINE_OUTPUT_BYTES);
        let deferred = attachment
            .deferred
            .take()
            .expect("skipped backlog held back");
        assert!(deferred.history.starts_with(b"seen"));
        assert_eq!(deferred.end_sequence, Some(last));
        drop(attachment.snapshot);
        hub.publish("behind", b"live".to_vec());
        let live = attachment
            .receiver
            .try_recv()
            .expect("open")
            .expect("live output after the degraded replay");
        assert_eq!(live.value.bytes.as_ref(), b"live");
    }

    #[test]
    fn a_tail_that_would_start_inside_an_image_starts_after_it() {
        let hub = TerminalOutputHub::new(4 * MACHINE_OUTPUT_BYTES);
        hub.register_session("image");
        hub.publish("image", b"\x1b_Ga=T,f=100;".to_vec());
        for _ in 0..24 {
            hub.publish("image", vec![b'A'; 64 * 1024]);
        }
        hub.publish("image", b"\x1b\\after\r\n".to_vec());
        let attachment = hub
            .subscribe_machine("image", None)
            .expect("session exists")
            .expect("attach admitted");
        assert_eq!(attachment.snapshot.value.history, b"after\r\n");
        let deferred = attachment.deferred.expect("the image is held back whole");
        assert!(deferred.history.starts_with(b"\x1b_Ga=T,f=100;AAAA"));
    }

    #[test]
    fn retained_output_fills_a_gap_only_from_its_start_and_without_an_image() {
        let missing = super::super::misses_output;
        assert!(!missing(10, Some(1), b"text"));
        assert!(!missing(10, Some(11), b"text"));
        assert!(missing(10, Some(12), b"text"));
        assert!(missing(10, None, b"text"));
        // The text between an old image and the newest lines may be gone.
        assert!(missing(10, Some(1), b"\x1b_Ga=T;AAAA\x1b\\text"));
    }

    #[test]
    fn contains_image_detects_parameterized_sixel_without_matching_dcs_queries() {
        assert!(contains_image(b"\x1b_Ga=T;AAAA\x1b\\"));
        assert!(contains_image(b"\x1bPq#0;2;0;0;0\x1b\\"));
        assert!(contains_image(b"before\x1bP0;1;0q#0;2;0;0;0\x1b\\after"));
        assert!(contains_image(b"\x1bP0;1\x1b_Ga=T;AAAA\x1b\\"));
        assert!(!contains_image(b"\x1bP$qm\x1b\\"));
        assert!(!contains_image(b"\x1bP+q544e\x1b\\"));
        assert!(!contains_image(b"\x1bP0;1"));
        assert!(!contains_image(b"plain text"));
    }
}
