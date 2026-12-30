use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc::UnboundedSender, Notify};

use crate::session::Event;

const WRITE_BATCH_MAX_ITEMS: usize = 64;
const WRITE_BATCH_MAX_BYTES: usize = 256 * 1024;

pub struct SnapItem {
    pub subscription_id: u64,
    pub reservation_id: u64,
    pub snapshot_id: u64,
    pub session: UnboundedSender<Event>,
    pub bytes: Vec<u8>,
    pub last: bool,
}

pub enum Item {
    Frame(Vec<u8>),
    Snap(SnapItem),
}

impl Item {
    fn len(&self) -> usize {
        match self {
            Item::Frame(b) => b.len(),
            Item::Snap(s) => s.bytes.len(),
        }
    }
}

#[derive(Default)]
pub struct Outbox {
    queue: Mutex<VecDeque<Item>>,
    bytes: AtomicUsize,
    notify: Notify,
    closed: AtomicBool,
}

#[derive(Clone)]
pub struct ConnHandle {
    pub id: u64,
    pub outbox: Arc<Outbox>,
}

impl Outbox {
    pub fn push_frame(&self, bytes: Vec<u8>) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        self.bytes.fetch_add(bytes.len(), Ordering::AcqRel);
        self.queue
            .lock()
            .expect("outbox")
            .push_back(Item::Frame(bytes));
        self.notify.notify_one();
    }

    pub fn push_snap(&self, item: SnapItem) {
        if self.closed.load(Ordering::Acquire) {
            release(&item);
            return;
        }
        self.bytes.fetch_add(item.bytes.len(), Ordering::AcqRel);
        self.queue
            .lock()
            .expect("outbox")
            .push_back(Item::Snap(item));
        self.notify.notify_one();
    }

    pub fn queued_bytes(&self) -> usize {
        self.bytes.load(Ordering::Acquire)
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Removes the not-yet-started frames of one snapshot. When any frame is
    /// removed, the buffer release is reported here; otherwise the writer
    /// reports it after the last frame.
    pub fn drop_pending(&self, subscription_id: u64, snapshot_id: u64) {
        let mut q = self.queue.lock().expect("outbox");
        let mut removed: Option<SnapItem> = None;
        let mut kept = VecDeque::with_capacity(q.len());
        for item in q.drain(..) {
            match item {
                Item::Snap(s)
                    if s.subscription_id == subscription_id && s.snapshot_id == snapshot_id =>
                {
                    self.bytes.fetch_sub(s.bytes.len(), Ordering::AcqRel);
                    removed = Some(s);
                }
                other => kept.push_back(other),
            }
        }
        *q = kept;
        drop(q);
        if let Some(s) = removed {
            release(&s);
        }
    }

    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.notify.notify_one();
    }

    fn pop_batch(&self, out: &mut Vec<Item>, max_items: usize, max_bytes: usize) {
        out.clear();
        let mut q = self.queue.lock().expect("outbox");
        let mut drained_bytes = 0usize;
        while out.len() < max_items {
            let Some(front) = q.front() else {
                break;
            };
            let item_len = front.len();
            if !out.is_empty() && drained_bytes + item_len > max_bytes {
                break;
            }
            let item = q.pop_front().expect("checked front");
            drained_bytes += item_len;
            out.push(item);
        }
        drop(q);
        if drained_bytes > 0 {
            self.bytes.fetch_sub(drained_bytes, Ordering::AcqRel);
        }
    }

    fn drain_snapshots(&self) {
        let items: Vec<Item> = self.queue.lock().expect("outbox").drain(..).collect();
        self.bytes.store(0, Ordering::Release);
        let mut seen: Vec<(u64, u64, u64)> = Vec::new();
        for item in items {
            if let Item::Snap(s) = item {
                let key = (s.subscription_id, s.reservation_id, s.snapshot_id);
                if !seen.contains(&key) {
                    seen.push(key);
                    release(&s);
                }
            }
        }
    }
}

fn release(s: &SnapItem) {
    let _ = s.session.send(Event::Released {
        subscription_id: s.subscription_id,
        reservation_id: s.reservation_id,
        snapshot_id: s.snapshot_id,
    });
}

pub async fn run_writer<W: AsyncWrite + Unpin>(outbox: Arc<Outbox>, mut w: W) {
    let mut batch: Vec<Item> = Vec::with_capacity(WRITE_BATCH_MAX_ITEMS);
    let mut scratch: Vec<u8> = Vec::with_capacity(WRITE_BATCH_MAX_BYTES);
    loop {
        outbox.pop_batch(&mut batch, WRITE_BATCH_MAX_ITEMS, WRITE_BATCH_MAX_BYTES);
        if batch.is_empty() {
            if outbox.is_closed() {
                break;
            }
            outbox.notify.notified().await;
            continue;
        }
        let write_ok = if batch.len() == 1 {
            let bytes = match &batch[0] {
                Item::Frame(b) => b.as_slice(),
                Item::Snap(s) => s.bytes.as_slice(),
            };
            w.write_all(bytes).await.is_ok()
        } else {
            scratch.clear();
            for item in &batch {
                match item {
                    Item::Frame(b) => scratch.extend_from_slice(b),
                    Item::Snap(s) => scratch.extend_from_slice(&s.bytes),
                }
            }
            w.write_all(&scratch).await.is_ok()
        };
        if !write_ok {
            let mut seen: Vec<(u64, u64, u64)> = Vec::new();
            for item in batch.drain(..) {
                if let Item::Snap(s) = item {
                    let key = (s.subscription_id, s.reservation_id, s.snapshot_id);
                    if !seen.contains(&key) {
                        seen.push(key);
                        release(&s);
                    }
                }
            }
            break;
        }
        for item in batch.drain(..) {
            if let Item::Snap(s) = item {
                let _ = s.session.send(Event::FrameWritten {
                    subscription_id: s.subscription_id,
                    reservation_id: s.reservation_id,
                    snapshot_id: s.snapshot_id,
                    last: s.last,
                });
                if s.last {
                    release(&s);
                }
            }
        }
    }
    outbox.close();
    outbox.drain_snapshots();
    let _ = w.shutdown().await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    struct CountingWriter {
        writes: usize,
        buf: Vec<u8>,
        fail_after: Option<usize>,
    }

    impl AsyncWrite for CountingWriter {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            if self.fail_after.is_some_and(|limit| self.writes >= limit) {
                return Poll::Ready(Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "injected write failure",
                )));
            }
            self.writes += 1;
            self.buf.extend_from_slice(buf);
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn run_writer_batches_frames_and_preserves_snap_events_and_release_on_error() {
        let outbox = Arc::new(Outbox::default());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        for i in 0..100u8 {
            outbox.push_frame(vec![i; 64]);
        }
        outbox.push_snap(SnapItem {
            subscription_id: 7,
            reservation_id: 11,
            snapshot_id: 13,
            session: tx.clone(),
            bytes: b"snap-part-1".to_vec(),
            last: false,
        });
        outbox.push_snap(SnapItem {
            subscription_id: 7,
            reservation_id: 11,
            snapshot_id: 13,
            session: tx,
            bytes: b"snap-part-2".to_vec(),
            last: true,
        });
        outbox.close();

        let (mut writer_io, mut reader_io) = tokio::io::duplex(256 * 1024);
        let reader_task = tokio::spawn(async move {
            let mut all = Vec::new();
            tokio::io::AsyncReadExt::read_to_end(&mut reader_io, &mut all)
                .await
                .unwrap();
            all
        });
        run_writer(Arc::clone(&outbox), &mut writer_io).await;
        drop(writer_io);
        let received = reader_task.await.unwrap();
        assert_eq!(received.len(), 100 * 64 + b"snap-part-1snap-part-2".len());
        assert_eq!(outbox.queued_bytes(), 0);

        let mut frame_written = 0usize;
        let mut released = 0usize;
        while let Ok(ev) = rx.try_recv() {
            match ev {
                Event::FrameWritten { .. } => frame_written += 1,
                Event::Released { .. } => released += 1,
                _ => {}
            }
        }
        assert_eq!(frame_written, 2);
        assert_eq!(released, 1);

        // Verify batched write count and error-path snapshot release.
        let outbox2 = Arc::new(Outbox::default());
        let (tx2, mut rx2) = tokio::sync::mpsc::unbounded_channel();
        for _ in 0..128 {
            outbox2.push_frame(vec![b'a'; 64]);
        }
        outbox2.push_snap(SnapItem {
            subscription_id: 1,
            reservation_id: 2,
            snapshot_id: 3,
            session: tx2,
            bytes: vec![b'b'; 64],
            last: true,
        });
        outbox2.close();
        let mut counting = CountingWriter {
            writes: 0,
            buf: Vec::new(),
            fail_after: Some(2),
        };
        run_writer(Arc::clone(&outbox2), &mut counting).await;
        assert_eq!(
            counting.writes, 2,
            "128 frames must coalesce into 2 batches"
        );
        let mut released_on_err = 0usize;
        while let Ok(ev) = rx2.try_recv() {
            if matches!(ev, Event::Released { .. }) {
                released_on_err += 1;
            }
        }
        assert_eq!(
            released_on_err, 1,
            "failed write must release queued snapshot exactly once"
        );
    }

    #[tokio::test]
    #[ignore = "10WH benchmark"]
    async fn bench_outbox_batched_writer_50k_frames() {
        let outbox = Arc::new(Outbox::default());
        for _ in 0..50_000 {
            outbox.push_frame(vec![b'x'; 64]);
        }
        outbox.close();
        let mut counting = CountingWriter {
            writes: 0,
            buf: Vec::with_capacity(50_000 * 64),
            fail_after: None,
        };
        let started = std::time::Instant::now();
        run_writer(Arc::clone(&outbox), &mut counting).await;
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(counting.buf.len(), 50_000 * 64);
        println!(
            "10WH_BENCH ferryx_host::outbox_batched_writer frames=50000 writes={} elapsed_ms={elapsed_ms:.3}",
            counting.writes
        );
    }
}
