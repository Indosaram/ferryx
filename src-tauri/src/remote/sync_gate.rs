//! Canonical sync cursor and bounded out-of-order history/delta gate for
//! remote terminal viewers.
//!
//! Every viewer cursor binds the daemon run `epoch`, the output `seq`, and the
//! scrollback `numbering` generation. When a snapshot is pending, live deltas
//! are buffered inside strict frame, byte, and wait-time bounds so a missing
//! snapshot can never grow memory unboundedly. Once a snapshot is applied,
//! buffered deltas strictly after the snapshot cursor flush in ascending `seq`
//! order, emitting `terminal_wire::ReplayGap` if a real sequence gap exists.

use bytes::Bytes;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use crate::remote::terminal_wire::ReplayGap;

/// Maximum number of live deltas held while awaiting a snapshot.
pub const MAX_BUFFERED_FRAMES: usize = 4096;
/// Maximum total bytes of live deltas held while awaiting a snapshot (`8 MiB`).
pub const MAX_BUFFERED_BYTES: usize = 8 * 1024 * 1024;
/// Maximum time to wait for a pending snapshot before forcing resync.
pub const SNAPSHOT_WAIT_TIMEOUT: Duration = Duration::from_secs(15);

/// Scrollback numbering generation tracked alongside `(epoch, seq)`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SequenceNumbering(pub u64);

/// Cursor identifying a viewer's position within a daemon run epoch.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SyncCursor {
    /// Daemon run epoch the output sequence number counts in.
    pub epoch: u64,
    /// Last applied output sequence number within `epoch`.
    pub seq: u64,
    /// Scrollback numbering generation for scrollback paging.
    pub numbering: SequenceNumbering,
}

impl SyncCursor {
    pub const fn new(epoch: u64, seq: u64, numbering: SequenceNumbering) -> Self {
        Self {
            epoch,
            seq,
            numbering,
        }
    }

    pub const fn same_epoch(self, epoch: u64) -> bool {
        self.epoch == epoch
    }

    pub const fn with_seq(self, seq: u64) -> Self {
        Self { seq, ..self }
    }

    pub const fn with_numbering(self, numbering: SequenceNumbering) -> Self {
        Self { numbering, ..self }
    }
}

/// How a server brings a reconnecting viewer back into sync.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumePlan {
    /// Stream missed frames strictly after the viewer's `have_seq`.
    Replay,
    /// Send a fresh screen snapshot and restart scrollback paging.
    Snapshot,
}

/// Returns `true` when a viewer at `(have_epoch, have_seq)` can resume via replay.
pub const fn can_resume(
    current_epoch: u64,
    current_seq: u64,
    have_epoch: u64,
    have_seq: u64,
    complete: u64,
    renumbered: Option<u64>,
) -> bool {
    if have_epoch != current_epoch || have_seq > current_seq || have_seq < complete {
        return false;
    }
    match renumbered {
        Some(seq) => seq < have_seq,
        None => true,
    }
}

/// Chooses between [`ResumePlan::Replay`] and [`ResumePlan::Snapshot`].
pub const fn plan_resume(
    current_epoch: u64,
    current_seq: u64,
    have_epoch: u64,
    have_seq: Option<u64>,
    complete: u64,
    renumbered: Option<u64>,
) -> ResumePlan {
    match have_seq {
        Some(have)
            if can_resume(
                current_epoch,
                current_seq,
                have_epoch,
                have,
                complete,
                renumbered,
            ) =>
        {
            ResumePlan::Replay
        }
        _ => ResumePlan::Snapshot,
    }
}

/// Outcome of submitting a live delta to [`HistoryGate::on_live_delta`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeltaAction {
    /// Delta is stale (wrong epoch, `<= applied_seq`, or duplicate) and was dropped.
    DroppedStale,
    /// Delta was buffered while waiting for the pending snapshot.
    Buffered,
    /// Snapshot is already applied and delta is contiguous; apply immediately.
    Apply(Bytes),
    /// Snapshot is already applied, but a sequence gap was detected before this delta.
    Gap { gap: ReplayGap, frame: Bytes },
}

/// Overflow or timeout condition requiring a fresh snapshot/resync.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateOverflow {
    /// Buffering more frames or bytes would exceed the gate's bounds.
    ResyncRequired {
        buffered_frames: usize,
        buffered_bytes: usize,
    },
    /// A single delta frame alone exceeds `max_buffered_bytes`.
    SingleFrameTooLarge {
        frame_bytes: usize,
        limit_bytes: usize,
    },
    /// Pending snapshot did not arrive before `snapshot_wait_timeout`.
    SnapshotWaitTimeout { waited: Duration },
}

impl std::fmt::Display for GateOverflow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ResyncRequired {
                buffered_frames,
                buffered_bytes,
            } => write!(
                f,
                "history gate resync required ({buffered_frames} frames, {buffered_bytes}B buffered)"
            ),
            Self::SingleFrameTooLarge {
                frame_bytes,
                limit_bytes,
            } => write!(
                f,
                "history gate delta {frame_bytes}B exceeds limit {limit_bytes}B"
            ),
            Self::SnapshotWaitTimeout { waited } => {
                write!(f, "history gate snapshot wait timed out after {waited:?}")
            }
        }
    }
}

impl std::error::Error for GateOverflow {}

/// Result of applying a snapshot to [`HistoryGate::on_snapshot_applied`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotFlush {
    /// Buffered live deltas strictly after `snapshot_cursor.seq`, in ascending `seq` order.
    pub frames: Vec<(SyncCursor, Bytes)>,
    /// Populated if the first flushed delta skips one or more sequence numbers after the snapshot.
    pub gap: Option<ReplayGap>,
}

/// Bounded gate that reconciles out-of-order live deltas against snapshots.
#[derive(Debug)]
pub struct HistoryGate {
    active_epoch: u64,
    active_numbering: SequenceNumbering,
    snapshot_pending: bool,
    wait_started_at: Option<Instant>,
    applied_seq: Option<u64>,
    buffered: BTreeMap<u64, (SyncCursor, Bytes)>,
    buffered_bytes: usize,
    max_buffered_frames: usize,
    max_buffered_bytes: usize,
    snapshot_wait_timeout: Duration,
}

impl HistoryGate {
    /// Creates a gate waiting for a snapshot in `active_epoch` with default limits.
    pub fn new(active_epoch: u64) -> Self {
        Self::with_limits(
            active_epoch,
            MAX_BUFFERED_FRAMES,
            MAX_BUFFERED_BYTES,
            SNAPSHOT_WAIT_TIMEOUT,
        )
    }

    /// Creates a gate with custom bounds (useful for deterministic unit tests).
    pub fn with_limits(
        active_epoch: u64,
        max_buffered_frames: usize,
        max_buffered_bytes: usize,
        snapshot_wait_timeout: Duration,
    ) -> Self {
        Self {
            active_epoch,
            active_numbering: SequenceNumbering::default(),
            snapshot_pending: true,
            wait_started_at: None,
            applied_seq: None,
            buffered: BTreeMap::new(),
            buffered_bytes: 0,
            max_buffered_frames,
            max_buffered_bytes,
            snapshot_wait_timeout,
        }
    }

    pub fn active_epoch(&self) -> u64 {
        self.active_epoch
    }

    pub fn applied_seq(&self) -> Option<u64> {
        self.applied_seq
    }

    pub fn is_snapshot_pending(&self) -> bool {
        self.snapshot_pending
    }

    pub fn buffered_frames(&self) -> usize {
        self.buffered.len()
    }

    pub fn buffered_bytes(&self) -> usize {
        self.buffered_bytes
    }

    /// Clears all buffered deltas and resets sequence tracking if `new_epoch != active_epoch`.
    pub fn reset_epoch(&mut self, new_epoch: u64) {
        if new_epoch != self.active_epoch {
            self.active_epoch = new_epoch;
            self.active_numbering = SequenceNumbering::default();
            self.snapshot_pending = true;
            self.wait_started_at = None;
            self.applied_seq = None;
            self.clear_buffer();
        }
    }

    fn clear_buffer(&mut self) {
        self.buffered.clear();
        self.buffered_bytes = 0;
    }

    /// Processes a live delta using `Instant::now()` for wait-timeout checks.
    pub fn on_live_delta(
        &mut self,
        cursor: SyncCursor,
        frame: Bytes,
    ) -> Result<DeltaAction, GateOverflow> {
        self.on_live_delta_at(cursor, frame, Instant::now())
    }

    /// Processes a live delta at an explicit timestamp `now` for deterministic tests.
    pub fn on_live_delta_at(
        &mut self,
        cursor: SyncCursor,
        frame: Bytes,
        now: Instant,
    ) -> Result<DeltaAction, GateOverflow> {
        if cursor.epoch != self.active_epoch {
            return Ok(DeltaAction::DroppedStale);
        }

        if let Some(applied) = self.applied_seq {
            if cursor.seq <= applied {
                return Ok(DeltaAction::DroppedStale);
            }
        }

        if self.snapshot_pending {
            let started = *self.wait_started_at.get_or_insert(now);
            let waited = now.saturating_duration_since(started);
            if waited >= self.snapshot_wait_timeout {
                self.clear_buffer();
                self.wait_started_at = None;
                return Err(GateOverflow::SnapshotWaitTimeout { waited });
            }

            // Deduplicate already-buffered sequence numbers without double-counting bytes.
            if self.buffered.contains_key(&cursor.seq) {
                return Ok(DeltaAction::DroppedStale);
            }

            let frame_len = frame.len();
            if frame_len > self.max_buffered_bytes {
                self.clear_buffer();
                return Err(GateOverflow::SingleFrameTooLarge {
                    frame_bytes: frame_len,
                    limit_bytes: self.max_buffered_bytes,
                });
            }

            let next_frames = self.buffered.len().saturating_add(1);
            let next_bytes = self.buffered_bytes.checked_add(frame_len);
            if next_frames > self.max_buffered_frames
                || next_bytes.is_none_or(|total| total > self.max_buffered_bytes)
            {
                let buffered_frames = self.buffered.len();
                let buffered_bytes = self.buffered_bytes;
                self.clear_buffer();
                return Err(GateOverflow::ResyncRequired {
                    buffered_frames,
                    buffered_bytes,
                });
            }

            self.buffered_bytes += frame_len;
            self.buffered.insert(cursor.seq, (cursor, frame));
            return Ok(DeltaAction::Buffered);
        }

        let prev = self.applied_seq.unwrap_or(0);
        if cursor.seq > prev.saturating_add(1) {
            let gap = ReplayGap {
                requested_after_sequence: prev,
                available_from_sequence: cursor.seq,
            };
            self.applied_seq = Some(cursor.seq);
            self.active_numbering = cursor.numbering;
            return Ok(DeltaAction::Gap { gap, frame });
        }

        self.applied_seq = Some(cursor.seq);
        self.active_numbering = cursor.numbering;
        Ok(DeltaAction::Apply(frame))
    }

    /// Marks the snapshot at `snapshot_cursor` as applied and flushes all
    /// buffered deltas strictly after `snapshot_cursor.seq` in ascending order.
    pub fn on_snapshot_applied(&mut self, snapshot_cursor: SyncCursor) -> SnapshotFlush {
        if snapshot_cursor.epoch != self.active_epoch {
            self.reset_epoch(snapshot_cursor.epoch);
        }

        self.snapshot_pending = false;
        self.wait_started_at = None;
        self.active_numbering = snapshot_cursor.numbering;
        self.applied_seq = Some(snapshot_cursor.seq);

        let drained = std::mem::take(&mut self.buffered);
        self.buffered_bytes = 0;

        let mut frames = Vec::with_capacity(drained.len());
        let mut gap = None;

        for (seq, (cursor, bytes)) in drained {
            if cursor.epoch != self.active_epoch || seq <= snapshot_cursor.seq {
                continue;
            }
            if gap.is_none() && frames.is_empty() && seq > snapshot_cursor.seq.saturating_add(1) {
                gap = Some(ReplayGap {
                    requested_after_sequence: snapshot_cursor.seq,
                    available_from_sequence: seq,
                });
            }
            self.applied_seq = Some(seq);
            self.active_numbering = cursor.numbering;
            frames.push((cursor, bytes));
        }

        SnapshotFlush { frames, gap }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cursor(epoch: u64, seq: u64) -> SyncCursor {
        SyncCursor::new(epoch, seq, SequenceNumbering(1))
    }

    #[test]
    fn buffers_out_of_order_deltas_and_flushes_contiguous_after_snapshot() {
        let mut gate = HistoryGate::new(7);
        assert!(gate.is_snapshot_pending());

        // Deliver 105, 102, 104, 103, plus stale 100 and duplicate 103.
        for (seq, payload) in [
            (105, b"e".as_slice()),
            (102, b"b"),
            (104, b"d"),
            (103, b"c"),
            (100, b"old"),
        ] {
            assert_eq!(
                gate.on_live_delta(cursor(7, seq), Bytes::from_static(payload))
                    .unwrap(),
                DeltaAction::Buffered
            );
        }
        assert_eq!(
            gate.on_live_delta(cursor(7, 103), Bytes::from_static(b"dup"))
                .unwrap(),
            DeltaAction::DroppedStale
        );
        assert_eq!(gate.buffered_frames(), 5);

        let flush = gate.on_snapshot_applied(cursor(7, 101));
        assert_eq!(flush.gap, None);
        let seqs: Vec<u64> = flush.frames.iter().map(|(c, _)| c.seq).collect();
        assert_eq!(seqs, vec![102, 103, 104, 105]);
        assert_eq!(flush.frames[1].1, Bytes::from_static(b"c"));
        assert_eq!(gate.applied_seq(), Some(105));
        assert!(!gate.is_snapshot_pending());
        assert_eq!(gate.buffered_frames(), 0);
        assert_eq!(gate.buffered_bytes(), 0);
    }

    #[test]
    fn detects_replay_gap_when_first_buffered_delta_skips_sequence() {
        let mut gate = HistoryGate::new(1);
        gate.on_live_delta(cursor(1, 105), Bytes::from_static(b"after-gap"))
            .unwrap();
        gate.on_live_delta(cursor(1, 106), Bytes::from_static(b"next"))
            .unwrap();

        let flush = gate.on_snapshot_applied(cursor(1, 101));
        assert_eq!(
            flush.gap,
            Some(ReplayGap {
                requested_after_sequence: 101,
                available_from_sequence: 105,
            })
        );
        assert_eq!(flush.frames.len(), 2);
        assert_eq!(gate.applied_seq(), Some(106));
    }

    #[test]
    fn reset_epoch_clears_buffered_deltas_on_daemon_restart() {
        let mut gate = HistoryGate::new(3);
        gate.on_live_delta(cursor(3, 50), Bytes::from_static(b"old-epoch"))
            .unwrap();
        assert_eq!(gate.buffered_frames(), 1);

        // Same epoch is a no-op.
        gate.reset_epoch(3);
        assert_eq!(gate.buffered_frames(), 1);

        // New epoch clears buffered deltas and awaits a fresh snapshot.
        gate.reset_epoch(4);
        assert_eq!(gate.active_epoch(), 4);
        assert_eq!(gate.buffered_frames(), 0);
        assert_eq!(gate.buffered_bytes(), 0);
        assert!(gate.is_snapshot_pending());

        // Deltas from the old epoch are dropped as stale.
        assert_eq!(
            gate.on_live_delta(cursor(3, 51), Bytes::from_static(b"stale"))
                .unwrap(),
            DeltaAction::DroppedStale
        );
    }

    #[test]
    fn byte_and_frame_overflow_clear_buffer_and_require_resync() {
        let mut by_bytes = HistoryGate::with_limits(1, 100, 10, Duration::from_secs(15));
        assert_eq!(
            by_bytes
                .on_live_delta(cursor(1, 1), Bytes::from_static(b"123456"))
                .unwrap(),
            DeltaAction::Buffered
        );
        let err = by_bytes
            .on_live_delta(cursor(1, 2), Bytes::from_static(b"abcdef"))
            .expect_err("exceeds 10B cap");
        assert_eq!(
            err,
            GateOverflow::ResyncRequired {
                buffered_frames: 1,
                buffered_bytes: 6,
            }
        );
        assert_eq!(by_bytes.buffered_frames(), 0);
        assert_eq!(by_bytes.buffered_bytes(), 0);

        let mut by_frames = HistoryGate::with_limits(1, 2, 1024, Duration::from_secs(15));
        by_frames
            .on_live_delta(cursor(1, 1), Bytes::from_static(b"a"))
            .unwrap();
        by_frames
            .on_live_delta(cursor(1, 2), Bytes::from_static(b"b"))
            .unwrap();
        assert_eq!(
            by_frames
                .on_live_delta(cursor(1, 3), Bytes::from_static(b"c"))
                .unwrap_err(),
            GateOverflow::ResyncRequired {
                buffered_frames: 2,
                buffered_bytes: 2,
            }
        );
        assert_eq!(by_frames.buffered_frames(), 0);
    }

    #[test]
    fn snapshot_wait_timeout_clears_buffer_and_emits_timeout() {
        let mut gate = HistoryGate::with_limits(1, 10, 1024, Duration::from_secs(15));
        let t0 = Instant::now();
        assert_eq!(
            gate.on_live_delta_at(cursor(1, 1), Bytes::from_static(b"first"), t0)
                .unwrap(),
            DeltaAction::Buffered
        );
        let err = gate
            .on_live_delta_at(
                cursor(1, 2),
                Bytes::from_static(b"late"),
                t0 + Duration::from_secs(15),
            )
            .expect_err("wait timeout reached");
        assert!(matches!(err, GateOverflow::SnapshotWaitTimeout { .. }));
        assert_eq!(gate.buffered_frames(), 0);
        assert_eq!(gate.buffered_bytes(), 0);
    }

    #[test]
    fn resume_plan_checks_epoch_range_and_renumbering() {
        assert_eq!(
            plan_resume(2, 100, 2, Some(90), 50, None),
            ResumePlan::Replay
        );
        assert_eq!(
            plan_resume(2, 100, 1, Some(90), 50, None),
            ResumePlan::Snapshot
        );
        assert_eq!(
            plan_resume(2, 100, 2, Some(49), 50, None),
            ResumePlan::Snapshot
        );
        assert_eq!(
            plan_resume(2, 100, 2, Some(101), 50, None),
            ResumePlan::Snapshot
        );
        assert_eq!(
            plan_resume(2, 100, 2, Some(90), 50, Some(90)),
            ResumePlan::Snapshot
        );
        assert_eq!(
            plan_resume(2, 100, 2, Some(90), 50, Some(89)),
            ResumePlan::Replay
        );
        assert_eq!(plan_resume(2, 100, 2, None, 50, None), ResumePlan::Snapshot);
    }
}
