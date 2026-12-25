//! Unified single-writer raw log (`RawLog`): the one ring of terminal output records shared by the
//! keeper and the daemon.
//!
//! # Layout
//!
//! A raw log is a 64-byte [`Header`] followed by `capacity` data bytes (at least
//! [`MIN_CAPACITY`]). Shared-memory logs use power-of-two capacities; heap logs may use any
//! record-aligned capacity. Two backings carry the same layout:
//!
//! - **Shared memory** ([`RawLog::create_shm`], [`RawLog::open_shm`], Unix only): an anonymous
//!   `memfd_create` object on Linux/Android, or a `shm_open` object with a short random name that
//!   is `shm_unlink`ed immediately on macOS and the other Unixes. The object is reachable only
//!   through its fd, which can be sent over `SCM_RIGHTS` ([`RawLog::shm_fd`]) and mapped
//!   `MAP_SHARED` by the receiver. Sized once at creation for its largest ring ([`SHM_CAPACITY`]
//!   by convention), because a macOS shm object cannot be resized after its first `ftruncate`;
//!   the ring in use starts smaller and grows (see *Growth* below), so a session only makes
//!   resident the pages its retained output needs.
//! - **Heap** ([`RawLog::heap`]): an in-process allocation, used on Windows and for sessions no
//!   keeper owns. Only the header is initialised; the data area is left uninitialised (no zero
//!   fill), so it becomes resident only as records are written. Its capacity need not be a power
//!   of two (all ring math is modular): [`heap_capacity_for_payload`] sizes it to a payload budget
//!   plus one worst-case record overhead, so a single record of exactly the budget still fits.
//!   [`HEAP_CAPACITY`] is that size for the daemon's 512 KiB recovery ring.
//!
//! The data area holds framed **records**, never raw bytes: `{seq u64, len u32, flags u32}`
//! (little endian, [`RECORD_HEADER_LEN`] bytes), then the metadata the flags announce
//! ([`RECORD_READ_TIMESTAMP`]: one `u64`; [`RECORD_REPLAY_GAP`]: two `u64`), then `len` payload
//! bytes, padded to [`RECORD_ALIGN`]. `seq` is the client-visible chunk sequence (one per published
//! chunk, exactly as the hub's `allocate_sequence` defined it), so the byte offsets used below are
//! an internal axis only. A record never straddles the wrap point: one that would is written whole
//! at the start of the ring after a [`RECORD_PADDING`] record that fills the tail.
//!
//! # Writer protocol
//!
//! Exactly one writer at a time, named by `writer_role` (`0` none, `1` keeper, `2` daemon) and
//! `writer_pid`. [`RawLog::claim_writer`] only moves `none -> X` (compare-and-swap);
//! [`RawLog::release_writer`] moves back to `none`. [`RawLog::take_over_writer`] moves `X -> Y` and
//! is only for a caller that has *proved* the previous writer is gone (todo 21: explicit release or
//! the writer's connection reached EOF). Every claim or take-over increments `writer_epoch`, and a
//! writer re-checks the epoch it was granted before each publish, so a stale writer is fenced
//! ([`RawLogError::Fenced`]) instead of interleaving with its successor.
//!
//! The epoch check and the shared-memory stores it guards are one step, not two: every writer-side
//! mutation of the ring or header (reserving a slot, publishing it, the `read_in_progress` flag,
//! release, take-over) runs under a lock bit in the header flags and re-checks the epoch inside it.
//! A take-over bumps the epoch under the same lock, so a stale writer either finished its step
//! before the bump or sees the bump and touches nothing. The lock is a handful of stores long and
//! names its holder: the lock word carries the holder's pid ([`HEADER_WRITER_LOCK_OWNER`]). A
//! waiter takes the lock over only when that process is gone (no such pid, or a zombie), never
//! because it waited long: a live holder that is descheduled, stopped or traced inside its step
//! still finishes it, so the lock is mutual exclusion and a stale writer can never store into a
//! window its successor published. A lock set by a peer that records no holder (an older build) is
//! presumed dead after [`WRITER_LOCK_STEAL_AFTER`], as that build itself does.
//!
//! What the lock cannot cover is a payload a stale writer is still copying into a slot it reserved
//! before it was fenced (a PTY `read()` landing in the ring). [`RawLog::take_over_writer`] therefore
//! fences that slot: it publishes padding over every byte such a slot can occupy, so the new
//! writer's records start past it and the late copy only lands in padding no reader parses.
//!
//! To append a record of `n` bytes at absolute offset `off` the writer:
//! 1. advances `tail_offset` past every record whose bytes the new record will overwrite
//!    (store, then a release fence), setting `lost_since_checkpoint` when the tail passes
//!    `checkpoint_floor`;
//! 2. copies the record into `data[off % ring ..]` (the ring in use, see *Growth*);
//! 3. advances `next_seq` (`fetch_max`), then publishes `write_offset = off + n` with a
//!    compare-and-swap from the offset the record was reserved at, so a fenced writer can never
//!    move `write_offset` backwards over its successor's records.
//!
//! The writer never blocks on readers: old records are simply overwritten. A writer that dies
//! between 2 and 3 published nothing (readers never look past `write_offset`), so a crashed daemon
//! leaves readers consistent; the record it was writing is lost. A writer killed after step 2 but
//! before the `next_seq` update leaves no hole; one killed between the `next_seq` update and the
//! publish leaves a sequence with no record, the same kind of hole a resize marker leaves, which
//! clients already tolerate.
//!
//! # Reader protocol (seqlock-style)
//!
//! [`RawLogReader::read`] loads `write_offset` (acquire) and `tail_offset`, copies
//! `[max(cursor, tail) .. write_offset]` out of the ring, then (after an acquire fence) re-loads
//! `tail_offset`: any prefix below the re-loaded tail may have been overwritten during the copy and
//! is discarded. Bytes at or above it are intact, because a writer moves the tail past a byte
//! before it overwrites it. A cursor below the tail yields a [`RawLogGap`] whose `lost` counts the
//! bytes between the cursor and the oldest intact record (at least `write_offset - capacity -
//! cursor`). The gap is returned in the same [`ReadBatch`] as, and ordered before, every post-gap
//! record, so a consumer that handles `gap` first (reset its parser, emit the ReplayGap) can never
//! apply a post-gap byte before it.
//!
//! The data bytes themselves are copied without atomics; torn copies are detected and discarded by
//! the tail re-check above, which is the standard seqlock argument (the writer's release fence
//! after the tail store pairs with the reader's acquire fence before the re-load).
//!
//! # Growth
//!
//! A shared-memory log wraps at its *ring* size, which starts at [`SHM_INITIAL_CAPACITY`] and
//! doubles up to the mapped capacity, mirroring the old `ReplayLog`'s lazily doubling buffer: it
//! grows only when an append would otherwise overwrite a record at or above `checkpoint_floor`
//! (output no checkpoint covers yet) or would not fit. Every page the writer touches stays
//! resident in both processes that map the object, so a ring sized for the checkpointed window
//! rather than for the mapping is what bounds a busy session's footprint. A heap log never grows.
//!
//! The ring size lives in the header flags ([`RING_SHIFT_MASK`]). Physical position is
//! `offset % ring`, so a growth from `r` to `2r` keeps one half of the live window where it is and
//! copies the other half (the part that would map elsewhere under `2r`) before publishing the new
//! size; a reader therefore finds every published record under either size. A reader that copied
//! under the old size re-loads it after its copy, together with the tail, and retries if it
//! changed, since the writer may since have reused bytes only the old size mapped.
//!
//! # Checkpoints
//!
//! `checkpoint_floor` is the byte offset of the last committed checkpoint (set by todo 21 through
//! [`RawLog::set_checkpoint_floor`]). Once the writer overwrites bytes at or above it,
//! `lost_since_checkpoint` stays set until a newer floor is committed, and
//! [`RawLogReader::resume_from_checkpoint`] reports the loss as an explicit gap, matching the old
//! `ReplayLog` overflow semantics.
//!
//! # API used by the next todos
//!
//! - todo 21 (keeper fd handoff): [`RawLog::create_shm`], [`RawLog::shm_fd`], [`RawLog::open_shm`],
//!   [`RawLog::claim_writer`] / [`RawLog::take_over_writer`] / [`RawLog::release_writer`],
//!   [`RawLogReader::writer_epoch`], [`RawLog::set_read_in_progress`],
//!   [`RawLog::set_checkpoint_floor`], [`RawLogReader::resume_from_checkpoint`].
//! - todo 22 (reactor reads): [`RawLog::begin_record`] hands out the ring slot so a `read()` can
//!   land directly in shared memory; [`RecordSlot::commit`] publishes it.
//! - the daemon hub ring: [`RawLog::heap`], [`RawLog::append`], [`RawLog::pop_oldest`],
//!   [`RawLog::records`], [`RawLogReader::read_after_seq`].

use std::ptr::NonNull;
use std::sync::atomic::{fence, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

#[cfg(unix)]
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

/// `"FXRL"` little endian.
pub const MAGIC: u32 = u32::from_le_bytes(*b"FXRL");
/// Version 2: the ring size in use is the header's [`RING_SHIFT_MASK`] bits, not `capacity`.
pub const VERSION: u32 = 2;
pub const HEADER_LEN: usize = 64;
pub const RECORD_HEADER_LEN: usize = 16;
pub const RECORD_ALIGN: usize = 16;
pub const MIN_CAPACITY: usize = 4096;
/// Capacity of a keeper-owned shared-memory log.
pub const SHM_CAPACITY: usize = 4 * 1024 * 1024;
/// Ring a shared-memory log starts with; it doubles up to its capacity as retention requires
/// (the old `ReplayLog`'s initial buffer was the same 64 KiB).
pub const SHM_INITIAL_CAPACITY: usize = 64 * 1024;
/// Ring bytes one record can take beyond its payload: header, the largest metadata and the
/// alignment padding.
pub const MAX_RECORD_OVERHEAD: usize = RECORD_HEADER_LEN + 24 + RECORD_ALIGN;
/// Largest payload budget a heap log is sized for; larger requests are clamped (the capacity is
/// stored as a `u32`).
pub const MAX_HEAP_PAYLOAD: usize = 1 << 30;
/// Capacity of a heap log backing the daemon's default 512 KiB recovery ring.
pub const HEAP_CAPACITY: usize = heap_capacity_for_payload(512 * 1024);

/// Heap capacity for a payload budget: the budget (at least [`MIN_CAPACITY`], at most
/// [`MAX_HEAP_PAYLOAD`]) plus [`MAX_RECORD_OVERHEAD`], rounded up to [`RECORD_ALIGN`]. A single
/// record of exactly the budget fits. With many small records the per-record overhead means the
/// ring, not the budget, bounds how many payload bytes stay retained.
pub const fn heap_capacity_for_payload(budget: usize) -> usize {
    let budget = if budget < MIN_CAPACITY {
        MIN_CAPACITY
    } else if budget > MAX_HEAP_PAYLOAD {
        MAX_HEAP_PAYLOAD
    } else {
        budget
    };
    (budget + MAX_RECORD_OVERHEAD).div_ceil(RECORD_ALIGN) * RECORD_ALIGN
}

/// Filler that keeps the next record from straddling the wrap point. Carries no sequence.
pub const RECORD_PADDING: u32 = 1;
/// The record carries the unix-micros timestamp of the PTY read that produced it.
pub const RECORD_READ_TIMESTAMP: u32 = 1 << 1;
/// The record carries a replay-gap boundary `(requested_after, available_from)`.
pub const RECORD_REPLAY_GAP: u32 = 1 << 2;
const KNOWN_RECORD_FLAGS: u32 = RECORD_PADDING | RECORD_READ_TIMESTAMP | RECORD_REPLAY_GAP;

const HEADER_LOST_SINCE_CHECKPOINT: u32 = 1;
const HEADER_READ_IN_PROGRESS: u32 = 1 << 1;
/// Held for every writer-side mutation; see the writer protocol.
const HEADER_WRITER_LOCK: u32 = 1 << 2;
/// The pid of the lock holder, in the flag bits nothing else uses: its low 21 bits in bits 3..=23
/// and the next two in bits 30..=31, which covers every pid Linux (at most 2^22) and macOS hand out.
/// Zero while the lock is free, and for a holder of an older build that does not record itself.
const HEADER_WRITER_LOCK_OWNER: u32 = LOCK_OWNER_LOW | LOCK_OWNER_HIGH;
const LOCK_OWNER_LOW: u32 = 0x1f_ffff << 3;
const LOCK_OWNER_HIGH: u32 = 0b11 << 30;

const fn lock_owner_bits(pid: u32) -> u32 {
    if pid >> 23 != 0 {
        // Not representable: recorded as unknown, which a waiter treats like an older build's lock.
        return 0;
    }
    ((pid & 0x1f_ffff) << 3) | ((pid >> 21) << 30)
}

const fn lock_owner(flags: u32) -> u32 {
    ((flags & LOCK_OWNER_LOW) >> 3) | (((flags & LOCK_OWNER_HIGH) >> 30) << 21)
}
/// `log2` of the ring in use; `0` means the whole capacity (every heap log).
const RING_SHIFT_POS: u32 = 24;
pub const RING_SHIFT_MASK: u32 = 0x3f << RING_SHIFT_POS;

/// How long a writer-side step spins on the header lock before it starts asking whether the holder
/// is still alive, and how long it waits on a lock whose holder recorded no pid (an older build)
/// before it presumes that holder was killed inside its critical section.
pub const WRITER_LOCK_STEAL_AFTER: std::time::Duration = std::time::Duration::from_millis(100);

/// Longest pause between two liveness checks of a lock holder that outlived the spin phase.
const WRITER_LOCK_BACKOFF_MAX: std::time::Duration = std::time::Duration::from_millis(16);

/// Largest metadata a record can carry (read timestamp plus replay gap).
const MAX_META_LEN: usize = 24;

#[cfg(test)]
thread_local! {
    /// Runs inside `commit`/`commit_through` right after the epoch check, so a test can stall a
    /// writer between that check and its first store into the ring.
    static AFTER_COMMIT_CHECK: std::cell::RefCell<Option<Box<dyn FnMut()>>> = const { std::cell::RefCell::new(None) };
    /// Runs once when a writer-side step finds the header lock held by a live process and keeps
    /// waiting instead of taking it.
    static WAITING_FOR_LIVE_HOLDER: std::cell::RefCell<Option<Box<dyn FnMut()>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
type TestHookCell = std::cell::RefCell<Option<Box<dyn FnMut()>>>;

#[cfg(test)]
fn run_test_hook(hook: &'static std::thread::LocalKey<TestHookCell>) {
    hook.with(|hook| {
        if let Some(hook) = hook.borrow_mut().as_mut() {
            hook();
        }
    });
}

/// The header lock held by one writer-side step; released on drop.
struct WriterLock(Arc<Region>);

impl WriterLock {
    fn acquire(region: &Arc<Region>) -> Self {
        let flags = &region.header().flags;
        let me = lock_owner_bits(std::process::id());
        let started = std::time::Instant::now();
        let mut spins = 0u32;
        let mut backoff = std::time::Duration::from_millis(1);
        #[cfg(test)]
        let mut reported = false;
        let mut current = flags.load(Ordering::Relaxed);
        loop {
            let held = current & HEADER_WRITER_LOCK != 0;
            // Free, or held by a process that is gone: either way the lock is taken by one CAS that
            // also names this process, so two waiters can never both take over a dead holder.
            let take = !held
                || (started.elapsed() >= WRITER_LOCK_STEAL_AFTER
                    && lock_holder_is_gone(lock_owner(current)));
            if take {
                let locked = (current & !HEADER_WRITER_LOCK_OWNER) | HEADER_WRITER_LOCK | me;
                match flags.compare_exchange_weak(
                    current,
                    locked,
                    Ordering::Acquire,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => break,
                    Err(actual) => {
                        current = actual;
                        continue;
                    }
                }
            }
            if started.elapsed() < WRITER_LOCK_STEAL_AFTER {
                spins = spins.saturating_add(1);
                if spins < 64 {
                    std::hint::spin_loop();
                } else {
                    std::thread::yield_now();
                }
            } else {
                // A live holder: stopped, traced or descheduled inside its step. It will finish the
                // step, so wait for it, without burning a core while it cannot run.
                #[cfg(test)]
                if !std::mem::replace(&mut reported, true) {
                    run_test_hook(&WAITING_FOR_LIVE_HOLDER);
                }
                std::thread::sleep(backoff);
                backoff = (backoff * 2).min(WRITER_LOCK_BACKOFF_MAX);
            }
            current = flags.load(Ordering::Relaxed);
        }
        Self(Arc::clone(region))
    }
}

impl Drop for WriterLock {
    fn drop(&mut self) {
        self.0.header().flags.fetch_and(
            !(HEADER_WRITER_LOCK | HEADER_WRITER_LOCK_OWNER),
            Ordering::Release,
        );
    }
}

/// Whether the process that holds the header lock can no longer release it. `0` is a holder that
/// recorded no pid (an older build), presumed dead once the caller waited [`WRITER_LOCK_STEAL_AFTER`].
/// This process is never gone: a thread of it inside a step always leaves it, even by unwinding.
fn lock_holder_is_gone(pid: u32) -> bool {
    if pid == 0 {
        return true;
    }
    if pid == std::process::id() {
        return false;
    }
    process_is_gone(pid)
}

#[cfg(unix)]
fn process_is_gone(pid: u32) -> bool {
    let Ok(raw) = libc::pid_t::try_from(pid) else {
        return true;
    };
    // SAFETY: signal 0 only checks that the pid exists and may be signalled.
    if unsafe { libc::kill(raw, 0) } != 0 {
        // EPERM: a live process of another user; anything else (ESRCH) is no process at all.
        return std::io::Error::last_os_error().raw_os_error() != Some(libc::EPERM);
    }
    process_is_zombie(raw)
}

/// A killed holder its parent has not reaped yet still answers `kill(pid, 0)`, but runs no code.
#[cfg(target_os = "linux")]
fn process_is_zombie(pid: libc::pid_t) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| {
            stat.rsplit_once(')')
                .map(|(_, rest)| rest.trim_start().starts_with(['Z', 'X']))
        })
        .unwrap_or(false)
}

/// `proc_pidinfo` answers nothing for a zombie (measured: `PROC_PIDTBSDINFO` and
/// `PROC_PIDT_SHORTBSDINFO` both return 0 for one), so the state comes from `sysctl(KERN_PROC_PID)`, the
/// row `ps` reads. libc binds no `struct kinfo_proc` for Apple targets; its size and the `p_stat`
/// offset are the same on arm64 and x86_64 (see `src-tauri/src/terminal/foreground/macos.rs`).
#[cfg(target_os = "macos")]
fn process_is_zombie(pid: libc::pid_t) -> bool {
    const KINFO_PROC_SIZE: usize = 648;
    /// `kp_proc.p_stat`, one byte after the leading union, two pointers and `p_flag`.
    const P_STAT: usize = 36;
    /// `SZOMB` in `<sys/proc.h>`.
    const SZOMB: u8 = 5;
    let mut mib = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PID, pid];
    let mut record = [0u8; KINFO_PROC_SIZE];
    let mut len: libc::size_t = KINFO_PROC_SIZE;
    // SAFETY: `record` holds one kinfo_proc; the kernel writes at most `len` bytes.
    let read = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            4,
            record.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    read == 0 && len == KINFO_PROC_SIZE && record[P_STAT] == SZOMB
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn process_is_zombie(_pid: libc::pid_t) -> bool {
    false
}

/// Only shared-memory logs cross a process boundary, and they are Unix-only.
#[cfg(not(unix))]
fn process_is_gone(_pid: u32) -> bool {
    true
}

/// The 64-byte header at the start of every backing. All fields are atomics because a shared
/// mapping is read and written by two processes.
#[repr(C)]
struct Header {
    magic: AtomicU32,
    version: AtomicU32,
    capacity: AtomicU32,
    /// `HEADER_LOST_SINCE_CHECKPOINT | HEADER_READ_IN_PROGRESS`.
    flags: AtomicU32,
    writer_epoch: AtomicU64,
    /// Absolute, monotonic end of the last published record.
    write_offset: AtomicU64,
    next_seq: AtomicU64,
    checkpoint_floor: AtomicU64,
    /// Absolute offset of the oldest intact record (always a record boundary).
    tail_offset: AtomicU64,
    writer_role: AtomicU32,
    writer_pid: AtomicU32,
}

const _: () = assert!(std::mem::size_of::<Header>() == HEADER_LEN);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum WriterRole {
    None = 0,
    Keeper = 1,
    Daemon = 2,
}

impl WriterRole {
    fn from_raw(raw: u32) -> Result<Self, RawLogError> {
        match raw {
            0 => Ok(Self::None),
            1 => Ok(Self::Keeper),
            2 => Ok(Self::Daemon),
            _ => Err(RawLogError::Corrupt("unknown writer role")),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RawLogError {
    #[error("raw log capacity {0} is not a power of two of at least {MIN_CAPACITY} bytes")]
    InvalidCapacity(usize),
    #[error("a record with {len} payload bytes does not fit a {capacity}-byte raw log")]
    RecordTooLarge { len: usize, capacity: usize },
    #[error("this handle does not hold the writer role")]
    NotWriter,
    #[error("writer fenced: granted epoch {granted}, current epoch {current}")]
    Fenced { granted: u64, current: u64 },
    #[error("the writer role is held by {0:?}")]
    RoleHeld(WriterRole),
    #[error("record sequence {requested} is below the next sequence {next}")]
    SequenceRegressed { requested: u64, next: u64 },
    #[error("cursor {cursor} is ahead of the write offset {write_offset}")]
    CursorAhead { cursor: u64, write_offset: u64 },
    #[error("raw log is corrupt: {0}")]
    Corrupt(&'static str),
    #[error("raw log shared memory: {0}")]
    Io(#[from] std::io::Error),
}

/// A replay-gap boundary carried by a record (the hub's `ReplayGap`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SeqGap {
    pub requested_after: u64,
    pub available_from: u64,
}

/// What a record carries besides its payload.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RecordMeta {
    /// Explicit sequence (snapshot import); `None` takes `next_seq`. Never below `next_seq`.
    pub seq: Option<u64>,
    pub read_timestamp: Option<u64>,
    pub replay_gap: Option<SeqGap>,
}

impl RecordMeta {
    fn flags(&self) -> u32 {
        let mut flags = 0;
        if self.read_timestamp.is_some() {
            flags |= RECORD_READ_TIMESTAMP;
        }
        if self.replay_gap.is_some() {
            flags |= RECORD_REPLAY_GAP;
        }
        flags
    }

    /// Encoded metadata: at most three `u64`.
    fn encode(&self) -> ([u8; 24], usize) {
        let mut out = [0u8; 24];
        let mut len = 0;
        if let Some(ts) = self.read_timestamp {
            out[len..len + 8].copy_from_slice(&ts.to_le_bytes());
            len += 8;
        }
        if let Some(gap) = self.replay_gap {
            out[len..len + 8].copy_from_slice(&gap.requested_after.to_le_bytes());
            out[len + 8..len + 16].copy_from_slice(&gap.available_from.to_le_bytes());
            len += 16;
        }
        (out, len)
    }
}

fn meta_len(flags: u32) -> usize {
    let mut len = 0;
    if flags & RECORD_READ_TIMESTAMP != 0 {
        len += 8;
    }
    if flags & RECORD_REPLAY_GAP != 0 {
        len += 16;
    }
    len
}

/// Bytes a record occupies in the ring: header, metadata and payload, padded to [`RECORD_ALIGN`].
pub fn record_size(meta_and_payload_len: usize) -> usize {
    (RECORD_HEADER_LEN + meta_and_payload_len).div_ceil(RECORD_ALIGN) * RECORD_ALIGN
}

/// The smallest valid shared-memory capacity (a power of two) holding `min_bytes`.
pub fn capacity_for(min_bytes: usize) -> usize {
    min_bytes.max(MIN_CAPACITY).next_power_of_two()
}

fn validate_shm_capacity(capacity: usize) -> Result<(), RawLogError> {
    if capacity < MIN_CAPACITY || !capacity.is_power_of_two() || capacity > u32::MAX as usize {
        return Err(RawLogError::InvalidCapacity(capacity));
    }
    Ok(())
}

/// A parsed record header.
#[derive(Clone, Copy)]
struct RawHeader {
    seq: u64,
    len: usize,
    flags: u32,
}

impl RawHeader {
    fn parse(bytes: &[u8]) -> Self {
        Self {
            seq: u64::from_le_bytes(bytes[0..8].try_into().expect("8 bytes")),
            len: u32::from_le_bytes(bytes[8..12].try_into().expect("4 bytes")) as usize,
            flags: u32::from_le_bytes(bytes[12..16].try_into().expect("4 bytes")),
        }
    }

    fn encode(&self) -> [u8; RECORD_HEADER_LEN] {
        let mut out = [0u8; RECORD_HEADER_LEN];
        out[0..8].copy_from_slice(&self.seq.to_le_bytes());
        out[8..12].copy_from_slice(&(self.len as u32).to_le_bytes());
        out[12..16].copy_from_slice(&self.flags.to_le_bytes());
        out
    }

    /// Ring footprint, validated against the capacity (the header may come from another process).
    fn size(&self, capacity: usize) -> Result<usize, RawLogError> {
        if self.flags & !KNOWN_RECORD_FLAGS != 0 {
            return Err(RawLogError::Corrupt("unknown record flags"));
        }
        let size = record_size(meta_len(self.flags) + self.len);
        if size > capacity {
            return Err(RawLogError::Corrupt("record larger than the ring"));
        }
        Ok(size)
    }

    fn meta(&self, body: &[u8]) -> (Option<u64>, Option<SeqGap>) {
        let word = |at: usize| u64::from_le_bytes(body[at..at + 8].try_into().expect("8 bytes"));
        let mut at = 0;
        let read_timestamp = (self.flags & RECORD_READ_TIMESTAMP != 0).then(|| {
            at += 8;
            word(at - 8)
        });
        let replay_gap = (self.flags & RECORD_REPLAY_GAP != 0).then(|| SeqGap {
            requested_after: word(at),
            available_from: word(at + 8),
        });
        (read_timestamp, replay_gap)
    }
}

enum Backing {
    /// `std::alloc::alloc` with this layout; only the header is initialised.
    Heap { layout: std::alloc::Layout },
    #[cfg(unix)]
    Shm { fd: OwnedFd },
}

/// The mapped header + data. Accessed only through raw pointers so the writer and readers (in this
/// or another process) can share it.
struct Region {
    base: NonNull<u8>,
    len: usize,
    capacity: usize,
    backing: Backing,
}

// SAFETY: the region is a plain memory block; every shared mutation goes through the header
// atomics, and data-byte races are resolved by the seqlock protocol described in the module docs.
unsafe impl Send for Region {}
unsafe impl Sync for Region {}

impl Drop for Region {
    fn drop(&mut self) {
        match &self.backing {
            Backing::Heap { layout } => {
                // SAFETY: `base` came from `std::alloc::alloc(*layout)` in `Region::heap`.
                unsafe { std::alloc::dealloc(self.base.as_ptr(), *layout) }
            }
            #[cfg(unix)]
            Backing::Shm { .. } => {
                // SAFETY: `base`/`len` are exactly the mapping `shm::map` created.
                unsafe {
                    libc::munmap(self.base.as_ptr().cast(), self.len);
                }
            }
        }
    }
}

impl Region {
    fn heap(capacity: usize) -> Self {
        let layout = std::alloc::Layout::from_size_align(HEADER_LEN + capacity, HEADER_LEN)
            .expect("a heap raw log capacity fits a layout");
        // Uninitialised on purpose: a zeroed allocation (calloc) touches every page of reused
        // memory. Readers never look above `write_offset`, and every byte below it was written.
        // SAFETY: the layout has a non-zero size.
        let raw = unsafe { std::alloc::alloc(layout) };
        let base = NonNull::new(raw).unwrap_or_else(|| std::alloc::handle_alloc_error(layout));
        // SAFETY: the header is the first 64 bytes of the fresh block; zero it before any atomic
        // in it is touched.
        unsafe { std::ptr::write_bytes(base.as_ptr(), 0, HEADER_LEN) };
        Self {
            base,
            len: HEADER_LEN + capacity,
            capacity,
            backing: Backing::Heap { layout },
        }
    }

    fn header(&self) -> &Header {
        // SAFETY: the region starts with a 64-byte, 8-aligned header that lives as long as `self`.
        unsafe { &*self.base.as_ptr().cast::<Header>() }
    }

    fn data(&self) -> *mut u8 {
        // SAFETY: the data area follows the header inside the same block.
        unsafe { self.base.as_ptr().add(HEADER_LEN) }
    }

    fn init_header(&self, capacity: usize) {
        let h = self.header();
        h.version.store(VERSION, Ordering::Relaxed);
        h.capacity.store(capacity as u32, Ordering::Relaxed);
        h.flags.store(0, Ordering::Relaxed);
        h.writer_epoch.store(0, Ordering::Relaxed);
        h.write_offset.store(0, Ordering::Relaxed);
        h.next_seq.store(1, Ordering::Relaxed);
        h.checkpoint_floor.store(0, Ordering::Relaxed);
        h.tail_offset.store(0, Ordering::Relaxed);
        h.writer_role.store(0, Ordering::Relaxed);
        h.writer_pid.store(0, Ordering::Relaxed);
        h.magic.store(MAGIC, Ordering::Release);
    }

    /// The ring in use: the capacity, or a smaller power of two a shared-memory log grows from.
    fn ring(&self) -> usize {
        match (self.header().flags.load(Ordering::Acquire) & RING_SHIFT_MASK) >> RING_SHIFT_POS {
            0 => self.capacity,
            shift => 1 << shift,
        }
    }

    /// Copies `out.len()` bytes starting at absolute offset `start`, wrapping at `ring`.
    fn copy_out(&self, start: u64, out: &mut [u8], ring: usize) {
        let phys = (start % ring as u64) as usize;
        let first = out.len().min(ring - phys);
        // SAFETY: both ranges lie inside the data area; see the seqlock note for the race.
        unsafe {
            std::ptr::copy_nonoverlapping(self.data().add(phys), out.as_mut_ptr(), first);
            std::ptr::copy_nonoverlapping(
                self.data(),
                out.as_mut_ptr().add(first),
                out.len() - first,
            );
        }
    }

    /// Zeroes `len` bytes at physical position `phys`; the caller guarantees no wrap.
    fn zero_at(&self, phys: usize, len: usize) {
        debug_assert!(phys + len <= self.capacity);
        // SAFETY: in bounds by the caller's guarantee; only the writer calls this.
        unsafe { std::ptr::write_bytes(self.data().add(phys), 0, len) }
    }

    /// Writes `bytes` at physical position `phys`; the caller guarantees no wrap.
    fn write_at(&self, phys: usize, bytes: &[u8]) {
        debug_assert!(phys + bytes.len() <= self.capacity);
        // SAFETY: in bounds by the caller's guarantee; only the writer calls this.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), self.data().add(phys), bytes.len()) }
    }

    /// A view of `len` bytes at physical position `phys` (no wrap).
    ///
    /// # Safety
    /// Only sound while no writer can overwrite the range: the caller holds the writer role.
    unsafe fn slice(&self, phys: usize, len: usize) -> &[u8] {
        std::slice::from_raw_parts(self.data().add(phys), len)
    }
}

/// A gap a reader must deliver (and reset its parser for) before any byte that follows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawLogGap {
    pub reason: GapReason,
    /// Bytes between the reader's cursor and the oldest intact record (0 when unknown).
    pub lost: u64,
    /// Where reading resumed.
    pub resume_offset: u64,
    /// Client-visible form: the last sequence the reader had, when the read was by sequence.
    pub requested_after_seq: Option<u64>,
    /// First sequence available after the gap (`next_seq` when nothing is retained).
    pub available_from_seq: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GapReason {
    /// The writer lapped the reader's cursor.
    Lapped,
    /// Bytes above the last committed checkpoint were overwritten.
    LostSinceCheckpoint,
    /// The requested sequence is no longer (or never was) in the ring.
    SequenceEvicted,
}

/// One record copied out of the ring.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub offset: u64,
    pub seq: u64,
    pub read_timestamp: Option<u64>,
    pub replay_gap: Option<SeqGap>,
    pub bytes: Vec<u8>,
}

/// The result of one read: the gap (if any) comes before every record in `records`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadBatch {
    pub gap: Option<RawLogGap>,
    pub records: Vec<Record>,
    /// Pass back as the next cursor.
    pub next_cursor: u64,
}

/// One record borrowed from the writer's own ring ([`RawLog::records`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordRef<'a> {
    pub offset: u64,
    pub seq: u64,
    pub read_timestamp: Option<u64>,
    pub replay_gap: Option<SeqGap>,
    pub bytes: &'a [u8],
}

/// What one append did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Appended {
    pub seq: u64,
    pub offset: u64,
    pub end: u64,
    /// Records (not padding) the append overwrote, and their payload bytes.
    pub evicted_records: usize,
    pub evicted_payload_bytes: usize,
}

/// A record dropped by [`RawLog::pop_oldest`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Evicted {
    pub seq: u64,
    pub payload_len: usize,
}

/// Read-only handle: cheap to clone, `Send + Sync`, usable from any thread or process that maps
/// the log. Every method is also available on [`RawLog`] through `Deref`.
#[derive(Clone)]
pub struct RawLogReader {
    region: Arc<Region>,
}

impl RawLogReader {
    fn h(&self) -> &Header {
        self.region.header()
    }

    pub fn capacity(&self) -> usize {
        self.region.capacity
    }

    /// The ring in use, at most [`Self::capacity`]; see the module docs on growth.
    pub fn ring_capacity(&self) -> usize {
        self.region.ring()
    }

    pub fn write_offset(&self) -> u64 {
        self.h().write_offset.load(Ordering::Acquire)
    }

    pub fn tail_offset(&self) -> u64 {
        self.h().tail_offset.load(Ordering::Acquire)
    }

    /// The sequence the next record will carry.
    pub fn next_seq(&self) -> u64 {
        self.h().next_seq.load(Ordering::Acquire)
    }

    pub fn writer_epoch(&self) -> u64 {
        self.h().writer_epoch.load(Ordering::Acquire)
    }

    /// The current writer role and its pid (`0` when none).
    pub fn writer(&self) -> Result<(WriterRole, u32), RawLogError> {
        let role = WriterRole::from_raw(self.h().writer_role.load(Ordering::Acquire))?;
        Ok((role, self.h().writer_pid.load(Ordering::Acquire)))
    }

    pub fn checkpoint_floor(&self) -> u64 {
        self.h().checkpoint_floor.load(Ordering::SeqCst)
    }

    pub fn lost_since_checkpoint(&self) -> bool {
        self.h().flags.load(Ordering::SeqCst) & HEADER_LOST_SINCE_CHECKPOINT != 0
    }

    /// Set by a writer around a `read()` that lands directly in the ring (todo 21).
    pub fn read_in_progress(&self) -> bool {
        self.h().flags.load(Ordering::Acquire) & HEADER_READ_IN_PROGRESS != 0
    }

    pub fn is_empty(&self) -> bool {
        self.tail_offset() >= self.write_offset()
    }

    /// Records from `cursor` (a `next_cursor` this log returned, or `0`), copying at most about
    /// `max_bytes` (always at least one whole record when one is available).
    pub fn read(&self, cursor: u64, max_bytes: usize) -> Result<ReadBatch, RawLogError> {
        let capacity = self.region.capacity;
        let mut want = max_bytes.max(RECORD_HEADER_LEN);
        loop {
            let published = self.h().write_offset.load(Ordering::Acquire);
            let tail = self.h().tail_offset.load(Ordering::Acquire);
            // A tail beyond the write offset is a writer jumping to the ring start: the window is
            // empty at the tail.
            let write_offset = published.max(tail);
            if cursor > write_offset {
                return Err(RawLogError::CursorAhead {
                    cursor,
                    write_offset,
                });
            }
            let start = cursor.max(tail);
            let end = write_offset.min(start.saturating_add(want as u64));
            // Loaded after the write offset: a size published before the records being read is
            // seen here, and one published during the copy is caught by the re-load below.
            let ring = self.region.ring();
            let mut copied = vec![0u8; (end - start) as usize];
            self.region.copy_out(start, &mut copied, ring);
            fence(Ordering::Acquire);
            if self.region.ring() != ring {
                continue;
            }
            let tail_after = self.h().tail_offset.load(Ordering::Relaxed);
            let (start, copied) = if tail_after > start {
                if tail_after >= end {
                    continue;
                }
                (tail_after, copied[(tail_after - start) as usize..].to_vec())
            } else {
                (start, copied)
            };

            let mut records = Vec::new();
            let mut pos = 0usize;
            let mut incomplete_needs = None;
            while pos < copied.len() {
                if copied.len() - pos < RECORD_HEADER_LEN {
                    incomplete_needs = Some(pos + RECORD_HEADER_LEN);
                    break;
                }
                let header = RawHeader::parse(&copied[pos..]);
                let size = header.size(capacity)?;
                if copied.len() - pos < size {
                    incomplete_needs = Some(pos + size);
                    break;
                }
                if header.flags & RECORD_PADDING == 0 {
                    let body = &copied[pos + RECORD_HEADER_LEN..pos + size];
                    let meta = meta_len(header.flags);
                    let (read_timestamp, replay_gap) = header.meta(body);
                    records.push(Record {
                        offset: start + pos as u64,
                        seq: header.seq,
                        read_timestamp,
                        replay_gap,
                        bytes: body[meta..meta + header.len].to_vec(),
                    });
                }
                pos += size;
            }
            if records.is_empty() {
                if let Some(needs) = incomplete_needs {
                    if needs > want {
                        want = needs;
                        continue;
                    }
                }
            }
            let gap = (cursor < start).then(|| RawLogGap {
                reason: GapReason::Lapped,
                lost: start - cursor,
                resume_offset: start,
                requested_after_seq: None,
                available_from_seq: records.first().map(|record| record.seq),
            });
            return Ok(ReadBatch {
                gap,
                records,
                next_cursor: start + pos as u64,
            });
        }
    }

    /// Every retained record with a sequence above `after_seq`, for a client that persisted a
    /// chunk sequence (the wire's `afterSequence`) rather than a byte cursor. Copies the whole
    /// window (at most the capacity). Reports a gap when records between `after_seq` and the
    /// oldest retained one are gone, or when `after_seq` names a sequence this log never issued.
    pub fn read_after_seq(&self, after_seq: u64) -> Result<ReadBatch, RawLogError> {
        let batch = self.read(self.tail_offset(), self.region.capacity)?;
        let next_seq = self.next_seq();
        let first = batch.records.first().map_or(next_seq, |record| record.seq);
        let gap = (after_seq.saturating_add(1) < first || after_seq.saturating_add(1) > next_seq)
            .then(|| RawLogGap {
                reason: GapReason::SequenceEvicted,
                lost: 0,
                resume_offset: batch
                    .records
                    .first()
                    .map_or(batch.next_cursor, |r| r.offset),
                requested_after_seq: Some(after_seq),
                available_from_seq: Some(first),
            });
        let records = batch
            .records
            .into_iter()
            .filter(|record| gap.is_some() || record.seq > after_seq)
            .collect();
        Ok(ReadBatch {
            gap,
            records,
            next_cursor: batch.next_cursor,
        })
    }

    /// Records from the last committed checkpoint, with an explicit gap first when anything above
    /// the checkpoint was overwritten.
    pub fn resume_from_checkpoint(&self, max_bytes: usize) -> Result<ReadBatch, RawLogError> {
        let floor = self.checkpoint_floor();
        let mut batch = self.read(floor, max_bytes)?;
        if self.lost_since_checkpoint() || batch.gap.is_some() {
            let resume_offset = batch.gap.map_or(floor, |gap| gap.resume_offset);
            batch.gap = Some(RawLogGap {
                reason: GapReason::LostSinceCheckpoint,
                lost: resume_offset - floor,
                resume_offset,
                requested_after_seq: None,
                available_from_seq: batch.records.first().map(|record| record.seq),
            });
        }
        Ok(batch)
    }
}

#[derive(Debug, Clone, Copy)]
struct Grant {
    epoch: u64,
}

/// A handle that may hold the writer role. Reading goes through [`RawLogReader`] (`Deref`).
pub struct RawLog {
    shared: RawLogReader,
    grant: Option<Grant>,
    /// Physical data bytes `[0, initialised)` hold initialised memory. A heap ring is allocated
    /// without a zero fill, so `begin_record` zeroes a slot's bytes above this mark before
    /// [`RecordSlot::payload_mut`] can hand them out; shared memory starts zeroed (`ftruncate`).
    initialised: usize,
}

impl std::ops::Deref for RawLog {
    type Target = RawLogReader;

    fn deref(&self) -> &RawLogReader {
        &self.shared
    }
}

impl std::fmt::Debug for RawLog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RawLog")
            .field("capacity", &self.capacity())
            .field("tail_offset", &self.tail_offset())
            .field("write_offset", &self.write_offset())
            .field("next_seq", &self.next_seq())
            .field("writer", &self.grant.is_some())
            .finish()
    }
}

impl RawLog {
    /// An in-process log of at least `min_capacity` ring bytes (at least [`MIN_CAPACITY`],
    /// rounded up to [`RECORD_ALIGN`], clamped like [`heap_capacity_for_payload`]), owned and
    /// written by this process as [`WriterRole::Daemon`]. Size it for a payload budget with
    /// [`heap_capacity_for_payload`].
    pub fn heap(min_capacity: usize) -> Self {
        let capacity = min_capacity
            .clamp(MIN_CAPACITY, MAX_HEAP_PAYLOAD + MAX_RECORD_OVERHEAD)
            .div_ceil(RECORD_ALIGN)
            * RECORD_ALIGN;
        let region = Region::heap(capacity);
        region.init_header(capacity);
        let mut log = Self {
            shared: RawLogReader {
                region: Arc::new(region),
            },
            grant: None,
            initialised: 0,
        };
        log.claim_writer(WriterRole::Daemon)
            .expect("a fresh heap log has no writer");
        log
    }

    /// A fresh shared-memory log with no writer. Send [`Self::shm_fd`] to the peer, then claim.
    #[cfg(unix)]
    pub fn create_shm(capacity: usize) -> Result<Self, RawLogError> {
        validate_shm_capacity(capacity)?;
        let fd = shm::create(HEADER_LEN + capacity)?;
        let (base, len) = shm::map(&fd, HEADER_LEN + capacity)?;
        let region = Region {
            base,
            len,
            capacity,
            backing: Backing::Shm { fd },
        };
        region.init_header(capacity);
        if capacity > SHM_INITIAL_CAPACITY {
            // Nobody else holds the fd yet, so a plain store is the whole publication.
            region.header().flags.store(
                SHM_INITIAL_CAPACITY.trailing_zeros() << RING_SHIFT_POS,
                Ordering::Release,
            );
        }
        Ok(Self {
            shared: RawLogReader {
                region: Arc::new(region),
            },
            grant: None,
            initialised: capacity,
        })
    }

    /// Maps a log received over `SCM_RIGHTS`, validating its header.
    #[cfg(unix)]
    pub fn open_shm(fd: OwnedFd) -> Result<Self, RawLogError> {
        let size = shm::size(&fd)?;
        if size < HEADER_LEN + MIN_CAPACITY {
            return Err(RawLogError::Corrupt("shared memory object too small"));
        }
        let (base, len) = shm::map(&fd, size)?;
        let mut region = Region {
            base,
            len,
            capacity: 0,
            backing: Backing::Shm { fd },
        };
        let h = region.header();
        if h.magic.load(Ordering::Acquire) != MAGIC {
            return Err(RawLogError::Corrupt("bad magic"));
        }
        if h.version.load(Ordering::Acquire) != VERSION {
            return Err(RawLogError::Corrupt("unsupported version"));
        }
        let capacity = h.capacity.load(Ordering::Acquire) as usize;
        validate_shm_capacity(capacity)?;
        if HEADER_LEN + capacity > len {
            return Err(RawLogError::Corrupt("capacity exceeds the mapping"));
        }
        region.capacity = capacity;
        let ring = region.ring();
        if !(MIN_CAPACITY..=capacity).contains(&ring) {
            return Err(RawLogError::Corrupt("ring size outside the capacity"));
        }
        Ok(Self {
            shared: RawLogReader {
                region: Arc::new(region),
            },
            grant: None,
            initialised: capacity,
        })
    }

    /// The shared-memory fd to send to a peer (`None` for a heap log).
    #[cfg(unix)]
    pub fn shm_fd(&self) -> Option<BorrowedFd<'_>> {
        match &self.shared.region.backing {
            Backing::Shm { fd } => Some(fd.as_fd()),
            Backing::Heap { .. } => None,
        }
    }

    pub fn reader(&self) -> RawLogReader {
        self.shared.clone()
    }

    /// Takes the writer role if nobody holds it. Returns the granted epoch.
    pub fn claim_writer(&mut self, role: WriterRole) -> Result<u64, RawLogError> {
        assert_ne!(role, WriterRole::None, "claim a real role");
        let _lock = self.lock_writer();
        self.h()
            .writer_role
            .compare_exchange(0, role as u32, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|current| {
                WriterRole::from_raw(current).map_or_else(|e| e, RawLogError::RoleHeld)
            })?;
        Ok(self.start_writing())
    }

    /// Takes the role from `expected`, which the caller has proved is no longer writing (explicit
    /// release, or its connection reached EOF). The epoch bump fences the old writer.
    ///
    /// `stale_slot_payload` is the largest payload the old writer may have reserved a slot for and
    /// still be copying into (`0` when it cannot hold one). That many bytes, at either place such a
    /// slot can sit, are published as padding before the new writer appends, so a late copy into the
    /// slot lands in bytes no reader parses instead of in the new writer's records.
    pub fn take_over_writer(
        &mut self,
        expected: WriterRole,
        role: WriterRole,
        stale_slot_payload: usize,
    ) -> Result<u64, RawLogError> {
        assert_ne!(role, WriterRole::None, "take over as a real role");
        let _lock = self.lock_writer();
        self.h()
            .writer_role
            .compare_exchange(
                expected as u32,
                role as u32,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .map_err(|current| {
                WriterRole::from_raw(current).map_or_else(|e| e, RawLogError::RoleHeld)
            })?;
        let epoch = self.start_writing();
        self.fence_stale_slot(stale_slot_payload)?;
        Ok(epoch)
    }

    fn lock_writer(&self) -> WriterLock {
        WriterLock::acquire(&self.shared.region)
    }

    /// Publishes padding over the slot a fenced writer may still be copying into: at the write
    /// offset, or (when it did not fit before the wrap point) at the ring start after a tail pad.
    /// Called under the writer lock by the new writer.
    fn fence_stale_slot(&mut self, payload: usize) -> Result<(), RawLogError> {
        if payload == 0 {
            return Ok(());
        }
        let capacity = self.ring_capacity();
        let slot = record_size(MAX_META_LEN + payload);
        if slot > capacity {
            // `begin_record` refuses a slot this large, so the old writer cannot hold one.
            return Ok(());
        }
        let write_offset = self.h().write_offset.load(Ordering::Relaxed);
        let phys = (write_offset % capacity as u64) as usize;
        let to_end = capacity - phys;
        // A slot that did not fit before the wrap point sits at the ring start, and is at most what
        // the ring leaves there (a larger one would have jumped, moving the write offset we read).
        let (first, second) = if slot <= to_end {
            (slot, 0)
        } else {
            (to_end, slot.min(capacity - to_end))
        };
        self.evict_to((write_offset + (first + second) as u64).saturating_sub(capacity as u64))?;
        self.write_padding(phys, first);
        if second > 0 {
            self.write_padding(0, second);
        }
        self.h()
            .write_offset
            .store(write_offset + (first + second) as u64, Ordering::Release);
        Ok(())
    }

    /// Writes a padding record of `size` ring bytes at physical `phys` (no wrap).
    fn write_padding(&mut self, phys: usize, size: usize) {
        let end = phys + size;
        if end > self.initialised {
            self.shared
                .region
                .zero_at(self.initialised, end - self.initialised);
            self.initialised = end;
        }
        let padding = RawHeader {
            seq: 0,
            len: size - RECORD_HEADER_LEN,
            flags: RECORD_PADDING,
        };
        self.shared.region.write_at(phys, &padding.encode());
        self.shared
            .region
            .zero_at(phys + RECORD_HEADER_LEN, padding.len);
    }

    fn start_writing(&mut self) -> u64 {
        let h = self.shared.region.header();
        let epoch = h.writer_epoch.fetch_add(1, Ordering::AcqRel) + 1;
        h.writer_pid.store(std::process::id(), Ordering::Release);
        // A writer that died mid-jump left the tail past the write offset: the window is empty at
        // the tail, so publish that before appending.
        let tail = h.tail_offset.load(Ordering::Acquire);
        if tail > h.write_offset.load(Ordering::Acquire) {
            h.write_offset.store(tail, Ordering::Release);
        }
        self.grant = Some(Grant { epoch });
        epoch
    }

    /// Gives the role back (`X -> none`).
    pub fn release_writer(&mut self) -> Result<(), RawLogError> {
        let _lock = self.lock_writer();
        self.check()?;
        let h = self.shared.region.header();
        h.writer_pid.store(0, Ordering::Release);
        h.writer_role
            .store(WriterRole::None as u32, Ordering::Release);
        self.grant = None;
        Ok(())
    }

    /// Whether this handle still holds the role under the epoch it was granted.
    pub fn is_current_writer(&self) -> bool {
        self.check().is_ok()
    }

    fn check(&self) -> Result<Grant, RawLogError> {
        let grant = self.grant.ok_or(RawLogError::NotWriter)?;
        let current = self.writer_epoch();
        if current != grant.epoch {
            return Err(RawLogError::Fenced {
                granted: grant.epoch,
                current,
            });
        }
        Ok(grant)
    }

    /// Sets the sequence the next record takes, e.g. to the base of an imported screen seed.
    /// Moving it backwards is refused while records are retained (it would duplicate sequences).
    pub fn set_next_seq(&mut self, seq: u64) -> Result<(), RawLogError> {
        let _lock = self.lock_writer();
        self.check()?;
        let next = self.next_seq();
        if seq < next && !self.is_empty() {
            return Err(RawLogError::SequenceRegressed {
                requested: seq,
                next,
            });
        }
        self.h().next_seq.store(seq, Ordering::Release);
        Ok(())
    }

    pub fn set_read_in_progress(&mut self, on: bool) -> Result<(), RawLogError> {
        let _lock = self.lock_writer();
        self.check()?;
        if on {
            self.h()
                .flags
                .fetch_or(HEADER_READ_IN_PROGRESS, Ordering::AcqRel);
        } else {
            self.h()
                .flags
                .fetch_and(!HEADER_READ_IN_PROGRESS, Ordering::AcqRel);
        }
        Ok(())
    }

    /// Commits a checkpoint floor (any handle: the checkpoint owner need not be the writer). Clears
    /// `lost_since_checkpoint` unless the tail is already past `offset`. A race with a writer can
    /// leave the flag set spuriously, never cleared wrongly: a resume then reports a gap that was
    /// not needed, never hides one.
    pub fn set_checkpoint_floor(&self, offset: u64) {
        let h = self.h();
        h.checkpoint_floor.store(offset, Ordering::SeqCst);
        h.flags
            .fetch_and(!HEADER_LOST_SINCE_CHECKPOINT, Ordering::SeqCst);
        if h.tail_offset.load(Ordering::SeqCst) > offset {
            h.flags
                .fetch_or(HEADER_LOST_SINCE_CHECKPOINT, Ordering::SeqCst);
        }
    }

    /// Moves the tail (writer only). The release fence orders the store before the data writes
    /// that follow it, which is what lets readers detect torn copies.
    fn set_tail(&self, tail: u64) {
        let h = self.h();
        h.tail_offset.store(tail, Ordering::SeqCst);
        if tail > h.checkpoint_floor.load(Ordering::SeqCst) {
            h.flags
                .fetch_or(HEADER_LOST_SINCE_CHECKPOINT, Ordering::SeqCst);
        }
        fence(Ordering::Release);
    }

    fn header_at(&self, offset: u64) -> Result<(RawHeader, usize), RawLogError> {
        let ring_cap = self.ring_capacity();
        if ring_cap == 0 || ring_cap > self.capacity() {
            return Err(RawLogError::Corrupt("ring capacity exceeds mapped region"));
        }
        let phys = (offset % ring_cap as u64) as usize;
        if phys
            .checked_add(RECORD_HEADER_LEN)
            .is_none_or(|end| end > ring_cap)
        {
            return Err(RawLogError::Corrupt("record header crosses ring boundary"));
        }
        // SAFETY: the caller holds the writer role and `[phys..phys + RECORD_HEADER_LEN]` is
        // checked to lie within `ring_cap <= self.capacity()` (the mapped data length).
        let header = RawHeader::parse(unsafe { self.shared.region.slice(phys, RECORD_HEADER_LEN) });
        let size = header.size(self.capacity())?;
        if phys.checked_add(size).is_none_or(|end| end > ring_cap) {
            return Err(RawLogError::Corrupt("record crosses ring boundary"));
        }
        Ok((header, size))
    }

    /// Advances the tail past every record starting below `target`. A padding record is evicted
    /// together with the record after it: a reader's cursor can sit at a padding start (the write
    /// offset it last saw), and a tail resting just past the padding would report a gap to that
    /// reader although no record it needed was lost.
    fn evict_to(&self, target: u64) -> Result<(usize, usize), RawLogError> {
        self.evict_to_observing(target, |_| {})
    }

    fn evict_to_observing(
        &self,
        target: u64,
        mut on_evict: impl FnMut(&[u8]),
    ) -> Result<(usize, usize), RawLogError> {
        let old_tail = self.h().tail_offset.load(Ordering::Relaxed);
        let (tail, records, bytes) = self.eviction(target)?;
        if tail != old_tail {
            let ring_cap = self.ring_capacity() as u64;
            let mut cursor = old_tail;
            while cursor < tail {
                let (header, size) = self.header_at(cursor)?;
                if header.flags & RECORD_PADDING == 0 {
                    let phys = (cursor % ring_cap) as usize;
                    let payload_start = phys + RECORD_HEADER_LEN + meta_len(header.flags);
                    // SAFETY: the caller holds the writer role; non-padding records never wrap
                    // across the ring boundary, so `[payload_start..+len]` lies in the mapped ring.
                    let payload = unsafe { self.shared.region.slice(payload_start, header.len) };
                    on_evict(payload);
                }
                cursor += size as u64;
            }
            self.set_tail(tail);
        }
        Ok((records, bytes))
    }

    /// The tail [`Self::evict_to`] would leave for `target`, and the records and payload bytes it
    /// would drop, without moving anything.
    fn eviction(&self, target: u64) -> Result<(u64, usize, usize), RawLogError> {
        let write_offset = self.h().write_offset.load(Ordering::Relaxed);
        let mut tail = self.h().tail_offset.load(Ordering::Relaxed);
        let (mut records, mut bytes) = (0, 0);
        let mut after_padding = false;
        while (tail < target || after_padding) && tail < write_offset {
            let (header, size) = self.header_at(tail)?;
            after_padding = header.flags & RECORD_PADDING != 0;
            if !after_padding {
                records += 1;
                bytes += header.len;
            }
            tail += size as u64;
        }
        Ok((tail, records, bytes))
    }

    /// Doubles the ring (writer only, under the lock). The live window `[tail, write_offset)` lies
    /// in the last lap: the part of it that maps elsewhere under the doubled ring is copied there
    /// first, so every published record reads the same under either size, and only then is the new
    /// size published. Which part moves depends on the lap's parity: an odd lap keeps its older
    /// part and moves the newer one up; an even lap keeps the newer part and moves the older one up.
    fn grow(&self, ring: usize) -> usize {
        let h = self.h();
        let write_offset = h.write_offset.load(Ordering::Relaxed);
        let tail = h.tail_offset.load(Ordering::Relaxed).min(write_offset);
        let lap_start = write_offset - write_offset % ring as u64;
        let (from, to) = if (lap_start / ring as u64) % 2 == 1 {
            (tail.max(lap_start), write_offset)
        } else {
            (
                tail.max(lap_start.saturating_sub(ring as u64)),
                lap_start.min(write_offset),
            )
        };
        if from < to {
            let src = (from % ring as u64) as usize;
            let len = (to - from) as usize;
            // SAFETY: `[src, src + len)` lies in one lap of the old ring and its destination in the
            // upper half of the doubled one, both inside the data area and disjoint; only the
            // writer copies, and readers of the destination are fenced by the size re-check.
            unsafe {
                let data = self.shared.region.data();
                std::ptr::copy_nonoverlapping(data.add(src), data.add(src + ring), len);
            }
        }
        let grown = ring * 2;
        let shift = grown.trailing_zeros() << RING_SHIFT_POS;
        let mut flags = h.flags.load(Ordering::Relaxed);
        while let Err(current) = h.flags.compare_exchange_weak(
            flags,
            (flags & !RING_SHIFT_MASK) | shift,
            Ordering::SeqCst,
            Ordering::Relaxed,
        ) {
            flags = current;
        }
        // As for the tail: the size is published before any data write that reuses bytes only the
        // old size mapped.
        fence(Ordering::Release);
        grown
    }

    /// Drops the oldest record (and any padding before it). Used by a ring with a byte budget
    /// smaller than its capacity, such as the daemon hub's recovery window.
    pub fn pop_oldest(&mut self) -> Result<Option<Evicted>, RawLogError> {
        self.pop_oldest_observing(|_| {})
    }

    /// Like [`Self::pop_oldest`], invoking `on_evict` with the dropped record's payload bytes
    /// before moving the tail.
    pub fn pop_oldest_observing(
        &mut self,
        mut on_evict: impl FnMut(&[u8]),
    ) -> Result<Option<Evicted>, RawLogError> {
        let _lock = self.lock_writer();
        self.check()?;
        let write_offset = self.h().write_offset.load(Ordering::Relaxed);
        let mut tail = self.h().tail_offset.load(Ordering::Relaxed);
        let ring_cap = self.ring_capacity() as u64;
        while tail < write_offset {
            let (header, size) = self.header_at(tail)?;
            let record_offset = tail;
            tail += size as u64;
            if header.flags & RECORD_PADDING == 0 {
                let phys = (record_offset % ring_cap) as usize;
                let payload_start = phys + RECORD_HEADER_LEN + meta_len(header.flags);
                // SAFETY: `&mut self` owns the writer role and non-padding records never wrap.
                let payload = unsafe { self.shared.region.slice(payload_start, header.len) };
                on_evict(payload);
                self.set_tail(tail);
                return Ok(Some(Evicted {
                    seq: header.seq,
                    payload_len: header.len,
                }));
            }
        }
        if tail != self.h().tail_offset.load(Ordering::Relaxed) {
            self.set_tail(tail);
        }
        Ok(None)
    }

    /// Appends one record.
    pub fn append(&mut self, meta: &RecordMeta, payload: &[u8]) -> Result<Appended, RawLogError> {
        self.append_observing(meta, payload, |_| {})
    }

    /// Like [`Self::append`], invoking `on_evict` in stream order for every record dropped to make
    /// room in the ring.
    pub fn append_observing(
        &mut self,
        meta: &RecordMeta,
        payload: &[u8],
        on_evict: impl FnMut(&[u8]),
    ) -> Result<Appended, RawLogError> {
        let mut slot = self.begin_record_observing(meta, payload.len(), on_evict)?;
        slot.payload_mut().copy_from_slice(payload);
        slot.commit(payload.len())
    }

    /// Reserves room for a record of up to `max_len` payload bytes and hands out its payload slot,
    /// so a PTY read can land directly in the ring. Nothing is visible to readers until
    /// [`RecordSlot::commit`]; dropping the slot publishes nothing (records evicted to make room
    /// stay evicted).
    pub fn begin_record(
        &mut self,
        meta: &RecordMeta,
        max_len: usize,
    ) -> Result<RecordSlot<'_>, RawLogError> {
        self.begin_record_observing(meta, max_len, |_| {})
    }

    fn begin_record_observing(
        &mut self,
        meta: &RecordMeta,
        max_len: usize,
        mut on_evict: impl FnMut(&[u8]),
    ) -> Result<RecordSlot<'_>, RawLogError> {
        let _lock = self.lock_writer();
        self.check()?;
        let next = self.next_seq();
        let seq = match meta.seq {
            Some(requested) if requested < next => {
                return Err(RawLogError::SequenceRegressed { requested, next })
            }
            Some(requested) => requested,
            None => next,
        };
        let (meta_bytes, meta_len) = meta.encode();
        let size = record_size(meta_len + max_len);
        let max = self.capacity();
        if size > max || max_len > u32::MAX as usize {
            return Err(RawLogError::RecordTooLarge {
                len: max_len,
                capacity: max,
            });
        }
        let write_offset = self.h().write_offset.load(Ordering::Relaxed);
        let mut capacity = self.ring_capacity();
        // Grow (see the module docs) while the record would not fit, would force the jump below,
        // or would evict output no checkpoint covers yet.
        while capacity < max {
            let phys = (write_offset % capacity as u64) as usize;
            let to_end = capacity - phys;
            let target = if size <= to_end {
                Some(write_offset + size as u64)
            } else if to_end + size <= capacity {
                Some(write_offset + (to_end + size) as u64)
            } else {
                None
            };
            let loses = match target {
                None => true,
                Some(end) => {
                    let (tail, _, _) = self.eviction(end.saturating_sub(capacity as u64))?;
                    tail > self.h().tail_offset.load(Ordering::Relaxed)
                        && tail > self.h().checkpoint_floor.load(Ordering::SeqCst)
                }
            };
            if !loses {
                break;
            }
            capacity = self.grow(capacity);
        }
        let phys = (write_offset % capacity as u64) as usize;
        let to_end = capacity - phys;
        let (evicted_records, evicted_payload_bytes, start) = if size <= to_end {
            let (records, bytes) = self.evict_to_observing(
                (write_offset + size as u64).saturating_sub(capacity as u64),
                &mut on_evict,
            )?;
            (records, bytes, write_offset)
        } else if to_end + size <= capacity {
            let start = write_offset + to_end as u64;
            let (records, bytes) = self.evict_to_observing(
                (start + size as u64).saturating_sub(capacity as u64),
                &mut on_evict,
            )?;
            let padding = RawHeader {
                seq: 0,
                len: to_end - RECORD_HEADER_LEN,
                flags: RECORD_PADDING,
            };
            self.shared.region.write_at(phys, &padding.encode());
            // Readers copy whole windows, padding included: leave no uninitialised byte in one.
            self.shared
                .region
                .zero_at(phys + RECORD_HEADER_LEN, padding.len);
            (records, bytes, start)
        } else {
            // Padding plus the record would overlap themselves: drop everything and restart at the
            // ring start with an empty window. Readers see a gap here even if they had consumed
            // every record, since the skipped tail cannot be parsed any more. A shm ring grows
            // instead until it reaches its 4 MiB capacity, where <= 64 KiB PTY reads never jump.
            let start = write_offset + to_end as u64;
            let (records, bytes) = self.evict_to_observing(write_offset, &mut on_evict)?;
            self.set_tail(start);
            self.h().write_offset.store(start, Ordering::Release);
            (records, bytes, start)
        };
        // First lap of a heap ring: the slot may cover never-written bytes. Zero from the mark to
        // the slot end (bytes about to be written anyway), so the mark only moves over
        // initialised memory and `payload_mut` never exposes uninitialised heap.
        let phys = (start % capacity as u64) as usize;
        let slot_end = phys + size;
        if slot_end > self.initialised {
            self.shared
                .region
                .zero_at(self.initialised, slot_end - self.initialised);
            self.initialised = slot_end;
        }
        Ok(RecordSlot {
            reserved_at: self.h().write_offset.load(Ordering::Relaxed),
            log: self,
            seq,
            flags: meta.flags(),
            meta_bytes,
            meta_len,
            start,
            phys,
            max_len,
            evicted_records,
            evicted_payload_bytes,
        })
    }

    /// Borrows the retained records in order. Only the current writer may do this: nothing can
    /// overwrite its ring while it holds `&self`.
    pub fn records(&self) -> Result<Records<'_>, RawLogError> {
        self.check()?;
        Ok(Records {
            log: self,
            offset: self.tail_offset(),
            end: self.write_offset(),
        })
    }
}

/// A reserved, unpublished record ([`RawLog::begin_record`]).
pub struct RecordSlot<'a> {
    log: &'a mut RawLog,
    /// `write_offset` when the slot was reserved: the publish CAS expects it unchanged.
    reserved_at: u64,
    seq: u64,
    flags: u32,
    meta_bytes: [u8; 24],
    meta_len: usize,
    start: u64,
    /// Where `start` sits in the ring the slot was reserved under. Only this writer grows the ring,
    /// and a successor that grows it fences this slot's publish first.
    phys: usize,
    max_len: usize,
    evicted_records: usize,
    evicted_payload_bytes: usize,
}

impl RecordSlot<'_> {
    pub fn seq(&self) -> u64 {
        self.seq
    }

    fn payload_phys(&self) -> usize {
        self.phys + RECORD_HEADER_LEN + self.meta_len
    }

    /// The payload area, `max_len` bytes, contiguous.
    pub fn payload_mut(&mut self) -> &mut [u8] {
        let phys = self.payload_phys();
        // SAFETY: the slot lies inside the data area (no wrap, reserved by `begin_record`) and is
        // above `write_offset`, so no reader parses it; `&mut self` keeps it unique in-process.
        // `begin_record` raised `initialised` past the slot end, so every byte is initialised.
        unsafe {
            std::slice::from_raw_parts_mut(self.log.shared.region.data().add(phys), self.max_len)
        }
    }

    /// Publishes the first `len` payload bytes. Refuses (and publishes nothing) when the writer was
    /// fenced since the slot was reserved.
    pub fn commit(self, len: usize) -> Result<Appended, RawLogError> {
        assert!(
            len <= self.max_len,
            "commit {len} > reserved {}",
            self.max_len
        );
        let log = self.log;
        // The epoch check and every store it guards run under the writer lock: a take-over bumps
        // the epoch under the same lock, so a fenced writer cannot write the header over a record
        // its successor already published.
        let _lock = log.lock_writer();
        log.check()?;
        #[cfg(test)]
        run_test_hook(&AFTER_COMMIT_CHECK);
        let phys = self.phys;
        let header = RawHeader {
            seq: self.seq,
            len,
            flags: self.flags,
        };
        let region = &log.shared.region;
        region.write_at(phys, &header.encode());
        region.write_at(phys + RECORD_HEADER_LEN, &self.meta_bytes[..self.meta_len]);
        let used = RECORD_HEADER_LEN + self.meta_len + len;
        let size = record_size(self.meta_len + len);
        region.zero_at(phys + used, size - used);
        let end = self.start + size as u64;
        let h = region.header();
        h.next_seq.fetch_max(self.seq + 1, Ordering::AcqRel);
        if h.write_offset
            .compare_exchange(self.reserved_at, end, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            // Someone else published since the reservation: only a successor that fenced us can.
            return Err(RawLogError::Fenced {
                granted: log.grant.map_or(0, |grant| grant.epoch),
                current: log.writer_epoch(),
            });
        }
        Ok(Appended {
            seq: self.seq,
            offset: self.start,
            end,
            evicted_records: self.evicted_records,
            evicted_payload_bytes: self.evicted_payload_bytes,
        })
    }

    /// Publishes the first `len` payload bytes and sets `next_seq` to `next_seq` instead of
    /// `seq + 1`, for a log whose sequence axis counts payload bytes (the keeper's output log, see
    /// [`crate::bytelog`]). Unlike [`Self::commit`], `write_offset` is published *before* `next_seq`,
    /// so a reader that loads `next_seq` never sees it ahead of the published records; a writer that
    /// dies between the two stores leaves `next_seq` behind, which the next writer repairs from the
    /// last published record ([`crate::bytelog::ByteLog::take_over`]).
    pub fn commit_through(self, len: usize, next_seq: u64) -> Result<Appended, RawLogError> {
        assert!(
            len <= self.max_len,
            "commit {len} > reserved {}",
            self.max_len
        );
        assert!(
            next_seq > self.seq,
            "next_seq {next_seq} must pass the record's seq {}",
            self.seq
        );
        let log = self.log;
        // As in `commit`: check and stores under the writer lock, then a compare-and-swap from the
        // reservation, so neither a fenced writer nor one racing a take-over can move
        // `write_offset` over its successor's records.
        let _lock = log.lock_writer();
        log.check()?;
        #[cfg(test)]
        run_test_hook(&AFTER_COMMIT_CHECK);
        let phys = self.phys;
        let header = RawHeader {
            seq: self.seq,
            len,
            flags: self.flags,
        };
        let region = &log.shared.region;
        region.write_at(phys, &header.encode());
        region.write_at(phys + RECORD_HEADER_LEN, &self.meta_bytes[..self.meta_len]);
        let end = self.start + record_size(self.meta_len + len) as u64;
        let h = region.header();
        if h.write_offset
            .compare_exchange(self.reserved_at, end, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(RawLogError::Fenced {
                granted: log.grant.map_or(0, |grant| grant.epoch),
                current: log.writer_epoch(),
            });
        }
        h.next_seq.store(next_seq, Ordering::Release);
        Ok(Appended {
            seq: self.seq,
            offset: self.start,
            end,
            evicted_records: self.evicted_records,
            evicted_payload_bytes: self.evicted_payload_bytes,
        })
    }

    /// Test hook: everything [`Self::commit`] does except the publish, as if the writer were killed
    /// between the copy and the `write_offset` store.
    #[cfg(test)]
    fn copy_without_publish(self, len: usize) {
        let phys = self.phys;
        let header = RawHeader {
            seq: self.seq,
            len,
            flags: self.flags,
        };
        self.log.shared.region.write_at(phys, &header.encode());
    }
}

/// Iterator over the writer's own records ([`RawLog::records`]). Stops at a malformed header,
/// which only a protocol-violating peer process could have written.
pub struct Records<'a> {
    log: &'a RawLog,
    offset: u64,
    end: u64,
}

impl<'a> Iterator for Records<'a> {
    type Item = RecordRef<'a>;

    fn next(&mut self) -> Option<RecordRef<'a>> {
        let log: &'a RawLog = self.log;
        while self.offset < self.end {
            let (header, size) = log.header_at(self.offset).ok()?;
            let offset = self.offset;
            self.offset += size as u64;
            if header.flags & RECORD_PADDING != 0 {
                continue;
            }
            let phys = (offset % log.ring_capacity() as u64) as usize;
            // SAFETY: the writer holds `&RawLog`, so these published bytes cannot change.
            let body = unsafe {
                log.shared
                    .region
                    .slice(phys + RECORD_HEADER_LEN, size - RECORD_HEADER_LEN)
            };
            let meta = meta_len(header.flags);
            let (read_timestamp, replay_gap) = header.meta(body);
            return Some(RecordRef {
                offset,
                seq: header.seq,
                read_timestamp,
                replay_gap,
                bytes: &body[meta..meta + header.len],
            });
        }
        None
    }
}

#[cfg(unix)]
pub(crate) mod shm {
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::ptr::NonNull;

    fn check(rc: libc::c_int) -> io::Result<libc::c_int> {
        if rc < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(rc)
        }
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn anonymous_object() -> io::Result<OwnedFd> {
        // SAFETY: a valid C string; the returned fd is owned by us.
        let fd =
            check(unsafe { libc::memfd_create(c"ferryx-rawlog".as_ptr(), libc::MFD_CLOEXEC) })?;
        // SAFETY: `fd` is a fresh descriptor nobody else owns.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    /// `shm_open` with a short random name (macOS limits names to `PSHMNAMLEN` = 31 bytes),
    /// unlinked at once so the object lives only as long as its fds and mappings.
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    fn anonymous_object() -> io::Result<OwnedFd> {
        use std::hash::{BuildHasher, Hasher};
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        for _ in 0..16 {
            let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
            hasher.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
            hasher.write_u128(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |elapsed| elapsed.as_nanos()),
            );
            // "/fxrl" + 8 + 16 hex digits = 29 bytes.
            let name = format!("/fxrl{:08x}{:016x}", std::process::id(), hasher.finish());
            let name = std::ffi::CString::new(name).expect("no interior NUL");
            // SAFETY: a valid C string; mode is passed as the variadic `c_uint` macOS expects.
            let fd = unsafe {
                libc::shm_open(
                    name.as_ptr(),
                    libc::O_RDWR | libc::O_CREAT | libc::O_EXCL,
                    0o600 as libc::c_uint,
                )
            };
            if fd < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EEXIST) {
                    continue;
                }
                return Err(err);
            }
            // SAFETY: `fd` is a fresh descriptor nobody else owns.
            let fd = unsafe { OwnedFd::from_raw_fd(fd) };
            // SAFETY: the name we just created.
            check(unsafe { libc::shm_unlink(name.as_ptr()) })?;
            // SAFETY: plain fcntl on our own fd.
            check(unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) })?;
            return Ok(fd);
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "no free shm name",
        ))
    }

    pub(crate) fn create(len: usize) -> io::Result<OwnedFd> {
        let fd = anonymous_object()?;
        // Sized exactly once: a macOS shm object cannot be resized afterwards.
        // SAFETY: plain ftruncate on our own fd.
        check(unsafe { libc::ftruncate(fd.as_raw_fd(), len as libc::off_t) })?;
        Ok(fd)
    }

    pub(crate) fn size(fd: &OwnedFd) -> io::Result<usize> {
        // SAFETY: `stat` is plain data and fully written by a successful fstat.
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        check(unsafe { libc::fstat(fd.as_raw_fd(), &mut stat) })?;
        Ok(stat.st_size as usize)
    }

    pub(crate) fn map(fd: &OwnedFd, len: usize) -> io::Result<(NonNull<u8>, usize)> {
        // SAFETY: a fresh shared mapping of our own fd; checked against MAP_FAILED below.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok((
            NonNull::new(ptr.cast()).expect("mmap never returns null on success"),
            len,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload(seq: u64, len: usize) -> Vec<u8> {
        (0..len)
            .map(|i| (seq.wrapping_mul(31).wrapping_add(i as u64)) as u8)
            .collect()
    }

    fn plain() -> RecordMeta {
        RecordMeta::default()
    }

    fn read_all(reader: &RawLogReader, mut cursor: u64) -> (Vec<RawLogGap>, Vec<Record>, u64) {
        let (mut gaps, mut records) = (Vec::new(), Vec::new());
        loop {
            let batch = reader.read(cursor, 512).expect("read");
            gaps.extend(batch.gap);
            let done = batch.records.is_empty() && batch.next_cursor == cursor;
            records.extend(batch.records);
            cursor = batch.next_cursor;
            if done || cursor == reader.write_offset() {
                return (gaps, records, cursor);
            }
        }
    }

    #[test]
    fn rawlog_wraparound_writes_straddling_records_whole_after_padding() {
        wraparound_at(MIN_CAPACITY);
    }

    #[test]
    fn rawlog_heap_sized_for_a_budget_wraps_with_a_non_power_of_two_capacity() {
        let capacity = heap_capacity_for_payload(5000);
        assert!(!capacity.is_power_of_two());
        assert_eq!(capacity % RECORD_ALIGN, 0);
        wraparound_at(capacity);
        // A single record of exactly the budget still fits.
        let mut log = RawLog::heap(heap_capacity_for_payload(512 * 1024));
        assert_eq!(log.capacity(), HEAP_CAPACITY);
        let meta = RecordMeta {
            read_timestamp: Some(1),
            replay_gap: Some(SeqGap {
                requested_after: 1,
                available_from: 2,
            }),
            seq: None,
        };
        log.append(&plain(), b"x").unwrap();
        log.append(&meta, &payload(2, 512 * 1024)).unwrap();
        assert_eq!(
            log.records().unwrap().last().unwrap().bytes,
            payload(2, 512 * 1024)
        );
        assert_eq!(
            heap_capacity_for_payload(usize::MAX),
            heap_capacity_for_payload(MAX_HEAP_PAYLOAD)
        );
    }

    fn wraparound_at(min_capacity: usize) {
        let mut log = RawLog::heap(min_capacity);
        let capacity = log.capacity() as u64;
        let mut padded = 0;
        let mut cursor = 0;
        let mut expected_seq = 1;
        for round in 0..400u64 {
            let len = 100 + (round as usize * 37) % 900;
            let before = log.write_offset();
            let appended = log
                .append(&plain(), &payload(round + 1, len))
                .expect("append");
            if appended.offset != before {
                padded += 1;
                assert_eq!(
                    appended.offset % capacity,
                    0,
                    "a padded record starts at the ring start"
                );
            }
            assert_eq!(log.write_offset(), appended.end);
            assert!(
                appended.offset % capacity + record_size(len) as u64 <= capacity,
                "record {} straddles the wrap point",
                appended.seq
            );
            let batch = log.read(cursor, usize::MAX).expect("read");
            assert_eq!(batch.gap, None, "a reader keeping up never sees a gap");
            for record in batch.records {
                assert_eq!(record.seq, expected_seq);
                assert_eq!(record.bytes, payload(record.seq, record.bytes.len()));
                expected_seq += 1;
            }
            cursor = batch.next_cursor;
        }
        assert!(
            padded > 10,
            "the run wrapped through padding records ({padded})"
        );
        assert_eq!(expected_seq, 401);
        assert_eq!(log.next_seq(), 401);
        let borrowed: Vec<_> = log.records().expect("writer").map(|r| r.seq).collect();
        assert!(!borrowed.is_empty());
        assert!(borrowed.windows(2).all(|w| w[1] == w[0] + 1));
        assert_eq!(*borrowed.last().unwrap(), 400);
    }

    #[test]
    fn rawlog_reader_overrun_delivers_the_gap_before_post_gap_bytes() {
        let mut log = RawLog::heap(MIN_CAPACITY);
        let reader = log.reader();
        log.append(&plain(), &payload(1, 64)).unwrap();
        let first = reader.read(0, usize::MAX).unwrap();
        assert_eq!(first.records.len(), 1);
        let cursor = first.next_cursor;
        for seq in 2..=200 {
            log.append(&plain(), &payload(seq, 64)).unwrap();
        }
        let batch = reader.read(cursor, usize::MAX).unwrap();
        let gap = batch.gap.expect("lapped reader gets a gap");
        assert_eq!(gap.reason, GapReason::Lapped);
        assert!(gap.lost >= log.write_offset() - log.capacity() as u64 - cursor);
        assert_eq!(gap.resume_offset, batch.records[0].offset);
        assert_eq!(gap.available_from_seq, Some(batch.records[0].seq));
        assert!(batch.records[0].seq > 2, "post-gap records follow the gap");
        assert_eq!(batch.records.last().unwrap().seq, 200);
        let next = reader.read(batch.next_cursor, usize::MAX).unwrap();
        assert_eq!(next.gap, None);
        assert!(next.records.is_empty());
    }

    #[test]
    fn rawlog_oversized_record_is_refused_and_a_ring_sized_record_resets_the_window() {
        let mut log = RawLog::heap(MIN_CAPACITY);
        let capacity = log.capacity();
        assert!(matches!(
            log.append(&plain(), &vec![0; capacity]),
            Err(RawLogError::RecordTooLarge { .. })
        ));
        log.append(&plain(), &payload(1, 100)).unwrap();
        let big = capacity - RECORD_HEADER_LEN;
        let appended = log.append(&plain(), &payload(2, big)).unwrap();
        assert_eq!(appended.evicted_records, 1);
        let (gaps, records, _) = read_all(&log.reader(), 0);
        assert_eq!(gaps.len(), 1);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].bytes, payload(2, big));
    }

    #[test]
    fn rawlog_payload_slot_is_zeroed_on_the_first_lap() {
        // Leave stale bytes on the heap so an unzeroed ring would likely reuse them.
        drop(std::hint::black_box(vec![
            0xABu8;
            HEADER_LEN + MIN_CAPACITY
        ]));
        let mut log = RawLog::heap(MIN_CAPACITY);
        let with_meta = RecordMeta {
            read_timestamp: Some(1),
            ..plain()
        };
        {
            let mut slot = log.begin_record(&with_meta, 1024).unwrap();
            assert!(slot.payload_mut().iter().all(|b| *b == 0));
        }
        // A dropped slot publishes nothing; a smaller-metadata slot at the same offset still
        // starts over zeroed bytes, including the dropped slot's never-written header area.
        let mut slot = log.begin_record(&plain(), MIN_CAPACITY / 2).unwrap();
        assert!(slot.payload_mut().iter().all(|b| *b == 0));
    }

    #[test]
    fn rawlog_metadata_round_trips() {
        let mut log = RawLog::heap(MIN_CAPACITY);
        let meta = RecordMeta {
            seq: Some(7),
            read_timestamp: Some(1234),
            replay_gap: Some(SeqGap {
                requested_after: 3,
                available_from: 5,
            }),
        };
        log.append(&meta, b"abc").unwrap();
        let record = &log.read(0, usize::MAX).unwrap().records[0];
        assert_eq!(
            (record.seq, record.read_timestamp, record.replay_gap),
            (7, Some(1234), meta.replay_gap)
        );
        assert_eq!(record.bytes, b"abc");
        assert_eq!(log.next_seq(), 8);
        assert!(matches!(
            log.append(
                &RecordMeta {
                    seq: Some(6),
                    ..plain()
                },
                b"x"
            ),
            Err(RawLogError::SequenceRegressed { .. })
        ));
    }

    #[test]
    fn rawlog_checkpoint_floor_overwrite_sets_lost_since_checkpoint() {
        let mut log = RawLog::heap(MIN_CAPACITY);
        for seq in 1..=5 {
            log.append(&plain(), &payload(seq, 100)).unwrap();
        }
        let floor = log.write_offset();
        log.set_checkpoint_floor(floor);
        assert!(!log.lost_since_checkpoint());
        log.append(&plain(), &payload(6, 100)).unwrap();
        let resumed = log.resume_from_checkpoint(usize::MAX).unwrap();
        assert_eq!(resumed.gap, None);
        assert_eq!(resumed.records[0].seq, 6);

        for seq in 7..=80 {
            log.append(&plain(), &payload(seq, 100)).unwrap();
        }
        assert!(log.tail_offset() > floor);
        assert!(log.lost_since_checkpoint());
        let resumed = log.resume_from_checkpoint(usize::MAX).unwrap();
        let gap = resumed
            .gap
            .expect("explicit gap after overwrite above the floor");
        assert_eq!(gap.reason, GapReason::LostSinceCheckpoint);
        assert_eq!(gap.resume_offset, resumed.records[0].offset);

        log.set_checkpoint_floor(log.write_offset());
        assert!(
            !log.lost_since_checkpoint(),
            "a newer checkpoint clears the flag"
        );
    }

    #[test]
    fn rawlog_n_minus_one_after_seq_cursor_gets_exactly_the_missing_chunks() {
        let mut log = RawLog::heap(MIN_CAPACITY);
        for seq in 1..=10 {
            log.append(&plain(), &payload(seq, 50)).unwrap();
        }
        let persisted_after_seq = 6;
        let batch = log.read_after_seq(persisted_after_seq).unwrap();
        assert_eq!(batch.gap, None);
        assert_eq!(
            batch.records.iter().map(|r| r.seq).collect::<Vec<_>>(),
            vec![7, 8, 9, 10]
        );
        assert!(batch.records.iter().all(|r| r.bytes == payload(r.seq, 50)));
        assert!(log.read_after_seq(10).unwrap().records.is_empty());
        assert_eq!(log.read_after_seq(10).unwrap().gap, None);

        let ahead = log.read_after_seq(50).unwrap();
        assert_eq!(ahead.gap.unwrap().reason, GapReason::SequenceEvicted);

        for seq in 11..=200 {
            log.append(&plain(), &payload(seq, 50)).unwrap();
        }
        let evicted = log.read_after_seq(persisted_after_seq).unwrap();
        let gap = evicted.gap.expect("evicted sequences are a gap");
        assert_eq!(gap.requested_after_seq, Some(6));
        assert_eq!(gap.available_from_seq, Some(evicted.records[0].seq));

        // A screen-seed import moves the sequence axis to the imported base.
        let mut seeded = RawLog::heap(MIN_CAPACITY);
        seeded.set_next_seq(1000).unwrap();
        seeded.append(&plain(), b"after seed").unwrap();
        let batch = seeded.read_after_seq(999).unwrap();
        assert_eq!(batch.gap, None);
        assert_eq!(batch.records[0].seq, 1000);
    }

    #[test]
    fn rawlog_concurrent_writer_and_reader_never_see_torn_or_reordered_records() {
        let iterations: u64 = std::env::var("FERRYX_RAWLOG_STRESS_ITERS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(10_000_000);
        let mut log = RawLog::heap(MIN_CAPACITY);
        let readers: Vec<_> = (0..2).map(|_| log.reader()).collect();
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let writer_done = done.clone();
        let writer = std::thread::spawn(move || {
            for seq in 1..=iterations {
                let len = 1 + (seq as usize * 7) % 48;
                log.append(&plain(), &payload(seq, len)).unwrap();
            }
            writer_done.store(true, Ordering::Release);
            log
        });
        let checkers: Vec<_> = readers
            .into_iter()
            .map(|reader| {
                let done = done.clone();
                std::thread::spawn(move || {
                    let (mut cursor, mut last, mut verified, mut gaps) = (0u64, 0u64, 0u64, 0u64);
                    // A gap can arrive in a batch with no records (the reader loaded the write offset,
                    // then a tail that had already lapped past it), so it licenses the jump on the
                    // next record whichever batch that record comes in.
                    let mut gap_pending = false;
                    loop {
                        let finished = done.load(Ordering::Acquire);
                        let batch = reader.read(cursor, 1024).unwrap();
                        if batch.gap.is_some() {
                            gaps += 1;
                            gap_pending = true;
                        }
                        for record in &batch.records {
                            if gap_pending {
                                assert!(
                                    record.seq > last + 1 || last == 0,
                                    "gap must skip sequences"
                                );
                                gap_pending = false;
                            } else {
                                assert_eq!(
                                    record.seq,
                                    last + 1,
                                    "records are contiguous without a gap"
                                );
                            }
                            assert_eq!(record.bytes.len(), 1 + (record.seq as usize * 7) % 48);
                            assert_eq!(
                                record.bytes,
                                payload(record.seq, record.bytes.len()),
                                "torn record"
                            );
                            last = record.seq;
                            verified += 1;
                        }
                        cursor = batch.next_cursor;
                        if finished && cursor == reader.write_offset() {
                            return (verified, gaps, last);
                        }
                    }
                })
            })
            .collect();
        let log = writer.join().unwrap();
        for checker in checkers {
            let (verified, gaps, last) = checker.join().unwrap();
            assert_eq!(last, iterations);
            assert!(verified > 0);
            println!("verified {verified} records, {gaps} gaps over {iterations} appends");
        }
        assert_eq!(log.next_seq(), iterations + 1);
    }

    /// Appends `seq` with a pseudo-random length and moves the checkpoint floor to the oldest record
    /// that starts within `window` bytes of the head, so everything older is checkpointed.
    #[cfg(unix)]
    fn append_under_window(
        log: &mut RawLog,
        offsets: &mut std::collections::VecDeque<(u64, u64)>,
        seq: u64,
        window: u64,
    ) -> u64 {
        let len = 1 + (seq.wrapping_mul(0x9e37_79b9) % 6000) as usize;
        let appended = log.append(&plain(), &payload(seq, len)).unwrap();
        offsets.push_back((appended.offset, seq));
        while offsets.len() > 1 && offsets[0].0 + window < appended.end {
            offsets.pop_front();
        }
        log.set_checkpoint_floor(offsets[0].0);
        offsets[0].1
    }

    /// A shared-memory ring starts at [`SHM_INITIAL_CAPACITY`] and doubles only while the output
    /// above the checkpoint floor would not fit, so it settles at the window the checkpoints leave
    /// rather than at its capacity. Every growth keeps every record above the floor readable, by
    /// this handle and by a peer that mapped the object before it grew, whichever half of the live
    /// window had to move.
    #[cfg(unix)]
    #[test]
    fn rawlog_shm_ring_grows_only_for_uncheckpointed_output_and_keeps_every_such_record() {
        use std::os::fd::AsFd;
        let mut log = RawLog::create_shm(SHM_CAPACITY).unwrap();
        let peer =
            RawLog::open_shm(log.shm_fd().unwrap().as_fd().try_clone_to_owned().unwrap()).unwrap();
        log.claim_writer(WriterRole::Keeper).unwrap();
        assert_eq!(log.ring_capacity(), SHM_INITIAL_CAPACITY);
        assert_eq!(peer.ring_capacity(), SHM_INITIAL_CAPACITY);

        let mut offsets = std::collections::VecDeque::new();
        let mut rings = vec![log.ring_capacity()];
        let mut window = 20 * 1024;
        for seq in 1..=12_000u64 {
            if seq % 2000 == 0 {
                // A window that widens mid-lap, at a different phase each time.
                window = window * 2 + seq * 3;
            }
            let oldest = append_under_window(&mut log, &mut offsets, seq, window);
            let grew = log.ring_capacity() != *rings.last().unwrap();
            if grew {
                rings.push(log.ring_capacity());
            }
            if grew || seq % 97 == 0 {
                for reader in [&*log, &*peer] {
                    let batch = reader.resume_from_checkpoint(usize::MAX).unwrap();
                    assert_eq!(
                        batch.gap, None,
                        "seq {seq}: nothing above the floor was lost"
                    );
                    assert_eq!(
                        batch.records.iter().map(|r| r.seq).collect::<Vec<_>>(),
                        (oldest..=seq).collect::<Vec<_>>(),
                        "seq {seq}: ring {}",
                        reader.ring_capacity()
                    );
                    assert!(
                        batch
                            .records
                            .iter()
                            .all(|r| r.bytes == payload(r.seq, r.bytes.len())),
                        "seq {seq}"
                    );
                }
            }
        }
        assert!(!log.lost_since_checkpoint());
        assert!(
            rings.len() >= 4,
            "the widening window forced several growths: {rings:?}"
        );
        assert!(
            rings.windows(2).all(|pair| pair[1] == pair[0] * 2),
            "{rings:?}"
        );
        assert!(
            *rings.last().unwrap() < SHM_CAPACITY,
            "the ring settled at the checkpoint window, not the capacity: {rings:?}"
        );

        // With nothing checkpointed it grows to the capacity and only then overwrites.
        let mut log = RawLog::create_shm(SHM_CAPACITY).unwrap();
        log.claim_writer(WriterRole::Keeper).unwrap();
        let mut seq = 0;
        while !log.lost_since_checkpoint() {
            seq += 1;
            log.append(&plain(), &payload(seq, 4000)).unwrap();
            assert!(
                log.lost_since_checkpoint() || log.read(0, 0).unwrap().gap.is_none(),
                "seq {seq}"
            );
        }
        assert_eq!(log.ring_capacity(), SHM_CAPACITY);
        assert!(seq as usize * 4000 > SHM_CAPACITY - SHM_CAPACITY / 64);
    }

    /// Readers racing a growing ring never see a torn or misplaced record: one that copied under
    /// the old size while the writer published a new one retries.
    #[cfg(unix)]
    #[test]
    fn rawlog_readers_racing_a_growing_ring_never_see_a_torn_record() {
        for round in 0..8u64 {
            let mut log = RawLog::create_shm(SHM_CAPACITY).unwrap();
            log.claim_writer(WriterRole::Keeper).unwrap();
            let reader = log.reader();
            let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let writer_done = done.clone();
            let writer = std::thread::spawn(move || {
                let mut offsets = std::collections::VecDeque::new();
                let mut window = 8 * 1024 + round * 1000;
                let mut seq = 0;
                while log.ring_capacity() < SHM_CAPACITY {
                    seq += 1;
                    if seq % 300 == 0 {
                        window += window / 3;
                    }
                    append_under_window(&mut log, &mut offsets, seq, window);
                }
                writer_done.store(true, Ordering::Release);
                seq
            });
            let (mut cursor, mut last, mut verified) = (0u64, 0u64, 0u64);
            loop {
                let finished = done.load(Ordering::Acquire);
                let batch = reader.read(cursor, 16 * 1024).unwrap();
                for record in &batch.records {
                    assert!(record.seq > last, "round {round}: records stay ordered");
                    assert_eq!(
                        record.bytes,
                        payload(record.seq, record.bytes.len()),
                        "round {round}: torn record"
                    );
                    last = record.seq;
                    verified += 1;
                }
                cursor = batch.next_cursor;
                if finished && cursor == reader.write_offset() {
                    break;
                }
            }
            let appended = writer.join().unwrap();
            assert_eq!(last, appended, "round {round}");
            assert!(verified > 0);
        }
    }
    #[cfg(unix)]
    #[test]
    fn rawlog_writer_role_handoff_and_epoch_fence() {
        use std::os::fd::AsFd;
        let mut keeper = RawLog::create_shm(SHM_CAPACITY).unwrap();
        let mut daemon = RawLog::open_shm(
            keeper
                .shm_fd()
                .unwrap()
                .as_fd()
                .try_clone_to_owned()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(daemon.capacity(), SHM_CAPACITY);
        assert!(matches!(
            daemon.append(&plain(), b"x"),
            Err(RawLogError::NotWriter)
        ));

        let first = daemon.claim_writer(WriterRole::Daemon).unwrap();
        assert!(matches!(
            keeper.claim_writer(WriterRole::Keeper),
            Err(RawLogError::RoleHeld(WriterRole::Daemon))
        ));
        daemon.append(&plain(), b"daemon").unwrap();
        assert_eq!(
            keeper.writer().unwrap(),
            (WriterRole::Daemon, std::process::id())
        );

        daemon.release_writer().unwrap();
        let second = keeper.claim_writer(WriterRole::Keeper).unwrap();
        assert!(second > first);
        keeper.append(&plain(), b"keeper").unwrap();

        // A writer fenced while holding a reserved slot publishes nothing.
        let mut stale = RawLog::open_shm(
            keeper
                .shm_fd()
                .unwrap()
                .as_fd()
                .try_clone_to_owned()
                .unwrap(),
        )
        .unwrap();
        stale
            .take_over_writer(WriterRole::Keeper, WriterRole::Keeper, 0)
            .unwrap();
        let before = stale.write_offset();
        {
            let mut slot = stale.begin_record(&plain(), 4).unwrap();
            slot.payload_mut().copy_from_slice(b"late");
            keeper
                .take_over_writer(WriterRole::Keeper, WriterRole::Keeper, 4)
                .unwrap();
            assert!(matches!(slot.commit(4), Err(RawLogError::Fenced { .. })));
        }
        // Only the take-over's fence padding moved the write offset; the stale record is not in it.
        assert_eq!(
            keeper.write_offset(),
            before + record_size(MAX_META_LEN + 4) as u64
        );

        // A takeover (proved-dead writer) fences the old handle.
        let third = daemon
            .take_over_writer(WriterRole::Keeper, WriterRole::Daemon, 0)
            .unwrap();
        assert!(third > second);
        assert!(matches!(
            keeper.append(&plain(), b"stale"),
            Err(RawLogError::Fenced { .. })
        ));
        assert!(!keeper.is_current_writer());
        daemon.set_read_in_progress(true).unwrap();
        assert!(keeper.read_in_progress());
        daemon.set_read_in_progress(false).unwrap();

        let records = keeper.read(0, usize::MAX).unwrap().records;
        assert_eq!(
            records
                .iter()
                .map(|r| r.bytes.as_slice())
                .collect::<Vec<_>>(),
            vec![&b"daemon"[..], b"keeper"]
        );
        assert_eq!(
            records.iter().map(|r| r.seq).collect::<Vec<_>>(),
            vec![1, 2]
        );
    }

    #[cfg(unix)]
    fn spawn_child(log: &RawLog, mode: &str) -> std::process::ExitStatus {
        use std::os::fd::AsRawFd;
        use std::os::unix::process::CommandExt;
        let fd = log.shm_fd().unwrap().as_raw_fd();
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "rawlog::tests::rawlog_child_process_entry",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("FERRYX_RAWLOG_CHILD", mode)
            .env("FERRYX_RAWLOG_FD", fd.to_string());
        // SAFETY: only fcntl between fork and exec, which is async-signal-safe.
        unsafe {
            command.pre_exec(move || {
                if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        command.status().unwrap()
    }

    /// Runs only inside a child spawned by the two-process tests.
    #[cfg(unix)]
    #[test]
    #[ignore]
    fn rawlog_child_process_entry() {
        use std::os::fd::FromRawFd;
        let Ok(mode) = std::env::var("FERRYX_RAWLOG_CHILD") else {
            return;
        };
        let fd: i32 = std::env::var("FERRYX_RAWLOG_FD").unwrap().parse().unwrap();
        // SAFETY: the parent passed us this inherited descriptor.
        let mut log = RawLog::open_shm(unsafe { OwnedFd::from_raw_fd(fd) }).unwrap();
        let existing = log.read(0, usize::MAX).unwrap().records;
        assert_eq!(
            existing.len(),
            3,
            "the parent's records are visible through our own mapping"
        );
        assert!(existing.iter().all(|r| r.bytes == payload(r.seq, 200)));
        log.claim_writer(WriterRole::Daemon).unwrap();
        for seq in 4..=10 {
            log.append(&plain(), &payload(seq, 200)).unwrap();
        }
        match mode.as_str() {
            "map" => log.release_writer().unwrap(),
            "crash" => {
                let mut slot = log.begin_record(&plain(), 200).unwrap();
                slot.payload_mut().fill(0xee);
                slot.copy_without_publish(200);
                // SAFETY: killing ourselves between the copy and the publish is the point.
                unsafe {
                    libc::kill(libc::getpid(), libc::SIGKILL);
                }
                unreachable!("SIGKILL");
            }
            other => panic!("unknown child mode {other}"),
        }
    }

    #[cfg(unix)]
    fn parent_log() -> RawLog {
        let mut log = RawLog::create_shm(SHM_CAPACITY).unwrap();
        log.claim_writer(WriterRole::Keeper).unwrap();
        for seq in 1..=3 {
            log.append(&plain(), &payload(seq, 200)).unwrap();
        }
        log.release_writer().unwrap();
        log
    }

    #[cfg(unix)]
    #[test]
    fn rawlog_two_process_shm_map_shares_records_both_ways() {
        let log = parent_log();
        let status = spawn_child(&log, "map");
        assert!(status.success(), "child failed: {status:?}");
        let records = log.read(0, usize::MAX).unwrap().records;
        assert_eq!(
            records.iter().map(|r| r.seq).collect::<Vec<_>>(),
            (1..=10).collect::<Vec<_>>()
        );
        assert!(records.iter().all(|r| r.bytes == payload(r.seq, 200)));
        assert_eq!(log.writer().unwrap().0, WriterRole::None);
    }

    #[cfg(unix)]
    #[test]
    fn rawlog_writer_killed_between_copy_and_publish_leaves_readers_consistent() {
        use std::os::unix::process::ExitStatusExt;
        let mut log = parent_log();
        let status = spawn_child(&log, "crash");
        assert_eq!(
            status.signal(),
            Some(libc::SIGKILL),
            "child should die by SIGKILL: {status:?}"
        );
        let (role, pid) = log.writer().unwrap();
        assert_eq!(
            role,
            WriterRole::Daemon,
            "the dead writer still names the role"
        );
        assert_ne!(pid, std::process::id());

        let batch = log.read(0, usize::MAX).unwrap();
        assert_eq!(batch.gap, None);
        assert_eq!(
            batch.records.iter().map(|r| r.seq).collect::<Vec<_>>(),
            (1..=10).collect::<Vec<_>>()
        );
        assert!(
            batch.records.iter().all(|r| r.bytes == payload(r.seq, 200)),
            "unpublished bytes leaked"
        );
        assert_eq!(batch.next_cursor, log.write_offset());
        assert_eq!(
            log.next_seq(),
            11,
            "the unpublished record did not consume a sequence"
        );

        log.take_over_writer(WriterRole::Daemon, WriterRole::Keeper, 0)
            .unwrap();
        log.append(&plain(), &payload(11, 200)).unwrap();
        let after = log.read(batch.next_cursor, usize::MAX).unwrap();
        assert_eq!(after.gap, None);
        assert_eq!(after.records.len(), 1);
        assert_eq!(after.records[0].seq, 11);
        assert_eq!(after.records[0].bytes, payload(11, 200));
    }
    /// A writer fenced while it still holds a reserved slot may copy into that slot afterwards (a
    /// PTY `read()` landing late). The take-over's fence covers every place such a slot can sit, so
    /// the late copy never reaches a record the new writer published, and its publish is refused.
    #[cfg(unix)]
    #[test]
    fn rawlog_a_fenced_writers_late_copy_never_corrupts_its_successors_records() {
        use std::os::fd::AsFd;
        const SLOT: usize = 512;
        // Every starting phase of the ring, including the ones where the stale slot wraps.
        for fill in (0..MIN_CAPACITY).step_by(RECORD_ALIGN * 7) {
            let mut keeper = RawLog::create_shm(MIN_CAPACITY).unwrap();
            keeper.claim_writer(WriterRole::Keeper).unwrap();
            if fill > RECORD_HEADER_LEN {
                keeper
                    .append(&plain(), &vec![b'k'; fill - RECORD_HEADER_LEN])
                    .unwrap();
            }
            keeper.release_writer().unwrap();
            let mut daemon = RawLog::open_shm(
                keeper
                    .shm_fd()
                    .unwrap()
                    .as_fd()
                    .try_clone_to_owned()
                    .unwrap(),
            )
            .unwrap();
            daemon.claim_writer(WriterRole::Daemon).unwrap();
            daemon.append(&plain(), b"daemon").unwrap();
            let next_seq_before = keeper.next_seq();
            let mut slot = daemon.begin_record(&plain(), SLOT).unwrap();

            keeper
                .take_over_writer(WriterRole::Daemon, WriterRole::Keeper, SLOT)
                .unwrap();
            keeper.append(&plain(), b"after-1").unwrap();
            keeper.append(&plain(), b"after-2").unwrap();
            slot.payload_mut().fill(0xEE);
            assert!(
                matches!(slot.commit(SLOT), Err(RawLogError::Fenced { .. })),
                "fill {fill}"
            );
            keeper.append(&plain(), b"after-3").unwrap();

            let records = keeper.read(0, usize::MAX).unwrap().records;
            let tail: Vec<&[u8]> = records
                .iter()
                .rev()
                .take(4)
                .rev()
                .map(|r| r.bytes.as_slice())
                .collect();
            assert_eq!(
                tail,
                vec![&b"daemon"[..], b"after-1", b"after-2", b"after-3"],
                "fill {fill}"
            );
            assert!(
                records.iter().all(|r| !r.bytes.contains(&0xEE)),
                "fill {fill}: late copy leaked"
            );
            assert_eq!(
                keeper.next_seq(),
                next_seq_before + 3,
                "fill {fill}: the stale slot took no sequence"
            );
        }
    }

    /// The byte-axis publish (`commit_through`) checks the epoch and compare-and-swaps the write
    /// offset like `commit`: a writer fenced between reserving and publishing moves neither the
    /// write offset nor `next_seq`.
    #[cfg(unix)]
    #[test]
    fn rawlog_commit_through_refuses_a_fenced_writer() {
        use std::os::fd::AsFd;
        let mut keeper = RawLog::create_shm(MIN_CAPACITY).unwrap();
        keeper.claim_writer(WriterRole::Keeper).unwrap();
        keeper.set_next_seq(0).unwrap();
        keeper.release_writer().unwrap();
        let mut daemon = RawLog::open_shm(
            keeper
                .shm_fd()
                .unwrap()
                .as_fd()
                .try_clone_to_owned()
                .unwrap(),
        )
        .unwrap();
        daemon.claim_writer(WriterRole::Daemon).unwrap();
        let meta = RecordMeta {
            seq: Some(0),
            ..RecordMeta::default()
        };
        let mut slot = daemon.begin_record(&meta, 4).unwrap();
        slot.payload_mut().copy_from_slice(b"late");
        keeper
            .take_over_writer(WriterRole::Daemon, WriterRole::Keeper, 4)
            .unwrap();
        let fenced_end = keeper.write_offset();
        assert!(matches!(
            slot.commit_through(4, 4),
            Err(RawLogError::Fenced { .. })
        ));
        assert_eq!(keeper.write_offset(), fenced_end);
        assert_eq!(keeper.next_seq(), 0);
        assert!(keeper.read(0, usize::MAX).unwrap().records.is_empty());
    }

    /// A lock set by a peer that names no holder (an older build) is presumed dead after the steal
    /// deadline instead of waiting forever, as that build itself does.
    #[cfg(unix)]
    #[test]
    fn rawlog_a_lock_left_by_a_killed_writer_is_taken_over() {
        let mut log = RawLog::create_shm(MIN_CAPACITY).unwrap();
        log.claim_writer(WriterRole::Daemon).unwrap();
        log.h().flags.fetch_or(HEADER_WRITER_LOCK, Ordering::SeqCst);
        let started = std::time::Instant::now();
        log.take_over_writer(WriterRole::Daemon, WriterRole::Keeper, 64)
            .unwrap();
        assert!(started.elapsed() >= WRITER_LOCK_STEAL_AFTER);
        assert_eq!(
            log.h().flags.load(Ordering::SeqCst) & HEADER_WRITER_LOCK,
            0,
            "released after the step"
        );
        log.append(&plain(), b"alive").unwrap();
        assert_eq!(
            log.read(0, usize::MAX)
                .unwrap()
                .records
                .last()
                .unwrap()
                .bytes,
            b"alive"
        );
    }

    /// F2 M3: a writer stalled inside `commit`, after its epoch check and before its first store,
    /// is alive, so a take-over must wait for it instead of taking the lock and publishing padding
    /// the stalled writer then overwrites with a stale record header.
    #[cfg(unix)]
    #[test]
    fn rawlog_a_stalled_live_writer_keeps_the_lock_through_a_take_over() {
        use std::os::fd::AsFd;
        use std::sync::mpsc;
        const WAIT: std::time::Duration = std::time::Duration::from_secs(60);
        #[derive(Debug)]
        enum Event {
            Checked,
            TakeOverWaiting,
            TookOver,
        }
        let keeper = RawLog::create_shm(MIN_CAPACITY).unwrap();
        let share = || {
            keeper
                .shm_fd()
                .unwrap()
                .as_fd()
                .try_clone_to_owned()
                .unwrap()
        };
        let (daemon_fd, taker_fd) = (share(), share());
        let (events_tx, events) = mpsc::channel::<Event>();
        let (go_tx, go) = mpsc::channel::<()>();

        let checked_tx = events_tx.clone();
        let daemon = std::thread::spawn(move || {
            let mut daemon = RawLog::open_shm(daemon_fd).unwrap();
            daemon.claim_writer(WriterRole::Daemon).unwrap();
            daemon.append(&plain(), b"daemon").unwrap();
            AFTER_COMMIT_CHECK.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || {
                    checked_tx.send(Event::Checked).unwrap();
                    go.recv().unwrap();
                }));
            });
            let mut slot = daemon.begin_record(&plain(), 4).unwrap();
            slot.payload_mut().copy_from_slice(b"late");
            slot.commit(4).map(|appended| appended.seq)
        });
        assert!(matches!(events.recv_timeout(WAIT).unwrap(), Event::Checked));

        let waiting_tx = events_tx.clone();
        let taker = std::thread::spawn(move || {
            let mut keeper = RawLog::open_shm(taker_fd).unwrap();
            WAITING_FOR_LIVE_HOLDER.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || {
                    let _ = waiting_tx.send(Event::TakeOverWaiting);
                }));
            });
            keeper
                .take_over_writer(WriterRole::Daemon, WriterRole::Keeper, 4)
                .unwrap();
            let _ = events_tx.send(Event::TookOver);
            keeper
        });
        // Either the take-over waits for the live holder (the invariant) or it took the lock from
        // under it; both are what the stalled writer resumes into.
        let first = events.recv_timeout(WAIT).unwrap();
        go_tx.send(()).unwrap();
        let committed = daemon.join().unwrap();
        let mut keeper = taker.join().unwrap();
        keeper.append(&plain(), b"after").unwrap();

        let records = keeper
            .read(0, usize::MAX)
            .expect("the published window parses")
            .records;
        let bytes: Vec<&[u8]> = records.iter().map(|r| r.bytes.as_slice()).collect();
        assert!(
            matches!(first, Event::TakeOverWaiting),
            "the take-over took the lock from a live writer ({first:?}); records {bytes:?}"
        );
        assert_eq!(
            committed.expect("the stalled commit finished before the take-over"),
            2
        );
        assert_eq!(bytes, vec![&b"daemon"[..], b"late", b"after"]);
        assert_eq!(
            records.iter().map(|r| r.seq).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
    }

    /// A writer killed inside its critical section leaves the lock naming its pid. Once that
    /// process is gone, reaped or still a zombie, the next writer takes the lock over.
    #[cfg(unix)]
    #[test]
    fn rawlog_a_lock_held_by_a_dead_writer_is_taken_over() {
        let mut reaped = std::process::Command::new("true").spawn().unwrap();
        let reaped_pid = reaped.id();
        reaped.wait().unwrap();
        let zombie = std::process::Command::new("true").spawn().unwrap();
        let zombie_pid = zombie.id();
        // Waits for the exit but leaves the child unreaped, so it stays a zombie.
        let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
        assert_eq!(
            unsafe {
                libc::waitid(
                    libc::P_PID,
                    zombie_pid,
                    info.as_mut_ptr(),
                    libc::WEXITED | libc::WNOWAIT,
                )
            },
            0
        );
        for dead in [reaped_pid, zombie_pid] {
            let mut log = RawLog::create_shm(MIN_CAPACITY).unwrap();
            log.claim_writer(WriterRole::Daemon).unwrap();
            log.h()
                .flags
                .fetch_or(HEADER_WRITER_LOCK | lock_owner_bits(dead), Ordering::SeqCst);
            assert_eq!(lock_owner(log.h().flags.load(Ordering::SeqCst)), dead);
            log.take_over_writer(WriterRole::Daemon, WriterRole::Keeper, 64)
                .unwrap();
            let flags = log.h().flags.load(Ordering::SeqCst);
            assert_eq!(
                flags & (HEADER_WRITER_LOCK | HEADER_WRITER_LOCK_OWNER),
                0,
                "released after the step"
            );
            log.append(&plain(), b"alive").unwrap();
            assert_eq!(
                log.read(0, usize::MAX)
                    .unwrap()
                    .records
                    .last()
                    .unwrap()
                    .bytes,
                b"alive"
            );
        }
        let mut zombie = zombie;
        zombie.wait().unwrap();
    }

    #[test]
    fn rawlog_lock_owner_round_trips_every_pid_linux_and_macos_hand_out() {
        for pid in [
            1,
            99_999,
            0x1f_ffff,
            0x20_0000,
            (1 << 22) - 1,
            (1 << 23) - 1,
        ] {
            let bits = lock_owner_bits(pid);
            assert_eq!(
                bits & !HEADER_WRITER_LOCK_OWNER,
                0,
                "pid {pid} stays inside the owner bits"
            );
            assert_eq!(
                lock_owner(bits | HEADER_WRITER_LOCK | RING_SHIFT_MASK | 0b11),
                pid
            );
        }
        assert_eq!(
            lock_owner_bits(1 << 23),
            0,
            "an unrepresentable pid is recorded as unknown"
        );
    }

    #[test]
    fn rawlog_append_observing_reports_evictions_across_wrap_padding_and_jump() {
        let mut log = RawLog::heap(MIN_CAPACITY);
        let mut evicted: Vec<Vec<u8>> = Vec::new();
        let mut pushed: Vec<Vec<u8>> = Vec::new();

        // Phase 1: push enough ~300 B records to wrap the 4 KiB physical ring multiple times
        // (covering both in-place wrap evictions and end-of-ring padding evictions).
        for i in 0..30usize {
            let payload = format!("rec-{i:02}-{}", "x".repeat(290)).into_bytes();
            pushed.push(payload.clone());
            log.append_observing(&plain(), &payload, |bytes| evicted.push(bytes.to_vec()))
                .unwrap();
        }
        assert!(
            !evicted.is_empty(),
            "wrapping a 4 KiB ring with 30 x ~300 B records must evict"
        );

        // Phase 2: force the jump-to-start branch (`to_end + size > capacity`) by appending a
        // record larger than half the ring once `write_offset` is past the midpoint.
        while (log.write_offset() as usize % log.ring_capacity()) < log.ring_capacity() / 2 {
            let payload = vec![b'p'; 128];
            pushed.push(payload.clone());
            log.append_observing(&plain(), &payload, |bytes| evicted.push(bytes.to_vec()))
                .unwrap();
        }
        let jump_payload = vec![b'J'; MIN_CAPACITY - 1024];
        pushed.push(jump_payload.clone());
        log.append_observing(&plain(), &jump_payload, |bytes| {
            evicted.push(bytes.to_vec())
        })
        .unwrap();

        // Phase 3: an oversized append that returns `RecordTooLarge` must neither evict nor
        // invoke `on_evict`, leaving the surviving record intact for Phase 4.
        let oversized = vec![b'O'; MIN_CAPACITY + 64];
        let mut oversized_evictions = 0usize;
        assert!(matches!(
            log.append_observing(&plain(), &oversized, |_| oversized_evictions += 1),
            Err(RawLogError::RecordTooLarge { .. })
        ));
        assert_eq!(oversized_evictions, 0);

        // Phase 4: drain the remaining surviving record(s) via `pop_oldest_observing`.
        while log
            .pop_oldest_observing(|bytes| evicted.push(bytes.to_vec()))
            .unwrap()
            .is_some()
        {}

        // Every single record pushed must have been observed in exact stream order, once each.
        assert_eq!(evicted, pushed);
    }
}
