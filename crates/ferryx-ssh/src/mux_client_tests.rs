#![cfg(unix)]
use super::*;
use crate::bridge::BridgeConnection;
use std::time::Duration;

const BOUND: Duration = Duration::from_secs(10);

/// A mux with no transport behind it whose frames go to the priority queues it is given.
fn idle_mux(
    outbound_high: mpsc::Sender<MuxFrame>,
    outbound_background: mpsc::Sender<MuxFrame>,
) -> Arc<HostMux> {
    Arc::new(HostMux {
        outbound_high,
        outbound_background,
        channels: std::sync::Mutex::new(Channels {
            next_id: 1,
            inbound: HashMap::new(),
            open_streams: 0,
            dead: false,
            idle_since: None,
            last_inbound: Instant::now(),
        }),
        _transport: std::sync::Mutex::new(None),
    })
}

#[test]
fn mux_frames_encode_length_channel_and_kind() {
    let bytes = encode_mux_frame(&MuxFrame {
        channel: 7,
        kind: MuxKind::Data,
        payload: vec![1, 2, 3],
    });
    assert_eq!(bytes, [0, 0, 0, 8, 0, 0, 0, 7, 3, 1, 2, 3]);
}

#[tokio::test]
async fn mux_frames_round_trip_through_the_reader() {
    let frame = MuxFrame {
        channel: 3,
        kind: MuxKind::Close,
        payload: b"bye".to_vec(),
    };
    let bytes = encode_mux_frame(&frame);
    let mut reader = bytes.as_slice();
    assert_eq!(read_frame_async(&mut reader).await.unwrap(), Some(frame));
    assert_eq!(read_frame_async(&mut reader).await.unwrap(), None);
    let mut unknown = &[0, 0, 0, 5, 0, 0, 0, 1, 9][..];
    assert!(read_frame_async(&mut unknown).await.is_err());
}

#[tokio::test]
async fn transport_loss_fails_every_open_connection() {
    let (client_read, helper_write) = std::io::pipe().unwrap();
    let (helper_read, client_write) = std::io::pipe().unwrap();
    let reader = tokio::net::unix::pipe::Receiver::from_owned_fd(client_read.into()).unwrap();
    let writer = tokio::net::unix::pipe::Sender::from_owned_fd(client_write.into()).unwrap();
    let mux = HostMux::start(writer, tokio::io::BufReader::new(reader), None);
    let mut first = BridgeConnection::from_mux_stream(mux.open_stream().await.unwrap());
    let mut second = BridgeConnection::from_mux_stream(mux.open_stream().await.unwrap());
    drop(helper_write);
    drop(helper_read);

    let a = tokio::time::timeout(BOUND, first.handshake())
        .await
        .unwrap();
    let b = tokio::time::timeout(BOUND, second.handshake())
        .await
        .unwrap();
    assert!(a.is_err() && b.is_err(), "{a:?} {b:?}");
    tokio::time::timeout(BOUND, async {
        while mux.alive() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("mux marks itself dead after transport loss");
    assert!(matches!(
        mux.open_stream().await,
        Err(BridgeError::ConnectionClosed)
    ));
}

#[test]
fn only_a_usage_error_without_mux_means_unsupported() {
    assert!(is_unsupported_mux(
        "Usage: ferryx-remote-helper start|daemon --root <private-root> --host-id <id> | bridge --stdio [--root <private-root>]"
    ));
    assert!(!is_unsupported_mux(
        "Usage: ferryx-remote-helper start|daemon --root <private-root> --host-id <id> | bridge --stdio|--mux [--root <private-root>]"
    ));
    assert!(!is_unsupported_mux("Permission denied (publickey)."));
    assert!(!is_unsupported_mux(""));
}

fn test_key(name: &str) -> MuxKey {
    MuxKey {
        connection: ConnectionKey::of(&crate::SshHost {
            os: None,
            id: name.into(),
            label: name.into(),
            hostname: format!("{name}.test"),
            username: None,
            port: None,
            identity_file: Some("/tmp/ferryx-test-identity".into()),
            jump_host: None,
            source: crate::SshHostSource::Manual,
            auth_method: crate::SshAuthMethod::Key,
            disabled: None,
            shell: None,
        }),
        root: format!("/tmp/{name}"),
    }
}

#[tokio::test]
async fn callers_queued_behind_a_failed_dial_share_its_error() {
    let key = test_key("failed-dial");
    let dials = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    let released = Arc::new(Mutex::new(Some(released)));
    let mut tasks = Vec::new();
    for _ in 0..5 {
        let (key, dials, released) = (key.clone(), Arc::clone(&dials), Arc::clone(&released));
        tasks.push(tokio::spawn(async move {
            open_stream_with(key, || async move {
                dials.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if let Some(wait) = released.lock().await.take() {
                    let _ = wait.await;
                }
                Err(DialError::Bridge(BridgeError::ConnectionClosed))
            })
            .await
        }));
    }
    tokio::task::yield_now().await;
    release.send(()).unwrap();
    for task in tasks {
        assert!(task.await.unwrap().is_err());
    }
    assert_eq!(
        dials.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "a failure is not redialed by every waiter"
    );

    let later = open_stream_with(key, || async { Err(DialError::Unsupported) }).await;
    assert!(
        matches!(later, Ok(Acquired::Legacy)),
        "a later caller dials again"
    );
}

#[tokio::test]
async fn open_stream_evicts_a_dead_cached_mux_and_redials() {
    let key = test_key("dead-cached-mux");
    // Construct a cached mux whose outbound channel is already closed while `dead` is still false:
    // this reproduces the exact race where `is_alive()` returns true just before `open()` fails.
    let (outbound_high, outbound_rx) = mpsc::channel(1);
    let (outbound_background, _outbound_bg_rx) = mpsc::channel(1);
    drop(outbound_rx);
    let broken_mux = Arc::new(HostMux {
        outbound_high,
        outbound_background,
        channels: std::sync::Mutex::new(Channels {
            next_id: 1,
            inbound: HashMap::new(),
            open_streams: 0,
            dead: false,
            idle_since: None,
            last_inbound: Instant::now(),
        }),
        _transport: std::sync::Mutex::new(None),
    });
    REGISTRY
        .slots
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(key.clone(), Slot::Live(Arc::clone(&broken_mux)));

    let dials = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let dials_for_cb = Arc::clone(&dials);
    let (fresh_high, _fresh_high_rx) = mpsc::channel(OUTBOUND_HIGH_DEPTH);
    let (fresh_background, _fresh_background_rx) = mpsc::channel(OUTBOUND_BACKGROUND_DEPTH);
    let fresh_mux = idle_mux(fresh_high, fresh_background);
    let fresh_for_cb = Arc::clone(&fresh_mux);

    let acquired = open_stream_with(key.clone(), || async move {
        dials_for_cb.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(fresh_for_cb)
    })
    .await
    .expect("must evict the dead cached mux and redial transparently");

    assert_eq!(dials.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(
        !broken_mux.alive(),
        "evicted broken mux must be marked dead"
    );
    let Acquired::Stream(stream) = acquired else {
        panic!("expected a live mux stream after redial");
    };
    assert_ne!(
        stream.channel(),
        0,
        "the redialed mux hands out a real channel"
    );
    assert!(matches!(
        existing_slot(&key),
        Some(ExistingSlot::Live(live)) if Arc::ptr_eq(&live, &fresh_mux)
    ));
    invalidate_key(&key);
}

#[tokio::test]
async fn open_waits_for_outbound_backpressure_and_release_delivers_close() {
    let (outbound_high, mut outbound_rx) = mpsc::channel(1);
    let (outbound_background, _outbound_bg_rx) = mpsc::channel(1);
    // Saturate the bounded high-priority outbound queue to simulate bursty traffic from active panes.
    outbound_high
        .send(MuxFrame {
            channel: 99,
            kind: MuxKind::Data,
            payload: vec![1, 2, 3],
        })
        .await
        .unwrap();

    let mux = idle_mux(outbound_high.clone(), outbound_background);

    let opener = {
        let mux = Arc::clone(&mux);
        tokio::spawn(async move { mux.open_stream().await })
    };

    // Drain the filler frame; the waiting open must now proceed and emit MuxKind::Open.
    let filler = tokio::time::timeout(BOUND, outbound_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!((filler.channel, filler.kind), (99, MuxKind::Data));

    let stream = tokio::time::timeout(BOUND, opener)
        .await
        .unwrap()
        .unwrap()
        .expect("open must wait for backpressure instead of failing with ConnectionClosed");
    let open_frame = tokio::time::timeout(BOUND, outbound_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let ch = stream.channel();
    assert_eq!((open_frame.channel, open_frame.kind), (ch, MuxKind::Open));

    // Saturate outbound again before dropping the stream; release must still deliver Close.
    outbound_high
        .send(MuxFrame {
            channel: 99,
            kind: MuxKind::Data,
            payload: vec![4, 5, 6],
        })
        .await
        .unwrap();
    drop(stream);

    let filler2 = tokio::time::timeout(BOUND, outbound_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!((filler2.channel, filler2.kind), (99, MuxKind::Data));
    let close_frame = tokio::time::timeout(BOUND, outbound_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (close_frame.channel, close_frame.kind),
        (ch, MuxKind::Close)
    );
}

#[tokio::test]
async fn high_priority_stream_jumps_ahead_of_24_saturating_background_streams_on_slow_link() {
    use tokio::io::{AsyncWrite, AsyncWriteExt};

    // A narrow-link writer that blocks every write behind a permit so frames back up in
    // `HostMux`'s priority queues just like a congested DERP/SSH pipe.
    struct GatedWriter {
        inner: tokio::io::DuplexStream,
        write_permits: Arc<tokio::sync::Semaphore>,
        write_started: Arc<tokio::sync::Notify>,
    }

    impl AsyncWrite for GatedWriter {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            let acquired = self
                .write_permits
                .try_acquire()
                .map(|permit| permit.forget())
                .is_ok();
            if acquired {
                self.write_started.notify_waiters();
                return std::pin::Pin::new(&mut self.inner).poll_write(cx, buf);
            }
            // Park until the test releases a link permit.
            let waker = cx.waker().clone();
            let sem = Arc::clone(&self.write_permits);
            tokio::spawn(async move {
                let Ok(permit) = sem.acquire().await else {
                    return;
                };
                // Return the permit so poll_write consumes it on wakeup.
                drop(permit);
                waker.wake();
            });
            std::task::Poll::Pending
        }

        fn poll_flush(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.inner).poll_flush(cx)
        }

        fn poll_shutdown(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    let (client_out, mut wire_in) = tokio::io::duplex(256 * 1024);
    let (_wire_out, client_in) = tokio::io::duplex(64 * 1024);
    let permits = Arc::new(tokio::sync::Semaphore::new(24));
    let write_started = Arc::new(tokio::sync::Notify::new());
    let writer = GatedWriter {
        inner: client_out,
        write_permits: Arc::clone(&permits),
        write_started: Arc::clone(&write_started),
    };

    let mux = HostMux::start(writer, client_in, None);

    // Open 24 background streams and drain their 24 initial Open frames through the link.
    let mut bg_streams = Vec::with_capacity(24);
    for _ in 0..24 {
        let s = mux.open_stream().await.unwrap();
        s.set_priority(StreamPriority::Background);
        bg_streams.push(s);
    }

    async fn read_one_frame(reader: &mut tokio::io::DuplexStream) -> MuxFrame {
        read_frame_async(reader).await.unwrap().expect("mux frame")
    }

    for _ in 0..24 {
        let frame = tokio::time::timeout(BOUND, read_one_frame(&mut wire_in))
            .await
            .unwrap();
        assert_eq!(frame.kind, MuxKind::Open);
    }

    // Link is now congested (0 permits). Saturate the background queue with 48 frames across all 24
    // background streams (2 each); the first frame parks inside write_task, the rest fill outbound_background.
    for (i, stream) in bg_streams.iter_mut().enumerate() {
        stream
            .write_all(format!("bg-{i}-frame-1").as_bytes())
            .await
            .unwrap();
        stream
            .write_all(format!("bg-{i}-frame-2").as_bytes())
            .await
            .unwrap();
    }

    // While the 24 background streams are backed up behind the slow link, open an active
    // High-priority stream and send its initial render request. Neither may block on outbound_background.
    let mut active = tokio::time::timeout(BOUND, mux.open_stream())
        .await
        .unwrap()
        .expect("active stream open must not be HoL-blocked by saturated background queue");
    let active_ch = active.channel();
    tokio::time::timeout(BOUND, active.write_all(b"active-initial-render"))
        .await
        .unwrap()
        .expect("active stream write must not be HoL-blocked by saturated background queue");

    // Allow just 3 frames across the congested link: at most 1 in-flight background frame that was
    // already dequeued by write_task before `active` arrived, followed IMMEDIATELY by active's Open
    // and active's Data frame — jumping ahead of all remaining 47 queued background frames!
    permits.add_permits(3);
    let mut first_three = Vec::with_capacity(3);
    for _ in 0..3 {
        first_three.push(
            tokio::time::timeout(BOUND, read_one_frame(&mut wire_in))
                .await
                .unwrap(),
        );
    }
    let active_open_pos = first_three
        .iter()
        .position(|f| f.channel == active_ch && f.kind == MuxKind::Open)
        .expect("active stream Open must be delivered within first 3 frames ahead of 47 bg frames");
    let active_data_pos = first_three
        .iter()
        .position(|f| {
            f.channel == active_ch
                && f.kind == MuxKind::Data
                && f.payload == b"active-initial-render"
        })
        .expect("active stream Data must be delivered within first 3 frames ahead of 47 bg frames");
    assert!(
        active_open_pos < active_data_pos,
        "active stream Open must precede its Data frame"
    );
}

#[tokio::test]
async fn invalidate_key_evicts_live_mux_and_preserves_legacy() {
    let live_key = test_key("invalidate-live");
    let (outbound_high, _outbound_high_rx) = mpsc::channel(1);
    let (outbound_background, _outbound_background_rx) = mpsc::channel(1);
    let mux = idle_mux(outbound_high, outbound_background);
    REGISTRY
        .slots
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(live_key.clone(), Slot::Live(Arc::clone(&mux)));
    assert!(mux.alive());

    invalidate_key(&live_key);
    assert!(!mux.alive(), "invalidated mux must be marked dead");
    assert!(existing_slot(&live_key).is_none());

    let legacy_key = test_key("invalidate-legacy");
    REGISTRY
        .slots
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(legacy_key.clone(), Slot::Legacy(Instant::now()));
    invalidate_key(&legacy_key);
    assert!(matches!(
        existing_slot(&legacy_key),
        Some(ExistingSlot::Legacy)
    ));
    REGISTRY
        .slots
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(&legacy_key);
}

struct FlushCountingWriter<W> {
    inner: W,
    flushes: Arc<std::sync::atomic::AtomicUsize>,
    writes: Arc<std::sync::atomic::AtomicUsize>,
}

impl<W: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for FlushCountingWriter<W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<io::Result<usize>> {
        self.writes
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        self.flushes
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[derive(Clone, Default)]
struct CountingWriterState {
    bytes: Vec<u8>,
    writes: usize,
    flushes: usize,
}

#[derive(Clone)]
struct CountingWriter {
    state: Arc<std::sync::Mutex<CountingWriterState>>,
    flushed: Arc<tokio::sync::Notify>,
}

impl CountingWriter {
    fn new() -> Self {
        Self {
            state: Arc::new(std::sync::Mutex::new(CountingWriterState::default())),
            flushed: Arc::new(tokio::sync::Notify::new()),
        }
    }
}

impl tokio::io::AsyncWrite for CountingWriter {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<io::Result<usize>> {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.writes += 1;
        guard.bytes.extend_from_slice(buf);
        std::task::Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            guard.flushes += 1;
        }
        self.flushed.notify_one();
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

#[tokio::test]
async fn write_task_batches_queued_frames_into_far_fewer_flushes_and_handles_truncated_header() {
    let (wire_out, mut wire_in) = tokio::io::duplex(256 * 1024);
    let flushes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let writes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counting = FlushCountingWriter {
        inner: wire_out,
        flushes: Arc::clone(&flushes),
        writes: Arc::clone(&writes),
    };
    let buffered = tokio::io::BufWriter::with_capacity(64 * 1024, counting);

    let (high_tx, high_rx) = mpsc::channel(256);
    let (bg_tx, bg_rx) = mpsc::channel(256);
    let mux = idle_mux(high_tx.clone(), bg_tx.clone());

    // Pre-fill 64 small frames before spawning write_task so they are immediately ready to batch.
    for i in 0..64u32 {
        bg_tx
            .send(MuxFrame {
                channel: 1,
                kind: MuxKind::Data,
                payload: format!("frame-{i:03}").into_bytes(),
            })
            .await
            .unwrap();
    }
    drop(high_tx);
    drop(bg_tx);

    let writer_handle = tokio::spawn(write_task(buffered, high_rx, bg_rx, Arc::downgrade(&mux)));
    drop(mux);
    for i in 0..64u32 {
        let frame = read_frame_async(&mut wire_in)
            .await
            .unwrap()
            .expect("mux frame");
        assert_eq!(frame.channel, 1);
        assert_eq!(frame.kind, MuxKind::Data);
        assert_eq!(frame.payload, format!("frame-{i:03}").into_bytes());
    }
    writer_handle.await.unwrap();

    let flush_count = flushes.load(std::sync::atomic::Ordering::Relaxed);
    let write_count = writes.load(std::sync::atomic::Ordering::Relaxed);
    assert!(
        flush_count <= 4,
        "64 pre-queued small frames should coalesce into <=4 flushes, got {flush_count}"
    );
    assert!(
        write_count <= 4,
        "64 pre-queued small frames through 64 KiB BufWriter should coalesce into <=4 underlying writes, got {write_count}"
    );

    // Bad condition: truncated 2-byte frame header must return UnexpectedEof (not Ok(None)).
    let mut truncated: &[u8] = &[0x00, 0x01];
    let err = read_frame_async(&mut truncated).await.unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    let mut empty: &[u8] = &[];
    assert!(read_frame_async(&mut empty).await.unwrap().is_none());
}

#[tokio::test]
async fn write_task_coalesces_queued_burst_and_flushes_single_keystroke_immediately() {
    // 1. Single interactive keystroke flushes immediately with 1 write + 1 flush.
    let writer = CountingWriter::new();
    let (high_tx, high_rx) = mpsc::channel(64);
    let (bg_tx, bg_rx) = mpsc::channel(64);
    let task = tokio::spawn(write_task(writer.clone(), high_rx, bg_rx, Weak::new()));

    let keystroke = MuxFrame {
        channel: 1,
        kind: MuxKind::Data,
        payload: b"a".to_vec(),
    };
    let notified = writer.flushed.notified();
    high_tx.send(keystroke.clone()).await.unwrap();
    tokio::time::timeout(BOUND, notified).await.unwrap();
    {
        let guard = writer.state.lock().unwrap();
        assert_eq!(guard.writes, 1);
        assert_eq!(guard.flushes, 1);
        assert_eq!(guard.bytes, encode_mux_frame(&keystroke));
    }
    drop(high_tx);
    drop(bg_tx);
    tokio::time::timeout(BOUND, task).await.unwrap().unwrap();

    // 2. Queued burst across high + background coalesces into one write_all + flush while
    //    preserving strict high-over-background priority.
    let writer = CountingWriter::new();
    let (high_tx, high_rx) = mpsc::channel(64);
    let (bg_tx, bg_rx) = mpsc::channel(64);
    for i in 0..12u32 {
        bg_tx
            .try_send(MuxFrame {
                channel: 100 + i,
                kind: MuxKind::Data,
                payload: vec![0xBB; 64],
            })
            .unwrap();
    }
    for i in 0..12u32 {
        high_tx
            .try_send(MuxFrame {
                channel: i,
                kind: MuxKind::Data,
                payload: vec![0xAA; 64],
            })
            .unwrap();
    }
    drop(high_tx);
    drop(bg_tx);
    tokio::time::timeout(
        BOUND,
        write_task(writer.clone(), high_rx, bg_rx, Weak::new()),
    )
    .await
    .unwrap();

    let guard = writer.state.lock().unwrap();
    assert_eq!(
        guard.flushes, 1,
        "24 queued 64B frames must coalesce into a single write_all + flush"
    );
    assert_eq!(guard.writes, 1);
    let mut slice = guard.bytes.as_slice();
    let mut decoded = Vec::new();
    while let Some(frame) = read_frame_async(&mut slice).await.unwrap() {
        decoded.push(frame);
    }
    assert_eq!(decoded.len(), 24);
    for i in 0..12usize {
        assert_eq!(decoded[i].channel, i as u32);
    }
    for i in 0..12usize {
        assert_eq!(decoded[12 + i].channel, 100 + i as u32);
    }
}

#[tokio::test]
#[ignore = "10WH benchmark"]
async fn bench_mux_write_task_batching_10wh() {
    const FRAMES: usize = 4_096;
    let (wire_out, mut wire_in) = tokio::io::duplex(512 * 1024);
    let flushes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let writes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counting = FlushCountingWriter {
        inner: wire_out,
        flushes: Arc::clone(&flushes),
        writes: Arc::clone(&writes),
    };
    let buffered = tokio::io::BufWriter::with_capacity(64 * 1024, counting);

    let (high_tx, high_rx) = mpsc::channel(256);
    let (bg_tx, bg_rx) = mpsc::channel(256);
    let mux = idle_mux(high_tx.clone(), bg_tx.clone());

    let writer_handle = tokio::spawn(write_task(buffered, high_rx, bg_rx, Arc::downgrade(&mux)));
    let reader_handle = tokio::spawn(async move {
        let mut count = 0usize;
        while let Some(_frame) = read_frame_async(&mut wire_in).await.unwrap() {
            count += 1;
        }
        count
    });

    let start = std::time::Instant::now();
    let payload = vec![b'x'; 256];
    for _ in 0..FRAMES {
        bg_tx
            .send(MuxFrame {
                channel: 1,
                kind: MuxKind::Data,
                payload: payload.clone(),
            })
            .await
            .unwrap();
    }
    drop(high_tx);
    drop(bg_tx);
    drop(mux);
    writer_handle.await.unwrap();
    let received = reader_handle.await.unwrap();
    let elapsed = start.elapsed();

    assert_eq!(received, FRAMES);
    println!(
        "10WH_BENCH ferryx_ssh::mux_write_task frames={FRAMES} elapsed_ms={:.2} underlying_writes={} flushes={}",
        elapsed.as_secs_f64() * 1_000.0,
        writes.load(std::sync::atomic::Ordering::Relaxed),
        flushes.load(std::sync::atomic::Ordering::Relaxed),
    );
}

#[tokio::test]
#[ignore = "10WH benchmark"]
async fn bench_write_task_coalesced_burst_64b() {
    const FRAMES: usize = 20_000;
    let writer = CountingWriter::new();
    let (high_tx, high_rx) = mpsc::channel(1024);
    let (bg_tx, bg_rx) = mpsc::channel(1024);
    let task = tokio::spawn(write_task(writer.clone(), high_rx, bg_rx, Weak::new()));

    let start = Instant::now();
    for i in 0..FRAMES {
        high_tx
            .send(MuxFrame {
                channel: 1,
                kind: MuxKind::Data,
                payload: vec![(i & 0xFF) as u8; 64],
            })
            .await
            .unwrap();
    }
    drop(high_tx);
    drop(bg_tx);
    task.await.unwrap();
    let elapsed = start.elapsed();
    let guard = writer.state.lock().unwrap();
    assert_eq!(guard.bytes.len(), FRAMES * (9 + 64));
    println!(
        "10WH_BENCH ssh_mux_write_task_64b frames={} writes={} flushes={} elapsed_ms={:.3}",
        FRAMES,
        guard.writes,
        guard.flushes,
        elapsed.as_secs_f64() * 1000.0
    );
}
