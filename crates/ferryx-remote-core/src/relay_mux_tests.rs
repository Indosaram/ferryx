use super::*;
use crate::session_transport::serve_secure_gateway;
use crate::test_support::encrypted_pair;
use std::sync::atomic::AtomicUsize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

async fn start_echo_server() -> (std::net::SocketAddr, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let accepted = Arc::new(AtomicUsize::new(0));
    let accepted_bg = Arc::clone(&accepted);
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            accepted_bg.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 16 * 1024];
                loop {
                    match socket.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if socket.write_all(&buf[..n]).await.is_err() {
                                break;
                            }
                        }
                    }
                }
                let _ = socket.shutdown().await;
            });
        }
    });
    (addr, accepted)
}

#[tokio::test]
async fn many_concurrent_channels_share_one_encrypted_tunnel() {
    let (addr, accepted) = start_echo_server().await;
    let (client_secure, server_secure) = encrypted_pair().await;

    let server_task = tokio::spawn(async move {
        serve_secure_gateway(server_secure, move || async move {
            tokio::net::TcpStream::connect(addr).await
        })
        .await
    });

    let mux = RelayMuxClient::handshake(
        client_secure,
        Duration::from_secs(30),
        Duration::from_secs(90),
    )
    .await
    .expect("mux handshake");

    let mut tasks = Vec::new();
    for i in 0..32u32 {
        let mux = Arc::clone(&mux);
        tasks.push(tokio::spawn(async move {
            let mut stream = mux.open_stream().expect("open channel");
            let payload = format!("channel-{i}-{}", "x".repeat(4096)).into_bytes();
            stream.write_all(&payload).await.unwrap();
            stream.shutdown().await.unwrap();
            let mut reply = Vec::new();
            stream.read_to_end(&mut reply).await.unwrap();
            assert_eq!(reply, payload);
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    assert_eq!(accepted.load(Ordering::SeqCst), 32);
    mux.mark_dead();
    let _ = tokio::time::timeout(Duration::from_secs(5), server_task).await;
}

#[tokio::test]
async fn legacy_http_client_still_works_through_serve_secure_gateway() {
    let (addr, accepted) = start_echo_server().await;
    let (mut client_secure, server_secure) = encrypted_pair().await;

    let server_task = tokio::spawn(async move {
        serve_secure_gateway(server_secure, move || async move {
            tokio::net::TcpStream::connect(addr).await
        })
        .await
    });

    let req = b"GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n";
    client_secure.send_frame(req).await.unwrap();
    let echoed = client_secure.recv_frame().await.unwrap();
    assert_eq!(echoed, req);
    assert_eq!(accepted.load(Ordering::SeqCst), 1);
    drop(client_secure);
    let _ = tokio::time::timeout(Duration::from_secs(5), server_task).await;
}

#[tokio::test]
async fn older_daemon_replying_http_400_returns_unsupported() {
    let (client_secure, mut server_secure) = encrypted_pair().await;

    let old_daemon = tokio::spawn(async move {
        let first = server_secure.recv_frame().await.unwrap();
        assert_eq!(first, RELAY_MUX_HELLO);
        server_secure
            .send_frame(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
    });

    let err = RelayMuxClient::handshake(
        client_secure,
        Duration::from_secs(30),
        Duration::from_secs(90),
    )
    .await
    .err()
    .expect("must reject legacy reply");
    assert!(matches!(err, MuxHandshakeError::Unsupported), "{err:?}");
    old_daemon.await.unwrap();
}

#[tokio::test]
async fn large_burst_on_one_channel_does_not_starve_another_channel() {
    let (addr, _) = start_echo_server().await;
    let (client_secure, server_secure) = encrypted_pair().await;

    let server_task = tokio::spawn(async move {
        serve_secure_gateway(server_secure, move || async move {
            tokio::net::TcpStream::connect(addr).await
        })
        .await
    });

    let mux = RelayMuxClient::handshake(
        client_secure,
        Duration::from_secs(30),
        Duration::from_secs(90),
    )
    .await
    .expect("mux handshake");

    let mut heavy = mux.open_stream().unwrap();
    let mut light = mux.open_stream().unwrap();

    let big = vec![b'A'; 512 * 1024];
    heavy.write_all(&big).await.unwrap();
    light.write_all(b"ping-keystroke").await.unwrap();
    light.shutdown().await.unwrap();

    let mut light_reply = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), light.read_to_end(&mut light_reply))
        .await
        .expect("light channel must not starve behind heavy burst")
        .unwrap();
    assert_eq!(light_reply, b"ping-keystroke");

    heavy.shutdown().await.unwrap();
    let mut heavy_reply = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), heavy.read_to_end(&mut heavy_reply))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(heavy_reply.len(), big.len());

    mux.mark_dead();
    let _ = tokio::time::timeout(Duration::from_secs(5), server_task).await;
}

#[tokio::test]
async fn transport_loss_closes_open_streams_with_eof() {
    let (addr, _) = start_echo_server().await;
    let (client_secure, server_secure) = encrypted_pair().await;

    let server_task = tokio::spawn(async move {
        serve_secure_gateway(server_secure, move || async move {
            tokio::net::TcpStream::connect(addr).await
        })
        .await
    });

    let mux = RelayMuxClient::handshake(
        client_secure,
        Duration::from_secs(30),
        Duration::from_secs(90),
    )
    .await
    .expect("mux handshake");

    let mut stream = mux.open_stream().unwrap();
    stream.write_all(b"hello").await.unwrap();
    let mut buf = [0u8; 5];
    stream.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"hello");

    server_task.abort();
    let mut tail = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut tail))
        .await
        .expect("stream wakes on transport loss")
        .unwrap();
    assert!(!mux.is_live());
}

/// Ending the runtime that drives a mux drops its reader without a transport error. The mux must
/// still report dead: the registry would otherwise hand its streams to another runtime, where
/// they wait for bytes nobody reads.
#[test]
fn a_mux_whose_runtime_is_gone_is_not_live() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mux = runtime.block_on(async {
        let (addr, _) = start_echo_server().await;
        let (client_secure, server_secure) = encrypted_pair().await;
        tokio::spawn(async move {
            serve_secure_gateway(server_secure, move || async move {
                tokio::net::TcpStream::connect(addr).await
            })
            .await
        });
        RelayMuxClient::handshake(
            client_secure,
            Duration::from_secs(30),
            Duration::from_secs(90),
        )
        .await
        .expect("mux handshake")
    });
    assert!(mux.is_live());

    drop(runtime);

    assert!(!mux.is_live());
    assert!(mux.open_stream().is_err());
}

/// A gateway that stops reading one channel must not stall the mux read loop: once that
/// channel's backlog reaches its hard cap it is reset, while Pong and every other channel keep
/// flowing.
#[tokio::test]
async fn a_stalled_channel_is_reset_without_blocking_pong_or_other_channels() {
    let (mut client, server_secure) = encrypted_pair().await;
    // The first gateway connection echoes; every later one is never read.
    let unread: Arc<Mutex<Vec<tokio::io::DuplexStream>>> = Arc::default();
    let connects = Arc::new(AtomicUsize::new(0));
    let server_task = tokio::spawn({
        let unread = Arc::clone(&unread);
        async move {
            serve_secure_gateway(server_secure, move || {
                let unread = Arc::clone(&unread);
                let echo = connects.fetch_add(1, Ordering::SeqCst) == 0;
                async move {
                    let (gateway, mut peer) = tokio::io::duplex(1024);
                    if echo {
                        tokio::spawn(async move {
                            let mut buf = vec![0u8; 4096];
                            loop {
                                match peer.read(&mut buf).await {
                                    Ok(0) | Err(_) => break,
                                    Ok(n) => {
                                        if peer.write_all(&buf[..n]).await.is_err() {
                                            break;
                                        }
                                    }
                                }
                            }
                        });
                    } else {
                        unread.lock().unwrap().push(peer);
                    }
                    Ok::<_, io::Error>(gateway)
                }
            })
            .await
        }
    });

    let exchange = async {
        client.send_frame(RELAY_MUX_HELLO).await.unwrap();
        assert_eq!(client.recv_frame().await.unwrap(), RELAY_MUX_HELLO_OK);

        // Channel 2 gets the echoing gateway, proven by its first round trip.
        client
            .send_frame(&encode_mux_frame(2, MuxKind::Open, &[]))
            .await
            .unwrap();
        client
            .send_frame(&encode_mux_frame(2, MuxKind::Data, b"hello"))
            .await
            .unwrap();
        let mut echoed = Vec::new();
        while echoed != b"hello" {
            let frame = client.recv_frame().await.unwrap();
            if let Some((2, MuxKind::Data, payload)) = decode_mux_frame(&frame) {
                echoed.extend_from_slice(payload);
            }
        }

        // Channel 1 floods a gateway that never reads, past its hard cap.
        client
            .send_frame(&encode_mux_frame(1, MuxKind::Open, &[]))
            .await
            .unwrap();
        let chunk = vec![b'x'; RELAY_MUX_SEGMENT];
        for _ in 0..CHANNEL_INBOUND_MAX / RELAY_MUX_SEGMENT + 8 {
            client
                .send_frame(&encode_mux_frame(1, MuxKind::Data, &chunk))
                .await
                .unwrap();
        }
        client
            .send_frame(&encode_mux_frame(0, MuxKind::Ping, b"probe"))
            .await
            .unwrap();
        client
            .send_frame(&encode_mux_frame(2, MuxKind::Data, b"after"))
            .await
            .unwrap();

        let (mut reset, mut ponged) = (false, false);
        let mut echoed = Vec::new();
        while !(reset && ponged && echoed == b"after") {
            let frame = client.recv_frame().await.unwrap();
            match decode_mux_frame(&frame).expect("mux frame") {
                (1, MuxKind::Close, _) => reset = true,
                (0, MuxKind::Pong, payload) => {
                    assert_eq!(payload, b"probe");
                    ponged = true;
                }
                (2, MuxKind::Data, payload) => echoed.extend_from_slice(payload),
                _ => {}
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(10), exchange)
        .await
        .expect("a stalled channel must not block the mux read loop");

    drop(client);
    let _ = tokio::time::timeout(Duration::from_secs(5), server_task).await;
}

/// A request several times the hard cap (a chat turn with images) reaches a gateway that is still
/// busy when the cap is reached: the sender is slowed down, not cut off. The clock is virtual: the
/// gateway's second passes only once nothing else can go on, which is when the cap was reached.
#[tokio::test(start_paused = true)]
async fn a_request_past_the_cap_waits_for_a_busy_gateway() {
    const FRAMES: usize = 3 * CHANNEL_INBOUND_MAX / RELAY_MUX_SEGMENT;
    const TOTAL: usize = FRAMES * RELAY_MUX_SEGMENT;
    let (client, server_secure) = encrypted_pair().await;
    let server_task = tokio::spawn(serve_secure_gateway(server_secure, move || async move {
        let (gateway, mut peer) = tokio::io::duplex(64 * 1024);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let mut buf = vec![0u8; 64 * 1024];
            let mut read = 0;
            while read < TOTAL {
                match peer.read(&mut buf).await {
                    Ok(0) | Err(_) => return,
                    Ok(n) => read += n,
                }
            }
            let _ = peer.write_all(b"done").await;
        });
        Ok::<_, io::Error>(gateway)
    }));
    let mux = RelayMuxClient::handshake(client, Duration::ZERO, Duration::from_secs(90))
        .await
        .expect("mux handshake");
    let mut stream = mux.open_stream().unwrap();
    stream.write_all(&vec![b'x'; TOTAL]).await.unwrap();
    let mut answer = [0u8; 4];
    stream
        .read_exact(&mut answer)
        .await
        .expect("the channel is not reset");
    assert_eq!(&answer, b"done");
    server_task.abort();
}

/// A gateway that falls behind on a burst keeps its channel: everything sent reaches it once it
/// reads again, with no reset in between.
#[tokio::test]
async fn a_slow_gateway_keeps_its_channel_through_a_large_burst() {
    const FRAMES: usize = 300;
    let chunk = vec![b'x'; 4096];
    let total = FRAMES * chunk.len();
    let (mut client, server_secure) = encrypted_pair().await;
    let release = Arc::new(Notify::new());
    let server_task = tokio::spawn({
        let release = Arc::clone(&release);
        async move {
            serve_secure_gateway(server_secure, move || {
                let release = Arc::clone(&release);
                async move {
                    let (gateway, mut peer) = tokio::io::duplex(1024);
                    tokio::spawn(async move {
                        release.notified().await;
                        let mut buf = vec![0u8; 64 * 1024];
                        let mut read = 0;
                        while read < total {
                            match peer.read(&mut buf).await {
                                Ok(0) | Err(_) => return,
                                Ok(n) => read += n,
                            }
                        }
                        let _ = peer.write_all(b"done").await;
                    });
                    Ok::<_, io::Error>(gateway)
                }
            })
            .await
        }
    });

    let exchange = async {
        client.send_frame(RELAY_MUX_HELLO).await.unwrap();
        assert_eq!(client.recv_frame().await.unwrap(), RELAY_MUX_HELLO_OK);
        client
            .send_frame(&encode_mux_frame(1, MuxKind::Open, &[]))
            .await
            .unwrap();
        for _ in 0..FRAMES {
            client
                .send_frame(&encode_mux_frame(1, MuxKind::Data, &chunk))
                .await
                .unwrap();
        }
        // Frames are read in order, so the Pong proves every data frame was taken in.
        client
            .send_frame(&encode_mux_frame(0, MuxKind::Ping, b"probe"))
            .await
            .unwrap();
        loop {
            let frame = client.recv_frame().await.unwrap();
            match decode_mux_frame(&frame).expect("mux frame") {
                (0, MuxKind::Pong, _) => break,
                (1, MuxKind::Close, _) => panic!("a gateway that is only behind must not be reset"),
                _ => {}
            }
        }
        release.notify_one();
        let mut done = Vec::new();
        while done != b"done" {
            let frame = client.recv_frame().await.unwrap();
            match decode_mux_frame(&frame).expect("mux frame") {
                (1, MuxKind::Data, payload) => done.extend_from_slice(payload),
                (1, MuxKind::Close, _) => panic!("closed before its gateway read it all"),
                _ => {}
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(10), exchange)
        .await
        .expect("a slow gateway receives the whole burst");

    drop(client);
    let _ = tokio::time::timeout(Duration::from_secs(5), server_task).await;
}

/// Over budget a channel survives while its gateway keeps taking bytes; it is reset after
/// `CHANNEL_INBOUND_STALL` without progress, or at once at the hard cap.
#[test]
fn a_gateway_over_budget_is_reset_only_when_it_stops_draining() {
    let (sender, _rx) = mpsc::unbounded_channel();
    let load = Arc::new(InboundLoad::default());
    let mut channel = InboundChannel::new(sender, Arc::clone(&load));
    let start = Instant::now();
    load.queued.store(CHANNEL_INBOUND_BUDGET, Ordering::Release);
    assert!(channel.admit(1, start));
    assert!(channel.admit(1, start + CHANNEL_INBOUND_STALL / 2));
    // It took bytes: the stall clock restarts.
    load.written.fetch_add(1, Ordering::AcqRel);
    assert!(channel.admit(1, start + CHANNEL_INBOUND_STALL));
    assert!(channel.admit(1, start + CHANNEL_INBOUND_STALL * 3 / 2));
    assert!(!channel.admit(1, start + CHANNEL_INBOUND_STALL * 2));
    // Back under budget clears it; the hard cap resets at once.
    load.queued.store(0, Ordering::Release);
    let later = start + CHANNEL_INBOUND_STALL * 3;
    assert!(channel.admit(1, later));
    assert!(!channel.admit(CHANNEL_INBOUND_MAX + 1, later));
}

/// A channel's queued output is capped: past the budget its gateway reader waits until the
/// writer drains a frame, other channels keep their own budget, and a dead writer fails the
/// waiting reader at once.
#[tokio::test]
async fn a_channel_over_its_byte_budget_waits_for_the_writer_to_drain() {
    use futures_util::FutureExt as _;

    let queue = FairQueue::new();
    let chunk = vec![0u8; RELAY_MUX_SEGMENT];
    let mut queued = 0;
    while queue.wait_for_budget(1).now_or_never() == Some(true) {
        assert!(queue.push_data(1, &chunk));
        queued += chunk.len();
    }
    assert!(queued >= CHANNEL_OUTBOUND_BUDGET);
    assert!(queued < CHANNEL_OUTBOUND_BUDGET + 2 * RELAY_MUX_SEGMENT);
    assert_eq!(queue.wait_for_budget(2).now_or_never(), Some(true));

    let mut waiting = std::pin::pin!(queue.wait_for_budget(1));
    assert!((&mut waiting).now_or_never().is_none());
    assert!(queue.pop_next().await.is_some());
    let admitted = tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .expect("draining a frame wakes the waiting reader");
    assert!(admitted);

    while queue.wait_for_budget(1).now_or_never() == Some(true) {
        assert!(queue.push_data(1, &chunk));
    }
    let mut waiting = std::pin::pin!(queue.wait_for_budget(1));
    assert!((&mut waiting).now_or_never().is_none());
    queue.mark_dead();
    let admitted = tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .expect("a dead queue wakes the waiting reader");
    assert!(!admitted);
}

#[tokio::test]
async fn probe_liveness_now_marks_silent_mux_dead_within_reprobe_grace() {
    let (client_secure, mut server_secure) = encrypted_pair().await;
    // Complete only the FXMUX1 hello handshake, then go completely silent (simulate half-open IP).
    let server_task = tokio::spawn(async move {
        let hello = server_secure.recv_frame().await.unwrap();
        assert_eq!(hello.as_slice(), RELAY_MUX_HELLO);
        server_secure.send_frame(RELAY_MUX_HELLO_OK).await.unwrap();
        // Hold the stream open without answering any Ping frames.
        std::future::pending::<()>().await;
    });

    // Long regular ping/silence timers; `probe_liveness_now()` must evict much faster.
    let client = RelayMuxClient::handshake(
        client_secure,
        Duration::from_secs(30),
        Duration::from_millis(240),
    )
    .await
    .expect("handshake succeeds");
    assert!(client.is_live());

    client.probe_liveness_now();
    tokio::time::timeout(Duration::from_secs(2), async {
        while client.is_live() {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("probe_liveness_now must mark silent mux dead within reprobe grace");

    server_task.abort();
}

#[tokio::test]
async fn back_to_back_probe_liveness_now_after_pong_still_evicts_when_peer_goes_silent() {
    let (client_secure, mut server_secure) = encrypted_pair().await;
    let (pong_sent_tx, pong_sent_rx) = tokio::sync::oneshot::channel();
    let server_task = tokio::spawn(async move {
        let hello = server_secure.recv_frame().await.unwrap();
        assert_eq!(hello.as_slice(), RELAY_MUX_HELLO);
        server_secure.send_frame(RELAY_MUX_HELLO_OK).await.unwrap();
        // Answer the first Ping with Pong, then go silent to simulate a second network switch.
        let first_ping = server_secure.recv_frame().await.unwrap();
        let (ch, kind, payload) = decode_mux_frame(&first_ping).unwrap();
        assert_eq!((ch, kind), (0, MuxKind::Ping));
        server_secure
            .send_frame(&encode_mux_frame(0, MuxKind::Pong, payload))
            .await
            .unwrap();
        let _ = pong_sent_tx.send(());
        std::future::pending::<()>().await;
    });

    let client = RelayMuxClient::handshake(
        client_secure,
        Duration::from_secs(30),
        Duration::from_millis(300),
    )
    .await
    .expect("handshake succeeds");

    // Probe #1 succeeds and keeps the healthy mux alive.
    client.probe_liveness_now();
    pong_sent_rx.await.unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(
        client.is_live(),
        "healthy mux answering Pong must stay live"
    );

    // Probe #2 fires well within the first reprobe grace window while the peer is now silent.
    client.probe_liveness_now();
    tokio::time::timeout(Duration::from_secs(2), async {
        while client.is_live() {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("second probe_liveness_now must arm a fresh reprobe window and evict silent mux");

    server_task.abort();
}
