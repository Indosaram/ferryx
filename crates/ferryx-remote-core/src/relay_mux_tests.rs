use super::*;
use crate::resume_pipe::{mint_resume_id, ResumeConfig};
use crate::session_transport::{serve_gateway, serve_secure_gateway};
use crate::test_support::encrypted_pair;
use ferryx_attach_core::crypto::write_frame;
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
async fn measure_rtt_yields_one_sample_per_answered_ping() {
    let (client_secure, server_secure) = encrypted_pair().await;
    let server_task = tokio::spawn(async move {
        serve_secure_gateway(server_secure, || async {
            Err::<tokio::io::DuplexStream, _>(io::Error::other("no gateway"))
        })
        .await
    });
    let client = RelayMuxClient::handshake(
        client_secure,
        Duration::from_secs(30),
        Duration::from_secs(90),
    )
    .await
    .expect("handshake succeeds");

    let rtts = client.measure_rtt(3, Duration::from_secs(5)).await;

    assert_eq!(rtts.len(), 3);
    server_task.abort();
}

#[tokio::test(start_paused = true)]
async fn an_empty_pong_is_ignored_and_the_mux_stays_live() {
    let (client_secure, mut server_secure) = encrypted_pair().await;
    let server_task = tokio::spawn(async move {
        let hello = server_secure.recv_frame().await.unwrap();
        assert_eq!(hello.as_slice(), RELAY_MUX_HELLO);
        server_secure.send_frame(RELAY_MUX_HELLO_OK).await.unwrap();
        while let Ok(frame) = server_secure.recv_frame().await {
            if let Some((0, MuxKind::Ping, _)) = decode_mux_frame(&frame) {
                server_secure
                    .send_frame(&encode_mux_frame(0, MuxKind::Pong, &[]))
                    .await
                    .unwrap();
            }
        }
    });
    let client = RelayMuxClient::handshake(
        client_secure,
        Duration::from_secs(30),
        Duration::from_secs(90),
    )
    .await
    .expect("handshake succeeds");

    let rtts = client.measure_rtt(3, Duration::from_secs(1)).await;

    assert!(rtts.is_empty());
    assert!(client.is_live());
    client.open_stream().expect("the mux still opens channels");
    server_task.abort();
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

#[tokio::test]
async fn probe_liveness_now_evicts_mux_ignoring_ping_even_while_sibling_data_streams() {
    let (client_secure, mut server_secure) = encrypted_pair().await;
    // Simulate a mux where an already-open sibling pane keeps streaming Data frames from host ->
    // client, while the peer stops answering Ping with Pong (unidirectional/wedged outbound path).
    let server_task = tokio::spawn(async move {
        let hello = server_secure.recv_frame().await.unwrap();
        assert_eq!(hello.as_slice(), RELAY_MUX_HELLO);
        server_secure.send_frame(RELAY_MUX_HELLO_OK).await.unwrap();
        let mut tick = tokio::time::interval(Duration::from_millis(20));
        loop {
            tick.tick().await;
            if server_secure
                .send_frame(&encode_mux_frame(1, MuxKind::Data, b"sibling-output"))
                .await
                .is_err()
            {
                break;
            }
        }
    });

    let client = RelayMuxClient::handshake(
        client_secure,
        Duration::from_secs(30),
        Duration::from_millis(240),
    )
    .await
    .expect("handshake succeeds");
    let _sibling = client.open_stream().expect("sibling channel opens");

    client.probe_liveness_now();
    tokio::time::timeout(Duration::from_secs(2), async {
        while client.is_live() {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("sibling Data frames must not satisfy a Ping reprobe without an actual Pong");

    server_task.abort();
}

fn resume_host(enabled: bool) -> Arc<ResumeHost> {
    Arc::new(ResumeHost {
        gateways: Default::default(),
        streams: ResumeRegistry::default(),
        enabled,
    })
}

fn owner(device: u8, epoch: &str) -> ResumeOwner {
    ResumeOwner {
        device_key: [device; 32],
        enrollment_epoch: epoch.to_owned(),
    }
}

/// One attach session to `host`; the far end of every gateway connection it opens is handed out.
async fn host_session(
    host: &Arc<ResumeHost>,
    owner: ResumeOwner,
    gateways: mpsc::UnboundedSender<DuplexStream>,
) -> SecureStream<DuplexStream> {
    let (client, server) = encrypted_pair().await;
    let host = Arc::clone(host);
    tokio::spawn(async move {
        serve_gateway(server, Some((host, owner)), move || {
            let (gateway, far) = tokio::io::duplex(64 * 1024);
            let handed_out = gateways.send(far);
            async move {
                handed_out.map_err(|_| io::Error::other("the test stopped listening"))?;
                Ok::<_, io::Error>(gateway)
            }
        })
        .await
    });
    client
}

async fn hello(client: &mut SecureStream<DuplexStream>, op: ResumeOp, id: &str) -> ResumeReply {
    client
        .send_frame(&resume_hello(op, id))
        .await
        .expect("send hello");
    parse_resume_reply(&client.recv_frame().await.expect("hello answer"))
}

/// Attaches the client's stream to an accepted session and carries it in a task.
async fn carry(
    client: SecureStream<DuplexStream>,
    pipe: &ResumePipe,
) -> JoinHandle<AttachmentExit> {
    let attachment = SecureAttachment::attach(client, pipe)
        .await
        .expect("attach");
    tokio::spawn(attachment.run())
}

async fn send_mux(io: &mut ResumeIo, channel: u32, kind: MuxKind, payload: &[u8]) {
    write_frame(io, &encode_mux_frame(channel, kind, payload))
        .await
        .expect("mux frame");
}

async fn expect_bytes(gateway: &mut DuplexStream, expected: &[u8]) {
    let mut received = vec![0u8; expected.len()];
    tokio::time::timeout(Duration::from_secs(5), gateway.read_exact(&mut received))
        .await
        .expect("gateway bytes in time")
        .expect("gateway bytes");
    assert_eq!(received, expected);
}

#[tokio::test]
async fn a_gateway_connection_stays_open_across_a_detach() {
    let host = resume_host(true);
    let (gateways_tx, mut gateways) = mpsc::unbounded_channel();
    let (pipe, mut io) = ResumePipe::new(ResumeConfig::client());
    let id = mint_resume_id();

    let mut client = host_session(&host, owner(1, "7"), gateways_tx.clone()).await;
    assert_eq!(
        hello(&mut client, ResumeOp::Open, &id).await,
        ResumeReply::Accepted
    );
    let first = carry(client, &pipe).await;
    send_mux(&mut io, 1, MuxKind::Open, &[]).await;
    send_mux(&mut io, 1, MuxKind::Data, b"before").await;
    let mut gateway = tokio::time::timeout(Duration::from_secs(5), gateways.recv())
        .await
        .expect("gateway opened in time")
        .expect("gateway");
    expect_bytes(&mut gateway, b"before").await;

    first.abort();
    assert!(first.await.expect_err("aborted").is_cancelled());
    // The gateway keeps writing while no session carries the stream.
    gateway.write_all(b"during").await.expect("gateway write");

    let mut client = host_session(&host, owner(1, "7"), gateways_tx).await;
    assert_eq!(
        hello(&mut client, ResumeOp::Resume, &id).await,
        ResumeReply::Accepted
    );
    let _second = carry(client, &pipe).await;
    let frame = tokio::time::timeout(
        Duration::from_secs(5),
        read_frame_or_end(&mut io, MAX_ATTACH_FRAME),
    )
    .await
    .expect("output in time")
    .expect("output")
    .expect("the stream is still open");
    assert_eq!(
        decode_mux_frame(&frame),
        Some((1, MuxKind::Data, &b"during"[..]))
    );
    send_mux(&mut io, 1, MuxKind::Data, b"after").await;
    expect_bytes(&mut gateway, b"after").await;
    assert!(gateways.try_recv().is_err(), "no second gateway connection");
}

#[tokio::test]
async fn a_resumed_mux_dials_the_gateway_of_the_resuming_session() {
    let host = resume_host(true);
    let (before_tx, mut before) = mpsc::unbounded_channel();
    let (after_tx, mut after) = mpsc::unbounded_channel();
    let (pipe, mut io) = ResumePipe::new(ResumeConfig::client());
    let id = mint_resume_id();

    let mut client = host_session(&host, owner(1, "7"), before_tx).await;
    assert_eq!(
        hello(&mut client, ResumeOp::Open, &id).await,
        ResumeReply::Accepted
    );
    let first = carry(client, &pipe).await;
    first.abort();
    assert!(first.await.expect_err("aborted").is_cancelled());

    // The gateway restarted in between, so the resuming session dials somewhere else.
    let mut client = host_session(&host, owner(1, "7"), after_tx).await;
    assert_eq!(
        hello(&mut client, ResumeOp::Resume, &id).await,
        ResumeReply::Accepted
    );
    let _second = carry(client, &pipe).await;
    send_mux(&mut io, 1, MuxKind::Open, &[]).await;
    send_mux(&mut io, 1, MuxKind::Data, b"request").await;
    let mut gateway = tokio::time::timeout(Duration::from_secs(5), after.recv())
        .await
        .expect("gateway opened in time")
        .expect("gateway");
    expect_bytes(&mut gateway, b"request").await;
    assert!(before.try_recv().is_err(), "the old gateway was not dialed");
}

#[tokio::test]
async fn a_resume_by_another_device_or_epoch_is_refused_as_unknown() {
    let host = resume_host(true);
    let (gateways_tx, _gateways) = mpsc::unbounded_channel();
    let id = mint_resume_id();
    let mut client = host_session(&host, owner(1, "7"), gateways_tx.clone()).await;
    assert_eq!(
        hello(&mut client, ResumeOp::Open, &id).await,
        ResumeReply::Accepted
    );
    drop(client);

    for other in [owner(2, "7"), owner(1, "8")] {
        let mut client = host_session(&host, other, gateways_tx.clone()).await;
        assert_eq!(
            hello(&mut client, ResumeOp::Resume, &id).await,
            ResumeReply::Denied(ResumeDenial::Unknown)
        );
    }
    let mut client = host_session(&host, owner(1, "7"), gateways_tx).await;
    assert_eq!(
        hello(&mut client, ResumeOp::Resume, &id).await,
        ResumeReply::Accepted
    );
}

#[tokio::test]
async fn a_host_with_resume_switched_off_answers_reason_three() {
    let host = resume_host(false);
    let (gateways_tx, _gateways) = mpsc::unbounded_channel();
    let mut client = host_session(&host, owner(1, "7"), gateways_tx).await;
    assert_eq!(
        hello(&mut client, ResumeOp::Open, &mint_resume_id()).await,
        ResumeReply::Denied(ResumeDenial::Disabled)
    );
}

#[tokio::test]
async fn a_session_that_names_no_owner_hands_fxmux2_to_its_gateway() {
    let (mut client, server) = encrypted_pair().await;
    let (gateways_tx, mut gateways) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        serve_secure_gateway(server, move || {
            let (gateway, far) = tokio::io::duplex(4096);
            let handed_out = gateways_tx.send(far);
            async move {
                handed_out.map_err(|_| io::Error::other("the test stopped listening"))?;
                Ok::<_, io::Error>(gateway)
            }
        })
        .await
    });
    let hello = resume_hello(ResumeOp::Open, &mint_resume_id());
    client.send_frame(&hello).await.expect("send hello");
    let mut gateway = tokio::time::timeout(Duration::from_secs(5), gateways.recv())
        .await
        .expect("gateway opened in time")
        .expect("gateway");
    expect_bytes(&mut gateway, &hello).await;
}

#[tokio::test(start_paused = true)]
async fn a_stream_detached_for_45_seconds_closes_its_gateway_and_is_forgotten() {
    let host = resume_host(true);
    let (gateways_tx, mut gateways) = mpsc::unbounded_channel();
    let (pipe, mut io) = ResumePipe::new(ResumeConfig::client());
    let id = mint_resume_id();
    let mut client = host_session(&host, owner(1, "7"), gateways_tx.clone()).await;
    assert_eq!(
        hello(&mut client, ResumeOp::Open, &id).await,
        ResumeReply::Accepted
    );
    let attached = carry(client, &pipe).await;
    send_mux(&mut io, 1, MuxKind::Open, &[]).await;
    let mut gateway = gateways.recv().await.expect("gateway");

    attached.abort();
    let detached = tokio::time::Instant::now();
    let mut byte = [0u8; 1];
    let read = tokio::time::timeout(Duration::from_secs(120), gateway.read(&mut byte))
        .await
        .expect("the gateway connection closes")
        .expect("clean close");
    assert_eq!(read, 0);
    assert!(detached.elapsed() >= Duration::from_secs(45));

    let mut client = host_session(&host, owner(1, "7"), gateways_tx).await;
    assert_eq!(
        hello(&mut client, ResumeOp::Resume, &id).await,
        ResumeReply::Denied(ResumeDenial::Unknown)
    );
}

#[tokio::test(start_paused = true)]
async fn an_attachment_that_falls_silent_is_detached_after_45_seconds() {
    let host = resume_host(true);
    let (gateways_tx, _gateways) = mpsc::unbounded_channel();
    let id = mint_resume_id();
    let mut client = host_session(&host, owner(1, "7"), gateways_tx.clone()).await;
    assert_eq!(
        hello(&mut client, ResumeOp::Open, &id).await,
        ResumeReply::Accepted
    );
    // One position exchange and then nothing: the resume hello is tag 1, received u64,
    // window u32, eof u8.
    let position = [
        &[1u8][..],
        &0u64.to_be_bytes(),
        &1024u32.to_be_bytes(),
        &[0],
    ]
    .concat();
    let mut framed = Vec::new();
    write_frame(&mut framed, &position).await.expect("frame");
    client.send_frame(&framed).await.expect("position");

    let silent_from = tokio::time::Instant::now();
    tokio::time::timeout(Duration::from_secs(120), async {
        while client.recv_frame().await.is_ok() {}
    })
    .await
    .expect("the host lets the session go");
    let silent_for = silent_from.elapsed();
    assert!(silent_for >= Duration::from_secs(45) && silent_for < Duration::from_secs(60));

    // Only the attachment ended: the stream itself still resumes.
    let mut client = host_session(&host, owner(1, "7"), gateways_tx).await;
    assert_eq!(
        hello(&mut client, ResumeOp::Resume, &id).await,
        ResumeReply::Accepted
    );
}

/// An upload writes no further than its channel's budget until the tunnel takes a frame, so many
/// large images do not pile up in memory, and a dead tunnel fails the waiting writer.
#[tokio::test]
async fn a_client_writer_over_its_budget_waits_for_the_tunnel() {
    let queue = FairQueue::new();
    let chunk = vec![0u8; RELAY_MUX_SEGMENT];
    let budget = || std::future::poll_fn(|cx| queue.poll_budget(1, cx));
    let fill = || async {
        while futures_util::poll!(std::pin::pin!(budget())).is_ready() {
            assert!(queue.push_data(1, &chunk));
        }
    };
    fill().await;
    let mut waiting = Box::pin(budget());
    assert!(futures_util::poll!(&mut waiting).is_pending());
    assert!(queue.pop_next().await.is_some());
    assert!(tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .expect("draining a frame wakes the writer"));

    fill().await;
    let mut waiting = Box::pin(budget());
    assert!(futures_util::poll!(&mut waiting).is_pending());
    queue.mark_dead();
    assert!(!tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .expect("a dead queue wakes the writer"));
}

/// A client stream nobody reads is reset at its hard cap; the tunnel and its other streams go on.
#[tokio::test]
async fn an_unread_client_stream_is_reset_without_closing_the_tunnel() {
    let (client_secure, mut host) = encrypted_pair().await;
    let (mux, ()) = tokio::join!(
        async {
            RelayMuxClient::handshake(
                client_secure,
                Duration::from_secs(300),
                Duration::from_secs(900),
            )
            .await
            .expect("mux handshake")
        },
        async {
            assert_eq!(host.recv_frame().await.unwrap(), RELAY_MUX_HELLO);
            host.send_frame(RELAY_MUX_HELLO_OK).await.unwrap();
        }
    );
    let unread = mux.open_stream().unwrap();
    let mut other = mux.open_stream().unwrap();
    let exchange = async {
        let chunk = vec![b'x'; RELAY_MUX_SEGMENT];
        for _ in 0..CHANNEL_INBOUND_MAX / RELAY_MUX_SEGMENT + 8 {
            host.send_frame(&encode_mux_frame(unread.channel, MuxKind::Data, &chunk))
                .await
                .unwrap();
        }
        host.send_frame(&encode_mux_frame(other.channel, MuxKind::Data, b"after"))
            .await
            .unwrap();
        let mut received = [0u8; 5];
        other.read_exact(&mut received).await.unwrap();
        assert_eq!(&received, b"after");
        loop {
            let frame = host.recv_frame().await.unwrap();
            if let Some((channel, MuxKind::Close, _)) = decode_mux_frame(&frame) {
                assert_eq!(channel, unread.channel);
                break;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(30), exchange)
        .await
        .expect("an unread stream must not block the tunnel");
    assert!(mux.is_live());
}

struct CountingWriter {
    inner: tokio::io::DuplexStream,
    flushes: Arc<AtomicUsize>,
    writes: Arc<AtomicUsize>,
}

impl tokio::io::AsyncWrite for CountingWriter {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let res = std::pin::Pin::new(&mut self.inner).poll_write(cx, buf);
        if matches!(res, std::task::Poll::Ready(Ok(n)) if n > 0) {
            self.writes.fetch_add(1, Ordering::SeqCst);
        }
        res
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let res = std::pin::Pin::new(&mut self.inner).poll_flush(cx);
        if matches!(res, std::task::Poll::Ready(Ok(()))) {
            self.flushes.fetch_add(1, Ordering::SeqCst);
        }
        res
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Interactive single-byte keystrokes flush immediately with zero artificial delay, while a
/// 100-frame queued burst coalesces flushes up to `WRITER_MAX_UNFLUSHED_FRAMES`.
#[tokio::test]
async fn run_writer_flushes_interactive_keystroke_immediately_and_batches_bursts() {
    let (client_io, mut server_io) = tokio::io::duplex(256 * 1024);
    let flushes = Arc::new(AtomicUsize::new(0));
    let writes = Arc::new(AtomicUsize::new(0));
    let writer = CountingWriter {
        inner: client_io,
        flushes: Arc::clone(&flushes),
        writes: Arc::clone(&writes),
    };
    let queue = FairQueue::new();
    let writer_task = tokio::spawn(run_writer(writer, MuxCipher::Stream, Arc::clone(&queue)));

    // 1. Single 1-byte keystroke: must be flushed immediately without waiting for more frames.
    assert!(queue.push_data(1, b"k"));
    let first = tokio::time::timeout(
        Duration::from_secs(2),
        read_frame_or_end(&mut server_io, MAX_ATTACH_FRAME),
    )
    .await
    .expect("single interactive keystroke must flush immediately")
    .unwrap()
    .unwrap();
    assert_eq!(
        decode_mux_frame(&first),
        Some((1, MuxKind::Data, &b"k"[..]))
    );
    // Wait briefly for the post-write flush counter to tick.
    tokio::task::yield_now().await;
    let flushes_after_single = flushes.load(Ordering::SeqCst);
    assert!(
        flushes_after_single >= 1,
        "expected immediate flush for single keystroke, got {flushes_after_single}"
    );

    // 2. Enqueue a 100-frame burst back-to-back before yielding; writer must coalesce flushes.
    for i in 0..100u8 {
        assert!(queue.push_channel_frame(2, encode_mux_frame(2, MuxKind::Data, &[i; 64]),));
    }
    for i in 0..100u8 {
        let frame = tokio::time::timeout(
            Duration::from_secs(5),
            read_frame_or_end(&mut server_io, MAX_ATTACH_FRAME),
        )
        .await
        .expect("burst frame arrives")
        .unwrap()
        .unwrap();
        assert_eq!(
            decode_mux_frame(&frame),
            Some((2, MuxKind::Data, &[i; 64][..]))
        );
    }
    queue.mark_dead();
    let _ = tokio::time::timeout(Duration::from_secs(2), writer_task).await;

    let burst_flushes = flushes.load(Ordering::SeqCst) - flushes_after_single;
    assert!(
        burst_flushes <= 8,
        "expected 100-frame burst to coalesce into <= 8 flushes (cap 32/flush), got {burst_flushes}"
    );
}

#[tokio::test]
#[ignore = "10WH benchmark"]
async fn bench_mux_and_secure_stream_throughput() {
    // 1. 100 MiB bulk SecureStream throughput (3,200 x 32 KiB frames).
    let (mut client_sec, mut server_sec) = encrypted_pair().await;
    let payload = vec![0x5Au8; RELAY_MUX_SEGMENT];
    let bulk_start = std::time::Instant::now();
    let reader = tokio::spawn(async move {
        for _ in 0..3200 {
            let _ = server_sec.recv_frame().await.unwrap();
        }
    });
    for _ in 0..3200 {
        client_sec.send_frame(&payload).await.unwrap();
    }
    reader.await.unwrap();
    let bulk_elapsed = bulk_start.elapsed();
    let bulk_mib_s = 100.0 / bulk_elapsed.as_secs_f64();
    eprintln!(
        "10WH_BENCH secure_stream_100mib elapsed_ms={:.2} mib_per_s={:.2}",
        bulk_elapsed.as_secs_f64() * 1000.0,
        bulk_mib_s
    );

    // 2. 10,000 x 256 B small-frame burst through run_writer (MuxCipher::Noise) with coalesced flushes.
    let (client_pair, mut server_pair) = encrypted_pair().await;
    let cipher = MuxCipher::noise(client_pair.transport);
    let queue = FairQueue::new();
    let flushes = Arc::new(AtomicUsize::new(0));
    let writes = Arc::new(AtomicUsize::new(0));
    let counting = CountingWriter {
        inner: client_pair.inner,
        flushes: Arc::clone(&flushes),
        writes: Arc::clone(&writes),
    };
    let writer_task = tokio::spawn(run_writer(counting, cipher, Arc::clone(&queue)));
    let small_start = std::time::Instant::now();
    let small_reader = tokio::spawn(async move {
        for _ in 0..10_000 {
            let _ = server_pair.recv_frame().await.unwrap();
        }
    });
    let small_payload = vec![0x33u8; 256];
    for _ in 0..10_000 {
        assert!(queue.push_channel_frame(1, encode_mux_frame(1, MuxKind::Data, &small_payload),));
    }
    small_reader.await.unwrap();
    let small_elapsed = small_start.elapsed();
    queue.mark_dead();
    let _ = writer_task.await;
    eprintln!(
        "10WH_BENCH mux_writer_10k_256b elapsed_ms={:.2} flushes={} writes={}",
        small_elapsed.as_secs_f64() * 1000.0,
        flushes.load(Ordering::SeqCst),
        writes.load(Ordering::SeqCst)
    );
}
