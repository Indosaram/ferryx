//! Cross-platform reusable byte buffer pool for host frame capture and scaling.
//!
//! Avoids multi-megabyte `Vec<u8>` allocation/zero-fill/deallocation churn on
//! every frame (~2 GB/s at 4K60 BGRA) across macOS, Linux, and Windows hosts.

use std::sync::{Mutex, OnceLock};

/// Bounded count of reusable frame buffers kept by [`BgraBufferPool`]
/// (matches capture queue depth plus in-flight encoder / scaling frames).
pub(crate) const BGRA_BUFFER_POOL_SLOTS: usize = 4;

/// Reusable `Vec<u8>` pool for copied BGRA / NV12 frame buffers.
pub(crate) struct BgraBufferPool {
    slots: Mutex<Vec<Vec<u8>>>,
    max_slots: usize,
}

impl BgraBufferPool {
    pub(crate) fn new(max_slots: usize) -> Self {
        Self {
            slots: Mutex::new(Vec::with_capacity(max_slots)),
            max_slots,
        }
    }

    /// Checks out an empty (`len() == 0`) buffer with at least `len` bytes of
    /// reserved capacity, reusing a pooled allocation whenever available.
    ///
    /// Oversized buffers (`capacity > len * 2`) are released so a display
    /// downsize does not pin stale multi-megabyte allocations.
    pub(crate) fn checkout(&self, len: usize) -> Vec<u8> {
        let mut buf = {
            let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(index) = slots.iter().position(|slot| slot.capacity() >= len) {
                slots.swap_remove(index)
            } else {
                slots.pop().unwrap_or_default()
            }
        };
        buf.clear();
        if len > 0 && buf.capacity() > len.saturating_mul(2) {
            // Release oversized allocations after a display downsize.
            buf = Vec::with_capacity(len);
        } else if buf.capacity() < len {
            buf.reserve_exact(len);
        }
        buf
    }

    /// Returns a buffer to the pool, evicting the smallest slot if full and the
    /// returned buffer has larger capacity.
    pub(crate) fn recycle(&self, mut buf: Vec<u8>) {
        if buf.capacity() == 0 || self.max_slots == 0 {
            return;
        }
        buf.clear();
        let evicted = {
            let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
            if slots.len() < self.max_slots {
                slots.push(buf);
                return;
            }
            if let Some((min_idx, min_cap)) = slots
                .iter()
                .enumerate()
                .map(|(idx, slot)| (idx, slot.capacity()))
                .min_by_key(|&(_, cap)| cap)
            {
                if buf.capacity() > min_cap {
                    std::mem::replace(&mut slots[min_idx], buf)
                } else {
                    buf
                }
            } else {
                buf
            }
        };
        drop(evicted);
    }

    #[cfg(any(target_os = "macos", test))]
    pub(crate) fn clear(&self) {
        let drained = std::mem::take(&mut *self.slots.lock().unwrap_or_else(|e| e.into_inner()));
        drop(drained);
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.slots.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

pub(crate) fn bgra_buffer_pool() -> &'static BgraBufferPool {
    static POOL: OnceLock<BgraBufferPool> = OnceLock::new();
    POOL.get_or_init(|| BgraBufferPool::new(BGRA_BUFFER_POOL_SLOTS))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn pool_reuses_buffers_enforces_slot_cap_and_evicts_on_downsize() {
        let pool = BgraBufferPool::new(BGRA_BUFFER_POOL_SLOTS);
        let mut first = pool.checkout(4096);
        assert!(first.is_empty());
        assert!(first.capacity() >= 4096);
        first.extend_from_slice(&[0xAB; 4096]);
        let ptr = first.as_ptr();
        pool.recycle(first);

        let reused = pool.checkout(4096);
        assert!(reused.is_empty());
        assert_eq!(
            reused.as_ptr(),
            ptr,
            "pooled buffer should be reused without reallocating"
        );
        pool.recycle(reused);

        // Exceeding the slot cap keeps at most BGRA_BUFFER_POOL_SLOTS buffers.
        for _ in 0..(BGRA_BUFFER_POOL_SLOTS + 4) {
            pool.recycle(Vec::with_capacity(4096));
        }
        assert_eq!(pool.len(), BGRA_BUFFER_POOL_SLOTS);

        // Recycling a larger buffer evicts a smaller one when full.
        let large = Vec::with_capacity(16 * 1024);
        let large_ptr = large.as_ptr();
        pool.recycle(large);
        assert_eq!(pool.len(), BGRA_BUFFER_POOL_SLOTS);
        let got_large = pool.checkout(16 * 1024);
        assert_eq!(got_large.as_ptr(), large_ptr);

        // Downsizing releases oversized buffers instead of pinning stale capacity.
        let downsize_pool = BgraBufferPool::new(1);
        downsize_pool.recycle(Vec::with_capacity(64 * 1024));
        let shrunk = downsize_pool.checkout(1024);
        assert!(shrunk.capacity() <= 2048);

        // Zero-capacity recycle is ignored and clear empties the pool.
        pool.recycle(Vec::new());
        pool.clear();
        assert_eq!(pool.len(), 0);
    }

    #[test]
    fn pool_handles_concurrent_checkout_and_recycle() {
        let pool = Arc::new(BgraBufferPool::new(BGRA_BUFFER_POOL_SLOTS));
        let handles: Vec<_> = (0..4)
            .map(|t| {
                let pool = Arc::clone(&pool);
                std::thread::spawn(move || {
                    for iter in 0..50 {
                        let size = if iter % 10 == 0 { 8192 } else { 4096 };
                        let mut buf = pool.checkout(size);
                        assert!(buf.is_empty());
                        assert!(buf.capacity() >= size);
                        buf.resize(size, (t as u8).wrapping_add(iter as u8));
                        pool.recycle(buf);
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        assert!(pool.len() <= BGRA_BUFFER_POOL_SLOTS);
    }
}
