//! Dual-pool per-viewer outbox with atomic batch reservation, priority drain,
//! and deterministic slow-consumer disconnect isolation.
//!
//! Ordinary live terminal deltas and large snapshot/history bulk frames draw
//! from separate byte budgets so a large replay chunk never crowds out live
//! output, and slow consumers are disconnected deterministically rather than
//! silently dropping frames or blocking other viewers.

use bytes::Bytes;
use std::collections::VecDeque;

/// Byte budget for live terminal deltas and ordinary viewer output (`16 MiB`).
pub const BACKLOG_LIMIT_BYTES: usize = 16 * 1024 * 1024;
/// Byte budget for full snapshots and deferred history chunks (`8 MiB`).
pub const BULK_FRAME_LIMIT_BYTES: usize = 8 * 1024 * 1024;

/// Which independent byte pool a frame or batch is charged against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutboxPool {
    /// Live terminal output deltas (`BACKLOG_LIMIT_BYTES`).
    Backlog,
    /// Full snapshots and history backfill chunks (`BULK_FRAME_LIMIT_BYTES`).
    BulkFrame,
}

impl OutboxPool {
    /// Hard byte cap for this pool under default limits.
    pub const fn default_limit(self) -> usize {
        match self {
            Self::Backlog => BACKLOG_LIMIT_BYTES,
            Self::BulkFrame => BULK_FRAME_LIMIT_BYTES,
        }
    }
}

/// Deterministic failure returned when a viewer outbox cannot accept a frame or batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutboxOverrun {
    /// A single frame alone exceeds the target pool's byte cap.
    SingleFrameTooLarge {
        pool: OutboxPool,
        frame_bytes: usize,
        limit_bytes: usize,
    },
    /// Accepting the frame or batch would exceed the target pool's byte cap.
    PoolFull {
        pool: OutboxPool,
        requested_bytes: usize,
        used_bytes: usize,
        limit_bytes: usize,
    },
    /// This viewer was already marked disconnected due to a prior overrun or explicit abort.
    Disconnected,
}

impl std::fmt::Display for OutboxOverrun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SingleFrameTooLarge {
                pool,
                frame_bytes,
                limit_bytes,
            } => write!(
                f,
                "viewer outbox {pool:?} single frame {frame_bytes}B exceeds limit {limit_bytes}B"
            ),
            Self::PoolFull {
                pool,
                requested_bytes,
                used_bytes,
                limit_bytes,
            } => write!(
                f,
                "viewer outbox {pool:?} full: requested {requested_bytes}B with {used_bytes}/{limit_bytes}B used"
            ),
            Self::Disconnected => write!(f, "viewer outbox disconnected"),
        }
    }
}

impl std::error::Error for OutboxOverrun {}

/// A single queued frame paired with its owning pool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboxEntry {
    pub pool: OutboxPool,
    pub bytes: Bytes,
}

#[derive(Debug)]
struct PoolQueue {
    queue: VecDeque<Bytes>,
    used_bytes: usize,
    limit_bytes: usize,
}

impl PoolQueue {
    fn new(limit_bytes: usize) -> Self {
        Self {
            queue: VecDeque::new(),
            used_bytes: 0,
            limit_bytes,
        }
    }

    fn pop(&mut self) -> Option<Bytes> {
        let frame = self.queue.pop_front()?;
        self.used_bytes = self.used_bytes.saturating_sub(frame.len());
        Some(frame)
    }

    fn clear(&mut self) {
        self.queue.clear();
        self.used_bytes = 0;
    }
}

/// Per-viewer dual-pool outgoing queue with strict byte accounting.
#[derive(Debug)]
pub struct ViewerOutbox {
    backlog: PoolQueue,
    bulk: PoolQueue,
    disconnected: bool,
}

impl Default for ViewerOutbox {
    fn default() -> Self {
        Self::new()
    }
}

impl ViewerOutbox {
    /// Creates an outbox with default `16 MiB` backlog and `8 MiB` bulk limits.
    pub fn new() -> Self {
        Self::with_limits(BACKLOG_LIMIT_BYTES, BULK_FRAME_LIMIT_BYTES)
    }

    /// Creates an outbox with custom per-pool byte limits (useful for tests).
    pub fn with_limits(backlog_limit_bytes: usize, bulk_limit_bytes: usize) -> Self {
        Self {
            backlog: PoolQueue::new(backlog_limit_bytes),
            bulk: PoolQueue::new(bulk_limit_bytes),
            disconnected: false,
        }
    }

    fn pool_ref(&self, pool: OutboxPool) -> &PoolQueue {
        match pool {
            OutboxPool::Backlog => &self.backlog,
            OutboxPool::BulkFrame => &self.bulk,
        }
    }

    fn pool_mut(&mut self, pool: OutboxPool) -> &mut PoolQueue {
        match pool {
            OutboxPool::Backlog => &mut self.backlog,
            OutboxPool::BulkFrame => &mut self.bulk,
        }
    }

    /// Current bytes held in `pool`.
    pub fn used_bytes(&self, pool: OutboxPool) -> usize {
        self.pool_ref(pool).used_bytes
    }

    /// Configured byte limit for `pool`.
    pub fn limit_bytes(&self, pool: OutboxPool) -> usize {
        self.pool_ref(pool).limit_bytes
    }

    /// Number of queued frames in `pool`.
    pub fn len(&self, pool: OutboxPool) -> usize {
        self.pool_ref(pool).queue.len()
    }

    /// Whether both pools are empty.
    pub fn is_empty(&self) -> bool {
        self.backlog.queue.is_empty() && self.bulk.queue.is_empty()
    }

    /// Whether this viewer has been tripped into slow-consumer disconnect.
    pub fn is_disconnected(&self) -> bool {
        self.disconnected
    }

    /// Explicitly marks this viewer as disconnected and drops all queued bytes.
    pub fn disconnect(&mut self) {
        self.disconnected = true;
        self.backlog.clear();
        self.bulk.clear();
    }

    /// Enqueues a single frame into `pool`.
    ///
    /// Rejects upfront if the frame exceeds the pool's limit or available space,
    /// latching `disconnected = true` so the caller tears down the slow viewer.
    pub fn try_send(&mut self, pool: OutboxPool, frame: Bytes) -> Result<(), OutboxOverrun> {
        self.try_send_pane_batch(pool, vec![frame])
    }

    /// Atomically reserves and enqueues an entire pane batch into `pool`.
    ///
    /// Validates every frame size and the total batch bytes against the target
    /// pool BEFORE queuing any frame (all-or-nothing). On overrun, zero frames
    /// from the batch are enqueued, existing bytes remain untouched before
    /// disconnect cleanup, and `self.disconnected` is latched to `true`.
    pub fn try_send_pane_batch(
        &mut self,
        pool: OutboxPool,
        frames: Vec<Bytes>,
    ) -> Result<(), OutboxOverrun> {
        if self.disconnected {
            return Err(OutboxOverrun::Disconnected);
        }

        let target = self.pool_mut(pool);
        let limit = target.limit_bytes;
        let used = target.used_bytes;

        let mut total_bytes: usize = 0;
        for frame in &frames {
            let frame_len = frame.len();
            if frame_len > limit {
                self.disconnected = true;
                return Err(OutboxOverrun::SingleFrameTooLarge {
                    pool,
                    frame_bytes: frame_len,
                    limit_bytes: limit,
                });
            }
            match total_bytes.checked_add(frame_len) {
                Some(sum) => total_bytes = sum,
                None => {
                    self.disconnected = true;
                    return Err(OutboxOverrun::PoolFull {
                        pool,
                        requested_bytes: usize::MAX,
                        used_bytes: used,
                        limit_bytes: limit,
                    });
                }
            }
        }

        let available = limit.saturating_sub(used);
        if total_bytes > available {
            self.disconnected = true;
            return Err(OutboxOverrun::PoolFull {
                pool,
                requested_bytes: total_bytes,
                used_bytes: used,
                limit_bytes: limit,
            });
        }

        target.used_bytes = used + total_bytes;
        for frame in frames {
            target.queue.push_back(frame);
        }
        Ok(())
    }

    /// Pops the next frame with strict priority drain: live `Backlog` deltas
    /// always drain before `BulkFrame` snapshots/history chunks.
    pub fn pop_next(&mut self) -> Option<OutboxEntry> {
        if let Some(bytes) = self.backlog.pop() {
            return Some(OutboxEntry {
                pool: OutboxPool::Backlog,
                bytes,
            });
        }
        self.bulk.pop().map(|bytes| OutboxEntry {
            pool: OutboxPool::BulkFrame,
            bytes,
        })
    }

    /// Pops the next frame from a specific pool, releasing its byte charge.
    pub fn pop_pool(&mut self, pool: OutboxPool) -> Option<Bytes> {
        self.pool_mut(pool).pop()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn buf(len: usize, fill: u8) -> Bytes {
        Bytes::from(vec![fill; len])
    }

    #[test]
    fn default_limits_match_16mib_backlog_and_8mib_bulk() {
        let outbox = ViewerOutbox::new();
        assert_eq!(outbox.limit_bytes(OutboxPool::Backlog), 16 * 1024 * 1024);
        assert_eq!(outbox.limit_bytes(OutboxPool::BulkFrame), 8 * 1024 * 1024);
        assert!(outbox.is_empty());
        assert!(!outbox.is_disconnected());
    }

    #[test]
    fn independent_pools_allow_10mib_backlog_and_8mib_bulk_simultaneously() {
        let mut outbox = ViewerOutbox::new();
        outbox
            .try_send(OutboxPool::Backlog, buf(10 * 1024 * 1024, b'd'))
            .expect("10 MiB backlog fits");
        outbox
            .try_send(OutboxPool::BulkFrame, buf(8 * 1024 * 1024, b's'))
            .expect("8 MiB bulk fits independently");

        assert_eq!(outbox.used_bytes(OutboxPool::Backlog), 10 * 1024 * 1024);
        assert_eq!(outbox.used_bytes(OutboxPool::BulkFrame), 8 * 1024 * 1024);
        assert_eq!(outbox.len(OutboxPool::Backlog), 1);
        assert_eq!(outbox.len(OutboxPool::BulkFrame), 1);
        assert!(!outbox.is_disconnected());
    }

    #[test]
    fn single_oversized_frame_is_rejected_upfront_without_queuing() {
        let mut outbox = ViewerOutbox::new();
        let err = outbox
            .try_send(OutboxPool::BulkFrame, buf(9 * 1024 * 1024, b'x'))
            .expect_err("9 MiB bulk frame exceeds 8 MiB cap");

        assert_eq!(
            err,
            OutboxOverrun::SingleFrameTooLarge {
                pool: OutboxPool::BulkFrame,
                frame_bytes: 9 * 1024 * 1024,
                limit_bytes: 8 * 1024 * 1024,
            }
        );
        assert_eq!(outbox.used_bytes(OutboxPool::BulkFrame), 0);
        assert_eq!(outbox.len(OutboxPool::BulkFrame), 0);
        assert!(outbox.is_disconnected());
    }

    #[test]
    fn atomic_batch_overrun_enqueues_zero_frames() {
        let mut outbox = ViewerOutbox::new();
        outbox
            .try_send(OutboxPool::Backlog, buf(10 * 1024 * 1024, b'a'))
            .expect("initial 10 MiB fits");

        // 3 * 2.5 MiB = 7.5 MiB -> 17.5 MiB > 16 MiB cap
        let batch = vec![
            buf(2 * 1024 * 1024 + 512 * 1024, 1),
            buf(2 * 1024 * 1024 + 512 * 1024, 2),
            buf(2 * 1024 * 1024 + 512 * 1024, 3),
        ];
        let err = outbox
            .try_send_pane_batch(OutboxPool::Backlog, batch)
            .expect_err("batch must fail atomically");

        assert_eq!(
            err,
            OutboxOverrun::PoolFull {
                pool: OutboxPool::Backlog,
                requested_bytes: 7 * 1024 * 1024 + 512 * 1024,
                used_bytes: 10 * 1024 * 1024,
                limit_bytes: 16 * 1024 * 1024,
            }
        );
        // Zero frames from the rejected batch were added.
        assert_eq!(outbox.len(OutboxPool::Backlog), 1);
        assert_eq!(outbox.used_bytes(OutboxPool::Backlog), 10 * 1024 * 1024);
        assert!(outbox.is_disconnected());
    }

    #[test]
    fn popping_releases_bytes_and_drains_backlog_before_bulk() {
        let mut outbox = ViewerOutbox::with_limits(1024, 1024);
        outbox
            .try_send(OutboxPool::BulkFrame, Bytes::from_static(b"bulk-1"))
            .unwrap();
        outbox
            .try_send(OutboxPool::Backlog, Bytes::from_static(b"live-1"))
            .unwrap();
        outbox
            .try_send(OutboxPool::Backlog, Bytes::from_static(b"live-2"))
            .unwrap();

        let first = outbox.pop_next().unwrap();
        assert_eq!(first.pool, OutboxPool::Backlog);
        assert_eq!(first.bytes, Bytes::from_static(b"live-1"));
        assert_eq!(outbox.used_bytes(OutboxPool::Backlog), 6);

        let second = outbox.pop_next().unwrap();
        assert_eq!(second.pool, OutboxPool::Backlog);
        assert_eq!(second.bytes, Bytes::from_static(b"live-2"));
        assert_eq!(outbox.used_bytes(OutboxPool::Backlog), 0);

        let third = outbox.pop_next().unwrap();
        assert_eq!(third.pool, OutboxPool::BulkFrame);
        assert_eq!(third.bytes, Bytes::from_static(b"bulk-1"));
        assert_eq!(outbox.used_bytes(OutboxPool::BulkFrame), 0);
        assert!(outbox.is_empty());

        // Space is fully reclaimed.
        outbox
            .try_send(OutboxPool::Backlog, buf(1024, b'z'))
            .expect("full cap reusable after drain");
    }

    #[test]
    fn slow_viewer_disconnect_does_not_affect_fast_viewer() {
        let mut slow = ViewerOutbox::with_limits(100, 100);
        let mut fast = ViewerOutbox::with_limits(100, 100);

        assert!(slow.try_send(OutboxPool::Backlog, buf(60, b'a')).is_ok());
        assert!(matches!(
            slow.try_send(OutboxPool::Backlog, buf(60, b'b')),
            Err(OutboxOverrun::PoolFull { .. })
        ));
        assert!(slow.is_disconnected());
        assert_eq!(
            slow.try_send(OutboxPool::BulkFrame, buf(1, b'c')),
            Err(OutboxOverrun::Disconnected)
        );

        // Concurrent fast viewer remains completely unaffected.
        assert!(!fast.is_disconnected());
        assert!(fast.try_send(OutboxPool::Backlog, buf(100, b'f')).is_ok());
        assert_eq!(fast.pop_next().unwrap().bytes.len(), 100);
        assert!(fast.is_empty());
    }
}
