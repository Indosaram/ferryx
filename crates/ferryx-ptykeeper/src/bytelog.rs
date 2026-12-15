//! The keeper's per-session output log: a [`RawLog`] in shared memory whose sequence axis is the
//! session's **byte** offset, which is what every keeper verb (`REPLAY`, `ATTACH`, `HEAD`,
//! checkpoints) has always named as `sequenceOffset`.
//!
//! # Why a byte axis
//!
//! The daemon hub's ring numbers chunks, but the keeper wire numbers bytes, and daemons of every
//! generation page through it by byte offset. So each record here carries `seq = offset of its first
//! byte`, and `next_seq` is the byte head (one past the newest byte). Records are written with
//! [`crate::rawlog::RecordSlot::commit_through`], which publishes `write_offset` before `next_seq`:
//! a reader that loads the head first therefore never finds it ahead of the published records.
//!
//! # Gaps
//!
//! A gap record (`RECORD_REPLAY_GAP`, no payload) occupies one *virtual* byte at offset `P`, so the
//! bytes after it start at `P + 1`. A reader whose range reaches `P` is answered with a
//! [`ReplayGap`] resuming at `P + 1` (after it has been handed every byte before `P`), exactly the
//! lossy-reset contract of the old `ReplayLog`. The keeper writes one when it takes the PTY back from
//! a daemon that died with a read in flight (see [`ByteLog::take_over`]). A hole in the axis without
//! a record (records evicted by the ring, or a writer that died between its two stores) is reported
//! the same way, resuming at the first byte still retained.
//!
//! # Writers
//!
//! The keeper holds the writer role while no daemon has acquired the PTY; a daemon that acquired it
//! ([`crate::handoff`]) maps the same object and becomes the writer. Exactly one writer at a time is
//! enforced by the raw log's role CAS and epoch fence, not by this module.

use std::cell::Cell;

use crate::rawlog::{RawLog, RawLogError, RecordMeta, SeqGap, WriterRole};
use crate::replay::ReplayGap;

/// Bytes one copy out of the ring asks for while paging.
const READ_STEP_BYTES: usize = 64 * 1024;

/// One page read from the log.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct BytePage {
    /// The byte head the read was answered against.
    pub head: u64,
    pub data: Vec<u8>,
    /// More bytes are retained past this page.
    pub more: bool,
}

/// A raw log addressed by byte offset.
pub struct ByteLog {
    log: RawLog,
    /// `(seq, raw offset)` of a record this handle read or wrote last: where the next sequential read
    /// starts walking, so paging forward costs the new bytes only, not a walk from the tail.
    hint: Cell<(u64, u64)>,
    /// Gap records this handle wrote. Telemetry for `OWNERSHIP_LIST`.
    resets: u64,
    /// The committed checkpoint's byte offset: bytes below it are covered by the checkpoint and are
    /// never served again, exactly as the old log's truncation made them unreadable, so a reader
    /// cannot apply a covered byte twice on top of the checkpoint state.
    floor: u64,
}

impl std::fmt::Debug for ByteLog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ByteLog")
            .field("log", &self.log)
            .field("resets", &self.resets)
            .finish()
    }
}

impl ByteLog {
    /// A fresh shared-memory log written by the keeper, with the byte head at `0`.
    #[cfg(unix)]
    pub fn create(capacity: usize) -> Result<Self, RawLogError> {
        let mut log = RawLog::create_shm(capacity)?;
        log.claim_writer(WriterRole::Keeper)?;
        log.set_next_seq(0)?;
        Ok(Self::wrap(log))
    }

    /// A log mapped from a peer's shared-memory fd. Holds no writer role yet.
    #[cfg(unix)]
    pub fn open(fd: std::os::fd::OwnedFd) -> Result<Self, RawLogError> {
        Ok(Self::wrap(RawLog::open_shm(fd)?))
    }

    /// An in-process log, for tests and platforms without shared memory.
    pub fn heap(capacity: usize) -> Self {
        let mut log = RawLog::heap(capacity);
        log.set_next_seq(0)
            .expect("a fresh heap log is empty and written by this handle");
        Self::wrap(log)
    }

    fn wrap(log: RawLog) -> Self {
        Self {
            log,
            hint: Cell::new((0, 0)),
            resets: 0,
            floor: 0,
        }
    }

    pub fn raw(&self) -> &RawLog {
        &self.log
    }

    pub fn raw_mut(&mut self) -> &mut RawLog {
        &mut self.log
    }

    /// One past the newest published byte.
    pub fn head(&self) -> u64 {
        self.log.next_seq()
    }

    pub fn capacity(&self) -> usize {
        self.log.capacity()
    }

    pub fn reset_count(&self) -> u64 {
        self.resets
    }

    /// The first byte still served (the head when nothing is).
    pub fn start(&self) -> u64 {
        let head = self.head();
        let retained = match self.log.read(self.log.tail_offset(), 0) {
            Ok(batch) => batch.records.first().map_or(head, |record| record.seq),
            Err(_) => head,
        };
        retained.max(self.floor.min(head))
    }

    pub fn retained_bytes(&self) -> usize {
        self.head().saturating_sub(self.start()) as usize
    }

    /// How many bytes a read from `after` would return, or `None` when that range is a gap.
    pub fn covered_len(&self, after: u64) -> Option<usize> {
        let head = self.head();
        if after > head || after < self.start() {
            return None;
        }
        Some((head - after) as usize)
    }

    /// Appends output at the head. The caller holds the writer role.
    pub fn push(&mut self, bytes: &[u8]) -> Result<u64, RawLogError> {
        let head = self.head();
        if bytes.is_empty() {
            return Ok(head);
        }
        let meta = RecordMeta {
            seq: Some(head),
            ..RecordMeta::default()
        };
        let mut slot = self.log.begin_record(&meta, bytes.len())?;
        slot.payload_mut().copy_from_slice(bytes);
        let appended = slot.commit_through(bytes.len(), head + bytes.len() as u64)?;
        self.hint.set((appended.seq, appended.offset));
        Ok(head)
    }

    /// Appends a gap record at the head: the one virtual byte that tells every reader crossing it to
    /// reset its parser. Returns the offset readers resume at.
    pub fn push_gap(&mut self) -> Result<u64, RawLogError> {
        let head = self.head();
        let meta = RecordMeta {
            seq: Some(head),
            replay_gap: Some(SeqGap {
                requested_after: head,
                available_from: head + 1,
            }),
            ..RecordMeta::default()
        };
        let slot = self.log.begin_record(&meta, 0)?;
        slot.commit_through(0, head + 1)?;
        self.resets += 1;
        Ok(head + 1)
    }

    /// Takes the writer role back from a daemon that released it or is gone (`expected` is who held
    /// it). Repairs the head a writer killed between its two stores left behind, and writes a gap
    /// record when that writer had a `read()` in flight: those bytes left the PTY and may never have
    /// been published, so the loss is made explicit instead of silent. Returns whether a gap was
    /// written.
    pub fn take_over(
        &mut self,
        expected: WriterRole,
        role: WriterRole,
    ) -> Result<bool, RawLogError> {
        match self.log.writer()?.0 {
            WriterRole::None => self.log.claim_writer(role)?,
            // A daemon writer reserves its slot for one direct read; fence that much in case it is
            // alive but fenced and still copying into the slot.
            _ => self
                .log
                .take_over_writer(expected, role, crate::handoff::DIRECT_READ_BYTES)?,
        };
        let published_end = self.published_end()?;
        if published_end > self.head() {
            self.log.set_next_seq(published_end)?;
        }
        if !self.log.read_in_progress() {
            return Ok(false);
        }
        self.push_gap()?;
        self.log.set_read_in_progress(false)?;
        Ok(true)
    }

    /// The byte offset just past the last published record (`0` for an empty log).
    fn published_end(&self) -> Result<u64, RawLogError> {
        let batch = self.log.read(self.log.tail_offset(), self.log.capacity())?;
        Ok(batch.records.last().map_or(0, |record| {
            if record.replay_gap.is_some() {
                record.seq + 1
            } else {
                record.seq + record.bytes.len() as u64
            }
        }))
    }

    /// Commits a checkpoint covering every byte before `offset`: those bytes are no longer served,
    /// and the raw log's floor moves to the record holding `offset`. Nothing is copied or dropped (the
    /// ring overwrites on its own); the raw floor is what lets a resume report bytes above it that the
    /// ring already overwrote.
    pub fn set_checkpoint(&mut self, offset: u64) {
        self.floor = self.floor.max(offset.min(self.head()));
        if let Some(raw) = self.raw_offset_of(self.floor) {
            self.log.set_checkpoint_floor(raw);
        }
    }

    fn raw_offset_of(&self, offset: u64) -> Option<u64> {
        let mut cursor = self.start_cursor(offset);
        loop {
            let batch = self.log.read(cursor, READ_STEP_BYTES).ok()?;
            if batch.records.is_empty() {
                return Some(batch.next_cursor);
            }
            for record in &batch.records {
                if record_end(record) > offset {
                    return Some(record.offset);
                }
            }
            cursor = batch.next_cursor;
        }
    }

    fn start_cursor(&self, after: u64) -> u64 {
        let (seq, offset) = self.hint.get();
        if seq <= after && offset >= self.log.tail_offset() && offset <= self.log.write_offset() {
            offset
        } else {
            self.log.tail_offset()
        }
    }

    /// At most `limit` bytes from `after`, or the gap a reader at `after` must reset at.
    ///
    /// Bytes before a gap are always handed out first: the gap is answered only to a reader that
    /// already sits at it, so no reader ever sees a post-gap byte before the reset.
    pub fn read(&self, after: u64, limit: usize) -> Result<BytePage, ReplayGap> {
        let head = self.head();
        let gap = |resumed_at: u64| ReplayGap {
            resumed_at_offset: resumed_at,
            requested_after_offset: after,
            retained_from_offset: resumed_at,
        };
        if after > head {
            return Err(gap(head));
        }
        if after < self.floor {
            return Err(gap(self.start()));
        }
        let mut page = BytePage {
            head,
            data: Vec::new(),
            more: false,
        };
        if after == head || limit == 0 {
            page.more = after < head;
            return Ok(page);
        }
        let mut pos = after;
        let mut cursor = self.start_cursor(after);
        loop {
            let batch = match self
                .log
                .read(cursor, READ_STEP_BYTES.max(limit.min(1 << 20)))
            {
                Ok(batch) => batch,
                // A record header another process scribbled over: nothing past it can be trusted.
                Err(_) => return finish(page, pos, head, gap),
            };
            if batch.records.is_empty() {
                return finish(page, pos, head, gap);
            }
            for record in &batch.records {
                let end = record_end(record);
                if end <= pos {
                    continue;
                }
                let is_gap = record.replay_gap.is_some();
                if record.seq > pos || is_gap {
                    // A hole (evicted or unpublished bytes) or an explicit gap record. Deliver what
                    // came before it; a reader sitting at it gets the reset.
                    if !page.data.is_empty() {
                        page.more = true;
                        return Ok(page);
                    }
                    return Err(gap(if is_gap { end } else { record.seq }));
                }
                let skip = (pos - record.seq) as usize;
                let take = (record.bytes.len() - skip).min(limit - page.data.len());
                page.data
                    .extend_from_slice(&record.bytes[skip..skip + take]);
                pos += take as u64;
                self.hint.set((record.seq, record.offset));
                if page.data.len() >= limit {
                    page.more = pos < head;
                    return Ok(page);
                }
            }
            cursor = batch.next_cursor;
        }
    }
}

/// The byte just past `record` on the byte axis (a gap record spans one virtual byte).
fn record_end(record: &crate::rawlog::Record) -> u64 {
    if record.replay_gap.is_some() {
        record.seq + 1
    } else {
        record.seq + record.bytes.len() as u64
    }
}

/// Ends a read that ran out of published records.
fn finish(
    mut page: BytePage,
    pos: u64,
    head: u64,
    gap: impl Fn(u64) -> ReplayGap,
) -> Result<BytePage, ReplayGap> {
    if page.data.is_empty() && pos < head {
        // The head says bytes exist that no retained record holds: they were evicted.
        return Err(gap(head));
    }
    page.more = pos < head;
    Ok(page)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn log() -> ByteLog {
        ByteLog::heap(crate::rawlog::MIN_CAPACITY)
    }

    #[test]
    fn bytes_read_back_by_offset_across_records() {
        let mut log = log();
        log.push(b"hello ").unwrap();
        log.push(b"world").unwrap();
        assert_eq!(log.head(), 11);
        let page = log.read(0, 1024).unwrap();
        assert_eq!(page.data, b"hello world");
        assert!(!page.more);
        assert_eq!(log.read(3, 1024).unwrap().data, b"lo world");
        let bounded = log.read(3, 4).unwrap();
        assert_eq!(bounded.data, b"lo w");
        assert!(bounded.more);
        assert_eq!(log.read(11, 1024).unwrap().data, b"");
        assert_eq!(log.covered_len(3), Some(8));
    }

    #[test]
    fn a_read_past_the_head_is_a_gap_at_the_head() {
        let mut log = log();
        log.push(b"abc").unwrap();
        let gap = log.read(9, 16).unwrap_err();
        assert_eq!((gap.requested_after_offset, gap.resumed_at_offset), (9, 3));
    }

    #[test]
    fn a_gap_record_is_answered_only_after_the_bytes_before_it() {
        let mut log = log();
        log.push(b"before").unwrap();
        assert_eq!(log.push_gap().unwrap(), 7);
        log.push(b"after").unwrap();
        let first = log.read(0, 1024).unwrap();
        assert_eq!(first.data, b"before");
        assert!(first.more);
        let gap = log.read(6, 1024).unwrap_err();
        assert_eq!((gap.requested_after_offset, gap.resumed_at_offset), (6, 7));
        assert_eq!(log.read(7, 1024).unwrap().data, b"after");
        assert_eq!(log.reset_count(), 1);
    }

    #[test]
    fn evicted_bytes_resume_at_the_oldest_retained_record() {
        let mut log = log();
        let chunk = vec![b'x'; 1000];
        for _ in 0..20 {
            log.push(&chunk).unwrap();
        }
        let start = log.start();
        assert!(start > 0 && start < log.head());
        let gap = log.read(0, 1024).unwrap_err();
        assert_eq!(gap.resumed_at_offset, start);
        assert_eq!(log.covered_len(0), None);
        assert_eq!(
            log.read(start, usize::MAX).unwrap().data.len() as u64,
            log.head() - start
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_takeover_after_a_read_in_flight_writes_one_gap_record() {
        let mut keeper = ByteLog::create(crate::rawlog::MIN_CAPACITY).unwrap();
        keeper.push(b"keeper").unwrap();
        keeper.raw_mut().release_writer().unwrap();
        let fd = keeper.raw().shm_fd().unwrap().try_clone_to_owned().unwrap();
        let mut daemon = ByteLog::open(fd).unwrap();
        daemon.raw_mut().claim_writer(WriterRole::Daemon).unwrap();
        daemon.push(b"daemon").unwrap();
        daemon.raw_mut().set_read_in_progress(true).unwrap();
        // The daemon dies here: the keeper takes over and must make the in-flight read explicit.
        assert!(keeper
            .take_over(WriterRole::Daemon, WriterRole::Keeper)
            .unwrap());
        assert!(
            !daemon.raw().is_current_writer(),
            "the old writer is fenced"
        );
        assert!(matches!(
            daemon.push(b"late"),
            Err(RawLogError::Fenced { .. })
        ));
        keeper.push(b"back").unwrap();
        assert_eq!(keeper.read(0, 1024).unwrap().data, b"keeperdaemon");
        let gap = keeper.read(12, 1024).unwrap_err();
        assert_eq!(gap.resumed_at_offset, 13);
        assert_eq!(keeper.read(13, 1024).unwrap().data, b"back");
    }

    #[cfg(unix)]
    #[test]
    fn a_takeover_repairs_a_head_left_behind_by_a_killed_writer() {
        let mut keeper = ByteLog::create(crate::rawlog::MIN_CAPACITY).unwrap();
        keeper.push(b"abc").unwrap();
        keeper.raw_mut().release_writer().unwrap();
        let fd = keeper.raw().shm_fd().unwrap().try_clone_to_owned().unwrap();
        let mut daemon = ByteLog::open(fd).unwrap();
        daemon.raw_mut().claim_writer(WriterRole::Daemon).unwrap();
        // Publish a record but "die" before storing the new head.
        let meta = RecordMeta {
            seq: Some(3),
            ..RecordMeta::default()
        };
        let mut slot = daemon.raw_mut().begin_record(&meta, 2).unwrap();
        slot.payload_mut().copy_from_slice(b"de");
        slot.commit(2).unwrap();
        assert!(!keeper
            .take_over(WriterRole::Daemon, WriterRole::Keeper)
            .unwrap());
        assert_eq!(keeper.head(), 5);
        keeper.push(b"f").unwrap();
        assert_eq!(keeper.read(0, 64).unwrap().data, b"abcdef");
    }
}
