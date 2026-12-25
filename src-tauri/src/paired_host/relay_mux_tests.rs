use super::*;
use crate::remote::attach_crypto::{AttachError, AttachInitiator};
use crate::remote::attach_identity::AttachIdentity;
use crate::remote::relay_mux::RELAY_MUX_HELLO;
use crate::remote::session_transport::{establish_session, serve_secure_gateway, SessionTransport};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn random_attach_identity() -> AttachIdentity {
    let secret = x25519_dalek::StaticSecret::random_from_rng(rand::rngs::OsRng);
    AttachIdentity {
        public_key: STANDARD.encode(x25519_dalek::PublicKey::from(&secret).as_bytes()),
        private_key: STANDARD.encode(secret.to_bytes()),
    }
}

pub(crate) async fn make_mux_pair() -> (Arc<RelayMuxClient>, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                while let Ok(n) = s.read(&mut buf).await {
                    if n == 0 || s.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            });
        }
    });

    let machine = random_attach_identity();
    let dev_secret = x25519_dalek::StaticSecret::random_from_rng(rand::rngs::OsRng);
    let dev_priv = dev_secret.to_bytes();
    let (client_io, server_io) = tokio::io::duplex(256 * 1024);

    let server_task = tokio::spawn({
        let machine = machine.clone();
        async move {
            let SessionTransport::Attached { secure, .. } =
                establish_session(server_io, true, Some(&machine), "m1", "s1", "1", |_| true)
                    .await
                    .unwrap()
            else {
                panic!("expected attached")
            };
            let _ = serve_secure_gateway(secure, move || async move {
                tokio::net::TcpStream::connect(addr).await
            })
            .await;
        }
    });

    let initiator = AttachInitiator::new(&dev_priv, &machine.public_key, "m1", "s1", "1").unwrap();
    let (client_secure, _) = initiator.connect(client_io).await.unwrap();
    let mux = RelayMuxClient::handshake(
        client_secure,
        Duration::from_secs(30),
        Duration::from_secs(90),
    )
    .await
    .unwrap();
    (mux, server_task)
}

/// A mux whose host is `delay` away: everything it sends after the handshake arrives that late.
/// It opens no gateway, so only pings are answered.
pub(crate) async fn make_delayed_mux(delay: Duration) -> Arc<RelayMuxClient> {
    let machine = random_attach_identity();
    let dev_secret = x25519_dalek::StaticSecret::random_from_rng(rand::rngs::OsRng);
    let dev_priv = dev_secret.to_bytes();
    let (client_io, client_side) = tokio::io::duplex(256 * 1024);
    let (host_side, server_io) = tokio::io::duplex(256 * 1024);
    let (mut from_client, mut to_client) = tokio::io::split(client_side);
    let (mut from_host, mut to_host) = tokio::io::split(host_side);
    let lag_ms = Arc::new(AtomicU64::new(0));
    let (chunks_tx, mut chunks) =
        tokio::sync::mpsc::unbounded_channel::<(tokio::time::Instant, Vec<u8>)>();
    tokio::spawn(async move { tokio::io::copy(&mut from_client, &mut to_host).await });
    tokio::spawn({
        let lag_ms = Arc::clone(&lag_ms);
        async move {
            let mut buf = vec![0u8; 16 * 1024];
            while let Ok(n @ 1..) = from_host.read(&mut buf).await {
                let lag = Duration::from_millis(lag_ms.load(Ordering::SeqCst));
                if chunks_tx
                    .send((tokio::time::Instant::now() + lag, buf[..n].to_vec()))
                    .is_err()
                {
                    break;
                }
            }
        }
    });
    tokio::spawn(async move {
        while let Some((due, chunk)) = chunks.recv().await {
            tokio::time::sleep_until(due).await;
            if to_client.write_all(&chunk).await.is_err() {
                break;
            }
        }
    });
    tokio::spawn({
        let machine = machine.clone();
        async move {
            let SessionTransport::Attached { secure, .. } =
                establish_session(server_io, true, Some(&machine), "m1", "s1", "1", |_| true)
                    .await
                    .unwrap()
            else {
                panic!("expected attached")
            };
            let _ = serve_secure_gateway(secure, || async {
                Err::<tokio::io::DuplexStream, _>(std::io::Error::other("no gateway"))
            })
            .await;
        }
    });

    let initiator = AttachInitiator::new(&dev_priv, &machine.public_key, "m1", "s1", "1").unwrap();
    let (client_secure, _) = initiator.connect(client_io).await.unwrap();
    let mux = RelayMuxClient::handshake(
        client_secure,
        Duration::from_secs(30),
        Duration::from_secs(90),
    )
    .await
    .unwrap();
    lag_ms.store(delay.as_millis() as u64, Ordering::SeqCst);
    mux
}

/// Offers a Lan mux `candidate_ms` away to a host whose relay mux is `relay_ms` away, and answers
/// the promoted path, the failed promotion attempts and whether the offered mux survived.
async fn offer_promotion(relay_ms: u64, candidate_ms: u64) -> (Option<AttachPath>, u32, bool) {
    let registry = Arc::new(Mutex::new(Registry::new()));
    let key = MuxKey {
        host_id: "host-rtt-gate".into(),
        generation: 1,
    };
    let t0 = Instant::now();
    let relay = make_delayed_mux(Duration::from_millis(relay_ms)).await;
    let _ = open_channel_in_at(&registry, key.clone(), true, t0, || async move {
        Ok((relay, AttachPath::Relay.into()))
    })
    .await
    .unwrap();
    let permit = try_begin_promotion_in(&registry, &key, t0 + RELAY_PROMOTE_BASE).unwrap();
    let candidate = make_delayed_mux(Duration::from_millis(candidate_ms)).await;

    let promoted = permit
        .finish_if_as_fast(Some((Arc::clone(&candidate), AttachPath::Lan, None)))
        .await;

    let failures = registry
        .lock()
        .unwrap()
        .promote
        .get(&key)
        .map_or(0, |state| state.failures);
    (promoted, failures, candidate.is_live())
}

#[tokio::test(start_paused = true)]
async fn a_slower_route_is_refused_and_backed_off() {
    assert_eq!(offer_promotion(60, 300).await, (None, 1, false));
    // A slow relay is still compared, and still beats a far slower route.
    assert_eq!(offer_promotion(450, 3_000).await, (None, 1, false));
    // A route that answers nothing is refused.
    assert_eq!(offer_promotion(60, 3_600_000).await, (None, 1, false));
}

#[tokio::test(start_paused = true)]
async fn a_route_as_fast_as_the_relay_is_promoted() {
    let promoted = (Some(AttachPath::Lan), 0, true);
    assert_eq!(offer_promotion(60, 40).await, promoted);
    assert_eq!(offer_promotion(60, 74).await, promoted, "within 25 %");
    assert_eq!(offer_promotion(4, 13).await, promoted, "within 10 ms");
    // A relay that answers no ping does not hold the host on it.
    assert_eq!(offer_promotion(3_600_000, 40).await, promoted);
}

#[tokio::test]
async fn concurrent_callers_coalesce_into_a_single_dial() {
    let registry = Arc::new(Mutex::new(Registry::new()));
    let dials = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(tokio::sync::Barrier::new(1));
    let key = MuxKey {
        host_id: "host-a".into(),
        generation: 1,
    };

    let mut tasks = Vec::new();
    for i in 0..8usize {
        let registry = Arc::clone(&registry);
        let dials = Arc::clone(&dials);
        let key = key.clone();
        let _ = &gate;
        tasks.push(tokio::spawn(async move {
            let outcome = open_channel_in(&registry, key, true, || async move {
                dials.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(40)).await;
                let (mux, _srv) = make_mux_pair().await;
                Ok((mux, AttachPath::Relay.into()))
            })
            .await
            .unwrap();
            let OpenChannelOutcome::Stream {
                mut stream, path, ..
            } = outcome
            else {
                panic!("expected stream");
            };
            assert_eq!(path, AttachPath::Relay);
            let msg = format!("hi-{i}").into_bytes();
            stream.write_all(&msg).await.unwrap();
            let mut buf = vec![0u8; msg.len()];
            stream.read_exact(&mut buf).await.unwrap();
            assert_eq!(buf, msg);
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    assert_eq!(dials.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn transport_failure_falls_back_to_legacy_and_caches_it() {
    // A stream that breaks during the mux handshake says nothing about whether the daemon can
    // multiplex. Failing the request there would strand a host the legacy tunnel can still serve,
    // so the dial must report the legacy fallback and remember it for this generation.
    let registry = Mutex::new(Registry::new());
    let dials = AtomicUsize::new(0);
    let key = MuxKey {
        host_id: "broken-stream-host".into(),
        generation: 1,
    };

    let first = open_channel_in(&registry, key.clone(), true, || async {
        dials.fetch_add(1, Ordering::SeqCst);
        // The dial reached the daemon but the stream died during the mux hello. `handshake_stream`
        // reports that as `Transport`, and the registry must treat it as "use the legacy tunnel"
        // rather than failing the request. The handshake's own error classification is covered by
        // the handshake tests; what is asserted here is the fallback policy on that outcome.
        Err(Ok(MuxHandshakeError::Transport(AttachError::StreamClosed)))
    })
    .await
    .unwrap();
    assert!(
        matches!(first, OpenChannelOutcome::UseLegacy),
        "a transport failure must fall back, not fail the request"
    );

    let second = open_channel_in(&registry, key, true, || async {
        dials.fetch_add(1, Ordering::SeqCst);
        unreachable!("a cached legacy host must bypass the doomed dial")
    })
    .await
    .unwrap();
    assert!(matches!(second, OpenChannelOutcome::UseLegacy));
    assert_eq!(dials.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn transient_legacy_pin_expires_and_the_mux_is_dialed_again() {
    // One transport blip during the handshake must not keep a mux-capable host on the legacy
    // tunnel for the rest of the generation: the pin it leaves behind expires.
    let registry = Mutex::new(Registry::new());
    let key = MuxKey {
        host_id: "flaky-host".into(),
        generation: 1,
    };

    let first = open_channel_in(&registry, key.clone(), true, || async {
        Err(Ok(MuxHandshakeError::Transport(AttachError::StreamClosed)))
    })
    .await
    .unwrap();
    assert!(matches!(first, OpenChannelOutcome::UseLegacy));

    // Age the pin to its deadline instead of waiting it out.
    {
        let mut reg = registry.lock().unwrap();
        let pin = reg
            .legacy_no_mux
            .get_mut(&key)
            .expect("a transport failure pins the generation");
        assert!(matches!(pin, LegacyPin::Until(_)));
        *pin = LegacyPin::Until(Instant::now());
    }

    let (mux, _srv) = make_mux_pair().await;
    let second = open_channel_in(&registry, key.clone(), true, || async move {
        Ok((mux, AttachPath::Relay.into()))
    })
    .await
    .unwrap();
    assert!(matches!(
        second,
        OpenChannelOutcome::Stream { reused: false, .. }
    ));
    assert!(!registry.lock().unwrap().legacy_no_mux.contains_key(&key));
}

#[tokio::test]
async fn unsupported_host_caches_legacy_fallback_without_redialing() {
    let registry = Mutex::new(Registry::new());
    let dials = AtomicUsize::new(0);
    let key = MuxKey {
        host_id: "legacy-host".into(),
        generation: 2,
    };

    let first = open_channel_in(&registry, key.clone(), true, || async {
        dials.fetch_add(1, Ordering::SeqCst);
        let machine = random_attach_identity();
        let dev_secret = x25519_dalek::StaticSecret::random_from_rng(rand::rngs::OsRng);
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        tokio::spawn({
            let machine = machine.clone();
            async move {
                let SessionTransport::Attached {
                    secure: mut srv, ..
                } = establish_session(server_io, true, Some(&machine), "m1", "s1", "1", |_| true)
                    .await
                    .unwrap()
                else {
                    return;
                };
                let frame = srv.recv_frame().await.unwrap();
                assert_eq!(frame, RELAY_MUX_HELLO);
                let _ = srv.send_frame(b"HTTP/1.1 400 Bad Request\r\n\r\n").await;
            }
        });
        let init =
            AttachInitiator::new(&dev_secret.to_bytes(), &machine.public_key, "m1", "s1", "1")
                .unwrap();
        let (client_secure, _) = init.connect(client_io).await.unwrap();
        match handshake_stream(client_secure).await {
            Ok(mux) => Ok((mux, AttachPath::Relay.into())),
            Err(err) => Err(Ok(err)),
        }
    })
    .await
    .unwrap();
    assert!(matches!(first, OpenChannelOutcome::UseLegacy));

    let second = open_channel_in(&registry, key, true, || async {
        dials.fetch_add(1, Ordering::SeqCst);
        unreachable!("legacy cache must bypass dial")
    })
    .await
    .unwrap();
    assert!(matches!(second, OpenChannelOutcome::UseLegacy));
    assert_eq!(dials.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn dead_mux_is_evicted_and_redialed_on_next_open() {
    let registry = Mutex::new(Registry::new());
    let dials = AtomicUsize::new(0);
    let key = MuxKey {
        host_id: "host-recover".into(),
        generation: 1,
    };

    let (mux1, srv1) = make_mux_pair().await;
    let mux1_ref = Arc::clone(&mux1);
    let res1 = open_channel_in(&registry, key.clone(), true, || async {
        dials.fetch_add(1, Ordering::SeqCst);
        Ok((mux1, AttachPath::SshForward.into()))
    })
    .await
    .unwrap();
    assert!(matches!(
        res1,
        OpenChannelOutcome::Stream {
            path: AttachPath::SshForward,
            reused: false,
            ..
        }
    ));

    mux1_ref.mark_dead();
    srv1.abort();

    let (mux2, _srv2) = make_mux_pair().await;
    let res2 = open_channel_in(&registry, key, true, || async {
        dials.fetch_add(1, Ordering::SeqCst);
        Ok((mux2, AttachPath::Relay.into()))
    })
    .await
    .unwrap();
    assert!(matches!(
        res2,
        OpenChannelOutcome::Stream {
            path: AttachPath::Relay,
            reused: false,
            ..
        }
    ));
    assert_eq!(dials.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn relay_mux_promotes_after_cooldown_without_dropping_existing_streams() {
    let registry = Arc::new(Mutex::new(Registry::new()));
    let key = MuxKey {
        host_id: "host-promote".into(),
        generation: 1,
    };
    let t0 = Instant::now();

    let (relay_mux, _relay_srv) = make_mux_pair().await;
    let first = open_channel_in_at(&registry, key.clone(), true, t0, || async move {
        Ok((relay_mux, AttachPath::Relay.into()))
    })
    .await
    .unwrap();
    let OpenChannelOutcome::Stream {
        stream: mut existing_stream,
        path: AttachPath::Relay,
        reused: false,
        ..
    } = first
    else {
        panic!("expected initial Relay stream");
    };

    // Inside the initial 30 s cooldown, promotion does not start.
    let before_cooldown = t0 + RELAY_PROMOTE_BASE - Duration::from_secs(1);
    assert!(try_begin_promotion_in(&registry, &key, before_cooldown).is_none());

    // Once the cooldown elapses, claim promotion and install a faster SshForward mux.
    let t1 = t0 + RELAY_PROMOTE_BASE;
    let permit = try_begin_promotion_in(&registry, &key, t1)
        .expect("promotion must trigger once cooldown elapses");
    let (ssh_mux, _ssh_srv) = make_mux_pair().await;
    let promoted = permit.finish_at(Some((ssh_mux, AttachPath::SshForward)), t1);
    assert_eq!(promoted, Some(AttachPath::SshForward));

    // The pre-existing stream on the old Relay mux must still finish gracefully.
    let old_msg = b"existing-relay-stream";
    existing_stream.write_all(old_msg).await.unwrap();
    let mut old_buf = vec![0u8; old_msg.len()];
    existing_stream.read_exact(&mut old_buf).await.unwrap();
    assert_eq!(old_buf, old_msg);

    // New channel opens must immediately ride the promoted SshForward mux.
    let next = open_channel_in_at(&registry, key.clone(), true, t1, || async {
        unreachable!("promoted mux must be reused without redialing")
    })
    .await
    .unwrap();
    let OpenChannelOutcome::Stream {
        stream: mut promoted_stream,
        path: AttachPath::SshForward,
        reused: true,
        ..
    } = next
    else {
        panic!("expected reused SshForward stream after promotion");
    };
    let new_msg = b"new-ssh-stream";
    promoted_stream.write_all(new_msg).await.unwrap();
    let mut new_buf = vec![0u8; new_msg.len()];
    promoted_stream.read_exact(&mut new_buf).await.unwrap();
    assert_eq!(new_buf, new_msg);

    // No further promotion is scheduled once off Relay.
    assert!(try_begin_promotion_in(&registry, &key, t1 + Duration::from_secs(3600)).is_none());
}

#[tokio::test]
async fn concurrent_calls_during_inflight_promotion_launch_only_one_dial_and_serve_relay() {
    let registry = Arc::new(Mutex::new(Registry::new()));
    let key = MuxKey {
        host_id: "host-promote-singleflight".into(),
        generation: 1,
    };
    let t0 = Instant::now();

    let (relay_mux, _relay_srv) = make_mux_pair().await;
    let _ = open_channel_in_at(&registry, key.clone(), true, t0, || async move {
        Ok((relay_mux, AttachPath::Relay.into()))
    })
    .await
    .unwrap();

    let t1 = t0 + RELAY_PROMOTE_BASE;
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let promote_dials = Arc::new(AtomicUsize::new(0));

    let permit = try_begin_promotion_in(&registry, &key, t1).expect("first promotion wins");
    let promote_task = tokio::spawn({
        let started = Arc::clone(&started);
        let release = Arc::clone(&release);
        let promote_dials = Arc::clone(&promote_dials);
        async move {
            promote_dials.fetch_add(1, Ordering::SeqCst);
            started.notify_one();
            release.notified().await;
            let (lan_mux, _lan_srv) = make_mux_pair().await;
            permit.finish_at(Some((lan_mux, AttachPath::Lan)), t1)
        }
    });

    started.notified().await;

    // Concurrent promotion attempts while one is in flight must not start a second dial,
    // and foreground channel opens must serve immediately from the existing Relay mux.
    for i in 0..4usize {
        assert!(
            try_begin_promotion_in(&registry, &key, t1 + Duration::from_secs(60)).is_none(),
            "only one promotion dial may run per MuxKey"
        );
        let outcome = open_channel_in_at(&registry, key.clone(), true, t1, || async {
            unreachable!("live Relay mux must serve immediately during promotion")
        })
        .await
        .unwrap();
        let OpenChannelOutcome::Stream {
            mut stream,
            path: AttachPath::Relay,
            reused: true,
            ..
        } = outcome
        else {
            panic!("expected immediate reused Relay stream");
        };
        let payload = format!("fg-{i}").into_bytes();
        stream.write_all(&payload).await.unwrap();
        let mut echoed = vec![0u8; payload.len()];
        stream.read_exact(&mut echoed).await.unwrap();
        assert_eq!(echoed, payload);
    }

    release.notify_one();
    assert_eq!(promote_task.await.unwrap(), Some(AttachPath::Lan));
    assert_eq!(promote_dials.load(Ordering::SeqCst), 1);

    let after = open_channel_in_at(&registry, key, true, t1, || async {
        unreachable!("promoted Lan mux must be reused")
    })
    .await
    .unwrap();
    assert!(matches!(
        after,
        OpenChannelOutcome::Stream {
            path: AttachPath::Lan,
            reused: true,
            ..
        }
    ));
}

#[tokio::test]
async fn failed_promotion_keeps_relay_mux_intact_and_backs_off() {
    let schedule: Vec<u64> = (0..=5).map(|f| promote_backoff(f).as_secs()).collect();
    assert_eq!(schedule, vec![30, 60, 120, 240, 300, 300]);

    let registry = Arc::new(Mutex::new(Registry::new()));
    let key = MuxKey {
        host_id: "host-promote-backoff".into(),
        generation: 1,
    };
    let t0 = Instant::now();

    let (relay_mux, _relay_srv) = make_mux_pair().await;
    let relay_ref = Arc::clone(&relay_mux);
    let _ = open_channel_in_at(&registry, key.clone(), true, t0, || async move {
        Ok((relay_mux, AttachPath::Relay.into()))
    })
    .await
    .unwrap();

    // First failure at t0 + 30s -> next backoff is 60s, then 120s, 240s, 300s, 300s.
    let mut now = t0 + RELAY_PROMOTE_BASE;
    for expected_wait in [60u64, 120, 240, 300, 300] {
        let permit = try_begin_promotion_in(&registry, &key, now)
            .expect("promotion must be allowed once backoff expires");
        assert_eq!(permit.finish_at(None, now), None);
        assert!(
            relay_ref.is_live(),
            "failed promotion must leave live Relay mux intact"
        );
        let before_retry = now + Duration::from_secs(expected_wait - 1);
        assert!(
            try_begin_promotion_in(&registry, &key, before_retry).is_none(),
            "promotion must stay backed off before {expected_wait}s"
        );
        now += Duration::from_secs(expected_wait);
    }

    // Even if a dialer erroneously yields AttachPath::Relay, finish_at refuses to install it,
    // closes the unused mux, and keeps the existing Relay mux serving.
    let permit = try_begin_promotion_in(&registry, &key, now).unwrap();
    let (unused_relay, _unused_srv) = make_mux_pair().await;
    let unused_ref = Arc::clone(&unused_relay);
    assert_eq!(
        permit.finish_at(Some((unused_relay, AttachPath::Relay)), now),
        None
    );
    assert!(!unused_ref.is_live());
    assert!(relay_ref.is_live());

    let reused = open_channel_in_at(&registry, key, true, now, || async {
        unreachable!("existing Relay mux must remain live after failed promotions")
    })
    .await
    .unwrap();
    assert!(matches!(
        reused,
        OpenChannelOutcome::Stream {
            path: AttachPath::Relay,
            reused: true,
            ..
        }
    ));
}

#[tokio::test]
async fn non_relay_live_mux_never_triggers_promotion() {
    let registry = Arc::new(Mutex::new(Registry::new()));
    let t0 = Instant::now();

    for (idx, path) in [
        AttachPath::SshForward,
        AttachPath::Lan,
        AttachPath::Tailscale,
        AttachPath::Direct,
    ]
    .into_iter()
    .enumerate()
    {
        let key = MuxKey {
            host_id: format!("host-fast-{idx}"),
            generation: 1,
        };
        let (mux, _srv) = make_mux_pair().await;
        let _ = open_channel_in_at(&registry, key.clone(), true, t0, || async move {
            Ok((mux, path.into()))
        })
        .await
        .unwrap();
        assert!(
            try_begin_promotion_in(&registry, &key, t0 + Duration::from_secs(3600)).is_none(),
            "non-relay path {path:?} must never trigger promotion"
        );
    }
}

#[tokio::test]
async fn eviction_during_inflight_promotion_discards_stale_promoted_mux() {
    let registry = Arc::new(Mutex::new(Registry::new()));
    let key = MuxKey {
        host_id: "host-evict-promote".into(),
        generation: 1,
    };
    let t0 = Instant::now();

    // Case 1: evict_generation while promotion is in flight leaves `live` empty.
    let (relay1, _srv1) = make_mux_pair().await;
    let _ = open_channel_in_at(&registry, key.clone(), true, t0, || async move {
        Ok((relay1, AttachPath::Relay.into()))
    })
    .await
    .unwrap();
    let t1 = t0 + RELAY_PROMOTE_BASE;
    let permit1 = try_begin_promotion_in(&registry, &key, t1).unwrap();
    evict_generation_in(&registry, &key.host_id, key.generation);

    let (stale_ssh, _ssh_srv) = make_mux_pair().await;
    let stale_ssh_ref = Arc::clone(&stale_ssh);
    assert_eq!(
        permit1.finish_at(Some((stale_ssh, AttachPath::SshForward)), t1),
        None
    );
    assert!(!stale_ssh_ref.is_live(), "discarded mux must be closed");
    assert!(!registry.lock().unwrap().live.contains_key(&key));

    // Case 2: evict + redial a brand-new Relay mux under the SAME MuxKey while promotion is in
    // flight must still reject the stale promotion dial (slot id guard).
    let (relay2, _srv2) = make_mux_pair().await;
    let _ = open_channel_in_at(&registry, key.clone(), true, t1, || async move {
        Ok((relay2, AttachPath::Relay.into()))
    })
    .await
    .unwrap();
    let t2 = t1 + RELAY_PROMOTE_BASE;
    let permit2 = try_begin_promotion_in(&registry, &key, t2).unwrap();
    evict_host_in(&registry, &key.host_id);
    let (relay3, _srv3) = make_mux_pair().await;
    let relay3_ref = Arc::clone(&relay3);
    let _ = open_channel_in_at(&registry, key.clone(), true, t2, || async move {
        Ok((relay3, AttachPath::Relay.into()))
    })
    .await
    .unwrap();

    let (stale_lan, _lan_srv) = make_mux_pair().await;
    let stale_lan_ref = Arc::clone(&stale_lan);
    assert_eq!(
        permit2.finish_at(Some((stale_lan, AttachPath::Lan)), t2),
        None
    );
    assert!(!stale_lan_ref.is_live());
    assert!(relay3_ref.is_live());
    assert_eq!(
        registry
            .lock()
            .unwrap()
            .live
            .get(&key)
            .map(|s| s.entry.path),
        Some(AttachPath::Relay)
    );
}

#[tokio::test]
async fn dropped_promotion_permit_clears_inflight_and_backs_off() {
    let registry = Arc::new(Mutex::new(Registry::new()));
    let key = MuxKey {
        host_id: "host-drop-permit".into(),
        generation: 1,
    };
    let t0 = Instant::now();

    let (relay_mux, _relay_srv) = make_mux_pair().await;
    let relay_ref = Arc::clone(&relay_mux);
    let _ = open_channel_in_at(&registry, key.clone(), true, t0, || async move {
        Ok((relay_mux, AttachPath::Relay.into()))
    })
    .await
    .unwrap();

    let t1 = t0 + RELAY_PROMOTE_BASE;
    let permit = try_begin_promotion_in(&registry, &key, t1).unwrap();
    assert!(registry.lock().unwrap().promoting.contains_key(&key));

    // Simulate task abort/panic by dropping the permit without calling finish.
    drop(permit);

    let reg = registry.lock().unwrap();
    assert!(!reg.promoting.contains_key(&key));
    assert_eq!(reg.promote.get(&key).map(|p| p.failures), Some(1));
    assert!(relay_ref.is_live());
}

#[tokio::test]
async fn clear_promote_backoff_allows_immediate_retry_after_network_change() {
    let registry = Arc::new(Mutex::new(Registry::new()));
    let key = MuxKey {
        host_id: "host-net-change".into(),
        generation: 1,
    };
    let t0 = Instant::now();

    let (relay_mux, _relay_srv) = make_mux_pair().await;
    let _ = open_channel_in_at(&registry, key.clone(), true, t0, || async move {
        Ok((relay_mux, AttachPath::Relay.into()))
    })
    .await
    .unwrap();

    let t1 = t0 + RELAY_PROMOTE_BASE;
    let permit = try_begin_promotion_in(&registry, &key, t1).unwrap();
    assert!(permit.finish_at(None, t1).is_none());
    assert!(
        try_begin_promotion_in(&registry, &key, t1 + Duration::from_secs(1)).is_none(),
        "host is parked in promotion backoff before network change"
    );

    let t2 = t1 + Duration::from_secs(1);
    clear_promote_backoff_all_in(&registry, t2);
    let permit = try_begin_promotion_in(&registry, &key, t2)
        .expect("network change must clear promotion backoff immediately");
    drop(permit);
}

#[tokio::test]
async fn ssh_forward_mux_promotes_directly_when_direct_route_publishes() {
    let registry = Arc::new(Mutex::new(Registry::new()));
    let key = MuxKey {
        host_id: "host-ssh-to-direct".into(),
        generation: 1,
    };
    let t0 = Instant::now();

    let (ssh_mux, _ssh_srv) = make_mux_pair().await;
    let ssh_ref = Arc::clone(&ssh_mux);
    let _ = open_channel_in_at(&registry, key.clone(), true, t0, || async move {
        Ok((ssh_mux, AttachPath::SshForward.into()))
    })
    .await
    .unwrap();

    clear_promote_backoff_for_in(&registry, &key.host_id, t0);

    let DirectPromotionAction::Dial(permit) =
        begin_or_wait_direct_promotion_in(&registry, &key, t0)
    else {
        panic!("expected Dial permit for SshForward -> Direct promotion");
    };

    let DirectPromotionAction::Wait(mut waiter) =
        begin_or_wait_direct_promotion_in(&registry, &key, t0)
    else {
        panic!("concurrent direct promotion caller must coalesce onto Wait");
    };

    let (direct_mux, _direct_srv) = make_mux_pair().await;
    assert_eq!(
        permit.finish_at(Some((direct_mux, AttachPath::Direct)), t0),
        Some(AttachPath::Direct)
    );
    waiter.wait_for(|v| v.is_some()).await.unwrap();
    assert_eq!(*waiter.borrow(), Some(Some(AttachPath::Direct)));

    assert!(matches!(
        begin_or_wait_direct_promotion_in(&registry, &key, t0),
        DirectPromotionAction::AlreadyDirect
    ));
    assert!(ssh_ref.is_live());
}

#[tokio::test]
async fn evict_generation_if_dead_preserves_live_mux_and_evicts_dead_mux() {
    let registry = Arc::new(Mutex::new(Registry::new()));
    let key = MuxKey {
        host_id: "host-evict-guard".into(),
        generation: 1,
    };
    let (mux, _srv) = make_mux_pair().await;
    let mux_ref = Arc::clone(&mux);
    let _ = open_channel_in(&registry, key.clone(), true, || async move {
        Ok((mux, AttachPath::Direct.into()))
    })
    .await
    .unwrap();

    assert!(
        !evict_generation_if_dead_in(&registry, &key.host_id, key.generation),
        "live mux must survive single-channel failure"
    );
    assert!(mux_ref.is_live());
    assert!(registry.lock().unwrap().live.contains_key(&key));

    mux_ref.mark_dead();
    assert!(
        evict_generation_if_dead_in(&registry, &key.host_id, key.generation),
        "dead mux must be evicted"
    );
    assert!(!registry.lock().unwrap().live.contains_key(&key));
}

#[tokio::test]
async fn evict_direct_for_host_only_drops_direct_mux_leaving_ssh_and_relay() {
    let registry = Arc::new(Mutex::new(Registry::new()));
    let key_direct = MuxKey {
        host_id: "host-direct-drop".into(),
        generation: 1,
    };
    let key_ssh = MuxKey {
        host_id: "host-ssh-keep".into(),
        generation: 1,
    };

    let (direct_mux, _srv1) = make_mux_pair().await;
    let direct_ref = Arc::clone(&direct_mux);
    let _ = open_channel_in(&registry, key_direct.clone(), true, || async move {
        Ok((direct_mux, AttachPath::Direct.into()))
    })
    .await
    .unwrap();

    let (ssh_mux, _srv2) = make_mux_pair().await;
    let ssh_ref = Arc::clone(&ssh_mux);
    let _ = open_channel_in(&registry, key_ssh.clone(), true, || async move {
        Ok((ssh_mux, AttachPath::SshForward.into()))
    })
    .await
    .unwrap();

    evict_direct_for_host_in(&registry, &key_direct.host_id);
    evict_direct_for_host_in(&registry, &key_ssh.host_id);

    assert!(!direct_ref.is_live());
    assert!(!registry.lock().unwrap().live.contains_key(&key_direct));
    assert!(ssh_ref.is_live());
    assert!(registry.lock().unwrap().live.contains_key(&key_ssh));
}

#[tokio::test]
async fn evict_dead_slot_requires_exact_slot_id_and_returns_recorded_direct_epoch() {
    let registry = Arc::new(Mutex::new(Registry::new()));
    let key = MuxKey {
        host_id: "host-slot-epoch".into(),
        generation: 1,
    };

    let direct_via = |epoch| DialedVia {
        direct_epoch: Some(epoch),
        ..AttachPath::Direct.into()
    };

    let (mux1, _srv1) = make_mux_pair().await;
    let mux1_ref = Arc::clone(&mux1);
    let OpenChannelOutcome::Stream { slot_id: slot1, .. } =
        open_channel_in(&registry, key.clone(), true, || async move {
            Ok((mux1, direct_via(10)))
        })
        .await
        .unwrap()
    else {
        panic!("expected Stream outcome");
    };

    // Live slot is never evicted.
    assert_eq!(
        evict_dead_slot_in(&registry, &key.host_id, key.generation, slot1),
        None
    );

    // Dead slot1 evicts once and yields its recorded epoch (10).
    mux1_ref.mark_dead();
    assert_eq!(
        evict_dead_slot_in(&registry, &key.host_id, key.generation, slot1),
        Some(Some(10))
    );
    assert_eq!(
        evict_dead_slot_in(&registry, &key.host_id, key.generation, slot1),
        None
    );

    // A replacement mux on a newer epoch gets a distinct slot_id; stale slot1 must not evict it
    // even if slot2 also dies later.
    let (mux2, _srv2) = make_mux_pair().await;
    let mux2_ref = Arc::clone(&mux2);
    let OpenChannelOutcome::Stream { slot_id: slot2, .. } =
        open_channel_in(&registry, key.clone(), true, || async move {
            Ok((mux2, direct_via(20)))
        })
        .await
        .unwrap()
    else {
        panic!("expected Stream outcome for replacement mux");
    };
    assert_ne!(slot1, slot2);

    mux2_ref.mark_dead();
    assert_eq!(
        evict_dead_slot_in(&registry, &key.host_id, key.generation, slot1),
        None,
        "stale slot_id must never evict a newer mux slot"
    );
    assert_eq!(
        evict_dead_slot_in(&registry, &key.host_id, key.generation, slot2),
        Some(Some(20))
    );
}

#[tokio::test]
async fn detached_dial_survives_leader_timeout_and_delivers_mux_to_waiter() {
    let registry = Arc::new(Mutex::new(Registry::new()));
    let dials = Arc::new(AtomicUsize::new(0));
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let key = MuxKey {
        host_id: "host-detached-dial".into(),
        generation: 1,
    };

    // Leader starts the shared single-flight dial but times out after 20 ms.
    let leader_result = tokio::time::timeout(
        Duration::from_millis(20),
        open_channel_detached_in(
            RegistryRef::Local(Arc::clone(&registry)),
            key.clone(),
            true,
            None,
            {
                let dials = Arc::clone(&dials);
                let started = Arc::clone(&started);
                let release = Arc::clone(&release);
                move || async move {
                    dials.fetch_add(1, Ordering::SeqCst);
                    started.notify_one();
                    release.notified().await;
                    let (mux, _srv) = make_mux_pair().await;
                    Ok((mux, AttachPath::Relay.into()))
                }
            },
        ),
    )
    .await;
    assert!(
        leader_result.is_err(),
        "leader must time out on its own wait"
    );
    assert_eq!(dials.load(Ordering::SeqCst), 1);

    // Waiter joins the still-running detached dial, which must not have been aborted.
    let waiter = tokio::spawn({
        let registry = Arc::clone(&registry);
        let key = key.clone();
        let dials = Arc::clone(&dials);
        async move {
            open_channel_detached_in(RegistryRef::Local(registry), key, true, None, move || {
                dials.fetch_add(1, Ordering::SeqCst);
                async { unreachable!("waiter must coalesce onto the surviving detached dial") }
            })
            .await
        }
    });
    tokio::time::sleep(Duration::from_millis(15)).await;
    release.notify_one();

    let outcome = tokio::time::timeout(Duration::from_secs(5), waiter)
        .await
        .expect("waiter completes once detached dial settles")
        .unwrap()
        .unwrap();
    assert!(matches!(
        outcome,
        OpenChannelOutcome::Stream {
            path: AttachPath::Relay,
            reused: false,
            ..
        }
    ));
    assert_eq!(dials.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn probe_slot_liveness_targets_only_matching_live_slot() {
    let registry = Arc::new(Mutex::new(Registry::new()));
    let key = MuxKey {
        host_id: "host-probe-slot".into(),
        generation: 1,
    };

    let machine = random_attach_identity();
    let dev_secret = x25519_dalek::StaticSecret::random_from_rng(rand::rngs::OsRng);
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let server_task = tokio::spawn({
        let machine = machine.clone();
        async move {
            let SessionTransport::Attached { mut secure, .. } =
                establish_session(server_io, true, Some(&machine), "m1", "s1", "1", |_| true)
                    .await
                    .unwrap()
            else {
                panic!("expected attached")
            };
            let hello = secure.recv_frame().await.unwrap();
            assert_eq!(hello.as_slice(), RELAY_MUX_HELLO);
            secure
                .send_frame(crate::remote::relay_mux::RELAY_MUX_HELLO_OK)
                .await
                .unwrap();
            std::future::pending::<()>().await;
        }
    });
    let init =
        AttachInitiator::new(&dev_secret.to_bytes(), &machine.public_key, "m1", "s1", "1").unwrap();
    let (client_secure, _) = init.connect(client_io).await.unwrap();
    let silent_mux = RelayMuxClient::handshake(
        client_secure,
        Duration::from_secs(30),
        Duration::from_millis(240),
    )
    .await
    .unwrap();
    let mux_ref = Arc::clone(&silent_mux);

    let OpenChannelOutcome::Stream { slot_id, .. } =
        open_channel_in(&registry, key.clone(), true, || async move {
            Ok((silent_mux, AttachPath::Relay.into()))
        })
        .await
        .unwrap()
    else {
        panic!("expected stream");
    };

    assert!(!probe_slot_liveness_in(
        &registry,
        &key.host_id,
        key.generation,
        slot_id + 1
    ));
    assert!(probe_slot_liveness_in(
        &registry,
        &key.host_id,
        key.generation,
        slot_id
    ));

    tokio::time::timeout(Duration::from_secs(2), async {
        while mux_ref.is_live() {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("matching slot probe must mark silent mux dead within reprobe grace");
    assert!(!probe_slot_liveness_in(
        &registry,
        &key.host_id,
        key.generation,
        slot_id
    ));
    server_task.abort();
}
