use super::cert::{EphemeralCert, PinnedClientCertVerifier, PinnedServerCertVerifier};
use bytes::Bytes;
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use quinn::{
    ClientConfig, Connection, Endpoint, EndpointConfig, ServerConfig, TokioRuntime,
    TransportConfig, VarInt,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::version::TLS13;
use std::sync::Arc;
use std::time::Duration;
use thiserror::Error;

pub const DIRECT_ALPN: &[u8] = b"ferryx-direct-v1";
pub const DIRECT_DATAGRAM_BUFFER_BYTES: usize = 4 * 1024 * 1024;
pub const DIRECT_MAX_CONCURRENT_BIDI_STREAMS: u32 = 256;
/// Per-stream QUIC receive window (8 MiB, 6.4x Quinn default) to saturate high-BDP WAN links
/// without overwhelming small OS UDP receive buffers (`rmem_max`) under burst loss.
pub const DIRECT_STREAM_RECEIVE_WINDOW_BYTES: u32 = 8 * 1024 * 1024;
/// Connection-level QUIC receive window (32 MiB).
pub const DIRECT_CONNECTION_RECEIVE_WINDOW_BYTES: u32 = 32 * 1024 * 1024;
/// Connection-level QUIC send window (16 MiB).
pub const DIRECT_SEND_WINDOW_BYTES: u64 = 16 * 1024 * 1024;

/// How often [`spawn_liveness_watch`] sends its probe.
const LIVENESS_PROBE_INTERVAL: Duration = Duration::from_millis(500);
/// A connection whose peer acknowledged nothing for this long (or four RTTs, if longer) after a
/// probe was sent is closed as lost. The QUIC idle timeout alone takes 20 s, and longer still
/// when only one direction is dropped, because the packets that still arrive keep resetting it.
pub const LIVENESS_DEADLINE: Duration = Duration::from_secs(2);
const MIN_LIVENESS_DEADLINE_MS: u64 = 1_000;
const MAX_LIVENESS_DEADLINE_MS: u64 = 15_000;

fn parse_liveness_deadline_env(raw: Option<&str>) -> Duration {
    raw.and_then(|value| value.trim().parse::<u64>().ok())
        .map(|ms| {
            Duration::from_millis(ms.clamp(MIN_LIVENESS_DEADLINE_MS, MAX_LIVENESS_DEADLINE_MS))
        })
        .unwrap_or(LIVENESS_DEADLINE)
}

/// Effective direct liveness deadline, defaulting to [`LIVENESS_DEADLINE`] (`2 s`) and optionally
/// tunable via `FERRYX_DIRECT_LIVENESS_DEADLINE_MS` (clamped to `1_000..=15_000` ms) for lossy
/// WAN / Wi-Fi links.
pub fn effective_liveness_deadline() -> Duration {
    parse_liveness_deadline_env(
        std::env::var("FERRYX_DIRECT_LIVENESS_DEADLINE_MS")
            .ok()
            .as_deref(),
    )
}
/// How often the watch reads the connection's ACK count. Detection lands at most this much after
/// the deadline.
const LIVENESS_CHECK_INTERVAL: Duration = Duration::from_millis(250);
/// A gap this long between two wakes of the watch means this process was not running (a stalled
/// runtime, timer coalescing such as App Nap, a suspended machine), not that the peer was silent.
const LIVENESS_STALL: Duration = Duration::from_secs(1);
/// The probe datagram. Its first byte is not `DATAGRAM_WIRE_VERSION`, so every host that
/// accepts datagrams drops it unread (`decode_datagram_frame`); it exists only to be ACKed.
const LIVENESS_PROBE: &[u8] = &[0x00];
/// Application close code of a connection the liveness watch gave up on.
const LIVENESS_CLOSE_CODE: u32 = 0x4c56;

#[derive(Debug, Error)]
pub enum DirectTransportError {
    #[error("I/O error during QUIC operation: {0}")]
    Io(#[from] std::io::Error),
    #[error("TLS configuration error: {0}")]
    Tls(#[from] rustls::Error),
    #[error("QUIC configuration error: {0}")]
    Config(String),
}

pub fn make_transport_config() -> Result<Arc<TransportConfig>, DirectTransportError> {
    let mut transport = TransportConfig::default();
    transport.keep_alive_interval(Some(Duration::from_secs(15)));
    let idle_timeout = Duration::from_secs(20)
        .try_into()
        .map_err(|e| DirectTransportError::Config(format!("{e}")))?;
    transport.max_idle_timeout(Some(idle_timeout));
    transport.max_concurrent_bidi_streams(VarInt::from_u32(DIRECT_MAX_CONCURRENT_BIDI_STREAMS));
    transport.max_concurrent_uni_streams(VarInt::from_u32(0));
    transport.stream_receive_window(VarInt::from_u32(DIRECT_STREAM_RECEIVE_WINDOW_BYTES));
    transport.receive_window(VarInt::from_u32(DIRECT_CONNECTION_RECEIVE_WINDOW_BYTES));
    transport.send_window(DIRECT_SEND_WINDOW_BYTES);
    // Remote-desktop media rides unreliable datagrams. The ALPN stays `ferryx-direct-v1`:
    // an older peer simply advertises no datagram support and senders fall back to streams.
    transport.datagram_receive_buffer_size(Some(DIRECT_DATAGRAM_BUFFER_BYTES));
    transport.datagram_send_buffer_size(DIRECT_DATAGRAM_BUFFER_BYTES);
    transport.mtu_discovery_config(Some(quinn::MtuDiscoveryConfig::default()));
    Ok(Arc::new(transport))
}

/// The verdict half of [`spawn_liveness_watch`], apart from the connection so it can be tested.
///
/// Silence is counted from the first probe that is still unanswered, never from the last ACK:
/// only probes this watch sent can draw ACKs on an idle connection, so time in which no probe was
/// out (the watch did not run, or the probe could not be sent) says nothing about the peer.
#[derive(Debug)]
struct LivenessClock {
    acks: u64,
    last_wake: tokio::time::Instant,
    last_actual_wake: tokio::time::Instant,
    last_probe: Option<tokio::time::Instant>,
    unanswered_since: Option<tokio::time::Instant>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ObserveOutcome {
    Continue,
    Stalled,
    TimedOut(Duration),
}

impl LivenessClock {
    fn new(acks: u64, now: tokio::time::Instant) -> Self {
        Self {
            acks,
            last_wake: now,
            last_actual_wake: now,
            last_probe: None,
            unanswered_since: None,
        }
    }

    /// Records one wake. `due` is the scheduled tick instant (`check.tick()`) used to keep
    /// regular probe spacing aligned with the check interval; `actual_now` is the real monotonic
    /// wake time (`Instant::now()`). Checking both catches the first wake after an App Nap or
    /// runtime stall under `MissedTickBehavior::Delay`, where `due` is still `last_wake + 250ms`
    /// even though `actual_now` jumped seconds ahead.
    ///
    /// Returns [`ObserveOutcome::TimedOut`] once the oldest unanswered probe has waited at least
    /// `deadline`, or [`ObserveOutcome::Stalled`] when the watch stalled so the caller can
    /// re-align its tick interval to `actual_now`.
    fn observe(
        &mut self,
        due: tokio::time::Instant,
        actual_now: tokio::time::Instant,
        acks: u64,
        deadline: Duration,
    ) -> ObserveOutcome {
        let stalled = actual_now.saturating_duration_since(due) >= LIVENESS_STALL
            || actual_now.saturating_duration_since(self.last_actual_wake) >= LIVENESS_STALL
            || due.saturating_duration_since(self.last_wake) >= LIVENESS_STALL;
        let effective_now = if stalled { actual_now } else { due };
        self.last_wake = effective_now;
        self.last_actual_wake = actual_now;
        if acks != self.acks {
            self.acks = acks;
            self.unanswered_since = None;
            return if stalled {
                ObserveOutcome::Stalled
            } else {
                ObserveOutcome::Continue
            };
        }
        if stalled {
            // The ACKs may be sitting unread behind the stall; re-anchor to `actual_now` and ask
            // again before judging.
            self.unanswered_since = None;
            self.last_probe = None;
            return ObserveOutcome::Stalled;
        }
        let Some(since) = self.unanswered_since else {
            return ObserveOutcome::Continue;
        };
        let waited = effective_now.saturating_duration_since(since);
        if waited >= deadline {
            ObserveOutcome::TimedOut(waited)
        } else {
            ObserveOutcome::Continue
        }
    }

    fn effective_now(&self) -> tokio::time::Instant {
        self.last_wake
    }

    fn probe_due(&self, now: tokio::time::Instant) -> bool {
        self.last_probe
            .is_none_or(|at| now.saturating_duration_since(at) >= LIVENESS_PROBE_INTERVAL)
    }

    fn probe_sent(&mut self, now: tokio::time::Instant) {
        self.last_probe = Some(now);
        self.unanswered_since.get_or_insert(now);
    }
}

/// Watches a direct connection from the client side and closes it once the peer stops
/// acknowledging, so whoever awaits `closed()` falls back to the relay within
/// [`LIVENESS_DEADLINE`] of the first unanswered probe.
///
/// A probe datagram every [`LIVENESS_PROBE_INTERVAL`] guarantees an ACK-eliciting packet even
/// while the client only receives: the QUIC keep-alive restarts on every received packet, so on
/// its own it never fires during a download. A peer ACKs only after it received an ACK-eliciting
/// packet, so a growing ACK count proves the path works both ways; received packets alone do not.
/// A peer that never offered datagrams (hosts before 2026-11-26) cannot take the probe and keeps
/// the idle timeout alone. Abort the returned task to stop watching.
pub fn spawn_liveness_watch(connection: Connection) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        if connection.max_datagram_size().is_none() {
            return;
        }
        let closed = connection.closed();
        tokio::pin!(closed);
        let mut check = tokio::time::interval(LIVENESS_CHECK_INTERVAL);
        check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut clock = LivenessClock::new(
            connection.stats().frame_rx.acks,
            tokio::time::Instant::now(),
        );
        let base_deadline = effective_liveness_deadline();
        loop {
            // The tick's own instant is when it was due, not when this task ran. Probe spacing and
            // the deadline are whole multiples of the check interval, so timing them on the wake
            // instead let a few microseconds of scheduling delay miss a due probe or verdict by a
            // full interval: detection ran 2.25 s after a probe that went out 0.75 s after the
            // loss instead of 2.0 s after one at 0.5 s, past the relay fallback's 3 s budget.
            // We also pass `Instant::now()` so a multi-second App Nap / runtime stall is caught on
            // the very first delayed tick instead of falsely closing at `silent_ms = 2000`.
            let due = tokio::select! {
                _ = &mut closed => return,
                due = check.tick() => due,
            };
            let actual_now = tokio::time::Instant::now();
            let deadline = base_deadline.max(connection.rtt() * 4);
            match clock.observe(due, actual_now, connection.stats().frame_rx.acks, deadline) {
                ObserveOutcome::Continue => {}
                ObserveOutcome::Stalled => {
                    // Re-align future ticks to `actual_now` so post-stall normal ticks do not
                    // trail `actual_now` by scheduling jitter and miss the 500ms/2.0s marks.
                    check.reset_at(actual_now + LIVENESS_CHECK_INTERVAL);
                }
                ObserveOutcome::TimedOut(silent) => {
                    tracing::info!(
                        silent_ms = silent.as_millis() as u64,
                        "direct path stopped acknowledging; closing it"
                    );
                    connection.close(VarInt::from_u32(LIVENESS_CLOSE_CODE), b"liveness lost");
                    return;
                }
            }
            let probe_now = clock.effective_now();
            if clock.probe_due(probe_now) {
                match connection.send_datagram(Bytes::from_static(LIVENESS_PROBE)) {
                    Ok(()) => clock.probe_sent(probe_now),
                    Err(error) => tracing::debug!(%error, "direct liveness probe not sent"),
                }
            }
        }
    })
}

pub fn make_client_config(
    local_cert: &EphemeralCert,
    expected_peer_cert_der: &[u8],
) -> Result<ClientConfig, DirectTransportError> {
    let verifier = Arc::new(PinnedServerCertVerifier::new(
        expected_peer_cert_der.to_vec(),
    ));
    let cert_chain = vec![CertificateDer::from(local_cert.cert_der.clone())];
    let key = PrivateKeyDer::Pkcs8(local_cert.key_der.clone().into());

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut rustls_client_config = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&TLS13])
        .map_err(DirectTransportError::Tls)?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_auth_cert(cert_chain, key)?;

    rustls_client_config.alpn_protocols = vec![DIRECT_ALPN.to_vec()];

    let quic_client_config = QuicClientConfig::try_from(Arc::new(rustls_client_config))
        .map_err(|e| DirectTransportError::Config(format!("{e:?}")))?;

    let mut client_config = ClientConfig::new(Arc::new(quic_client_config));
    client_config.transport_config(make_transport_config()?);
    Ok(client_config)
}

pub fn make_server_config(
    local_cert: &EphemeralCert,
    expected_peer_cert_der: &[u8],
) -> Result<ServerConfig, DirectTransportError> {
    let verifier = PinnedClientCertVerifier::new(expected_peer_cert_der.to_vec());
    let cert_chain = vec![CertificateDer::from(local_cert.cert_der.clone())];
    let key = PrivateKeyDer::Pkcs8(local_cert.key_der.clone().into());

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut rustls_server_config = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&TLS13])
        .map_err(DirectTransportError::Tls)?
        .with_client_cert_verifier(verifier)
        .with_single_cert(cert_chain, key)?;

    rustls_server_config.alpn_protocols = vec![DIRECT_ALPN.to_vec()];

    let quic_server_config = QuicServerConfig::try_from(Arc::new(rustls_server_config))
        .map_err(|e| DirectTransportError::Config(format!("{e:?}")))?;

    let mut server_config = ServerConfig::with_crypto(Arc::new(quic_server_config));
    server_config.transport_config(make_transport_config()?);
    Ok(server_config)
}

pub fn create_quic_endpoint(
    std_socket: std::net::UdpSocket,
    local_cert: &EphemeralCert,
    expected_peer_cert_der: &[u8],
    is_server: bool,
) -> Result<Endpoint, DirectTransportError> {
    std_socket.set_nonblocking(true)?;
    ferryx_remote_core::tcp_keepalive::configure_udp_socket_buffers(&std_socket);

    let server_config = if is_server {
        Some(make_server_config(local_cert, expected_peer_cert_der)?)
    } else {
        None
    };

    let runtime = Arc::new(TokioRuntime);
    let mut endpoint = Endpoint::new(
        EndpointConfig::default(),
        server_config,
        std_socket,
        runtime,
    )?;

    let client_config = make_client_config(local_cert, expected_peer_cert_der)?;
    endpoint.set_default_client_config(client_config);

    Ok(endpoint)
}

#[cfg(test)]
mod liveness_tests {
    use super::*;

    const TICK: Duration = LIVENESS_CHECK_INTERVAL;

    /// Steps one regular wake: observe, then probe when due, as the watch does.
    fn wake(clock: &mut LivenessClock, now: tokio::time::Instant, acks: u64) -> Option<Duration> {
        wake_with(clock, now, now, acks)
    }

    fn wake_with(
        clock: &mut LivenessClock,
        due: tokio::time::Instant,
        actual_now: tokio::time::Instant,
        acks: u64,
    ) -> Option<Duration> {
        let outcome = clock.observe(due, actual_now, acks, LIVENESS_DEADLINE);
        let verdict = match outcome {
            ObserveOutcome::TimedOut(silent) => Some(silent),
            ObserveOutcome::Continue | ObserveOutcome::Stalled => None,
        };
        let probe_now = clock.effective_now();
        if verdict.is_none() && clock.probe_due(probe_now) {
            clock.probe_sent(probe_now);
        }
        verdict
    }

    #[test]
    fn answered_probes_keep_the_connection_forever() {
        let start = tokio::time::Instant::now();
        let mut clock = LivenessClock::new(0, start);
        let mut acks = 0;
        for step in 1..=2_000u32 {
            let now = start + TICK * step;
            // Every probe is answered before the next wake.
            assert_eq!(wake(&mut clock, now, acks), None, "step {step}");
            if clock.last_probe == Some(now) {
                acks += 1;
            }
        }
    }

    #[test]
    fn unanswered_probes_close_within_the_deadline() {
        let start = tokio::time::Instant::now();
        let mut clock = LivenessClock::new(7, start);
        let mut lost_at = None;
        for step in 1..=40u32 {
            let now = start + TICK * step;
            if let Some(silent) = wake(&mut clock, now, 7) {
                lost_at = Some((now, silent));
                break;
            }
        }
        let (at, silent) = lost_at.expect("a silent peer is detected");
        let first_probe = start + TICK;
        assert!(silent >= LIVENESS_DEADLINE);
        assert!(
            at.duration_since(first_probe) <= LIVENESS_DEADLINE + TICK,
            "closed {:?} after the first unanswered probe",
            at.duration_since(first_probe)
        );
    }

    /// The watch not running is not the peer going quiet: before the fix a wake after a long
    /// stall compared against the last ACK and closed a healthy connection on the spot.
    #[test]
    fn a_stalled_watch_reprobes_instead_of_closing() {
        let start = tokio::time::Instant::now();
        let mut clock = LivenessClock::new(0, start);
        assert_eq!(wake(&mut clock, start + TICK, 0), None);
        // The probe is answered, then the process sleeps for ten seconds with a probe out.
        assert_eq!(wake(&mut clock, start + TICK * 2, 1), None);
        assert_eq!(wake(&mut clock, start + TICK * 3, 1), None);
        let woke = start + TICK * 3 + Duration::from_secs(10);
        assert_eq!(
            wake(&mut clock, woke, 1),
            None,
            "no verdict on the stalled wake"
        );
        assert_eq!(
            clock.last_probe,
            Some(woke),
            "a fresh probe goes out at once"
        );
        // The fresh probe is answered: the connection lives on.
        assert_eq!(wake(&mut clock, woke + TICK, 2), None);
    }

    /// A probe that could not be sent starts no clock.
    #[test]
    fn time_without_a_probe_out_is_not_silence() {
        let start = tokio::time::Instant::now();
        let mut clock = LivenessClock::new(0, start);
        for step in 1..=40u32 {
            let now = start + TICK * step;
            assert_eq!(
                clock.observe(now, now, 0, LIVENESS_DEADLINE),
                ObserveOutcome::Continue
            );
        }
    }

    /// Regression for `MissedTickBehavior::Delay`: when App Nap or runtime scheduling stalls the
    /// process right before a probe hits `LIVENESS_DEADLINE`, the first delayed tick returns the
    /// old scheduled `due` (`last_wake + 250ms`) while `actual_now` has jumped seconds ahead.
    /// Checking `actual_now` catches the stall on that first wake and reprobes instead of closing
    /// a healthy connection with `silent_ms = 2000`.
    #[test]
    fn first_wake_after_delay_stall_reprobes_instead_of_closing_at_deadline() {
        let start = tokio::time::Instant::now();
        let mut clock = LivenessClock::new(0, start);
        // Tick 1 sends the first probe at `start + 250ms`. Steps 2..=8 advance to 1.75s elapsed.
        for step in 1..=8u32 {
            let now = start + TICK * step;
            assert_eq!(wake(&mut clock, now, 0), None, "step {step}");
        }
        // Now the process stalls for 10s. The first delayed tick fires with `due = start + 2.25s`
        // (exactly `LIVENESS_DEADLINE` after the first probe!) while `actual_now` is 10s later.
        let due = start + TICK * 9;
        let actual_now = start + TICK * 8 + Duration::from_secs(10);
        assert_eq!(
            clock.observe(due, actual_now, 0, LIVENESS_DEADLINE),
            ObserveOutcome::Stalled,
            "stalled first wake must report Stalled so caller re-aligns interval to actual_now"
        );
        let probe_now = clock.effective_now();
        assert!(clock.probe_due(probe_now));
        clock.probe_sent(probe_now);
        assert_eq!(
            clock.last_probe,
            Some(actual_now),
            "reprobe must be anchored at actual_now, not the stale due tick"
        );
        // Peer answers the reprobe on the next tick: connection stays alive.
        assert_eq!(wake(&mut clock, actual_now + TICK, 1), None);
    }

    #[test]
    fn liveness_deadline_env_defaults_and_clamps_bounds() {
        assert_eq!(parse_liveness_deadline_env(None), LIVENESS_DEADLINE);
        assert_eq!(
            parse_liveness_deadline_env(Some("not-a-number")),
            LIVENESS_DEADLINE
        );
        assert_eq!(
            parse_liveness_deadline_env(Some("200")),
            Duration::from_millis(MIN_LIVENESS_DEADLINE_MS)
        );
        assert_eq!(
            parse_liveness_deadline_env(Some("5000")),
            Duration::from_millis(5_000)
        );
        assert_eq!(
            parse_liveness_deadline_env(Some("999999")),
            Duration::from_millis(MAX_LIVENESS_DEADLINE_MS)
        );
    }

    #[test]
    fn transport_config_sets_high_bdp_windows_and_udp_buffers_succeed() {
        assert_eq!(DIRECT_STREAM_RECEIVE_WINDOW_BYTES, 8 * 1024 * 1024);
        assert_eq!(DIRECT_CONNECTION_RECEIVE_WINDOW_BYTES, 32 * 1024 * 1024);
        assert_eq!(DIRECT_SEND_WINDOW_BYTES, 16 * 1024 * 1024);
        let config = make_transport_config().expect("transport config builds cleanly");
        assert!(Arc::strong_count(&config) == 1);

        let udp = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind loopback udp");
        let (rcv, snd) = ferryx_remote_core::tcp_keepalive::configure_udp_socket_buffers(&udp);
        assert!(rcv.is_none_or(|n| n >= 512 * 1024));
        assert!(snd.is_none_or(|n| n >= 512 * 1024));
    }

    #[tokio::test]
    #[ignore = "10WH benchmark"]
    async fn bench_direct_quic_throughput_10wh() {
        let server_cert = super::super::cert::generate_ephemeral_cert().expect("server cert");
        let client_cert = super::super::cert::generate_ephemeral_cert().expect("client cert");

        let server_sock = std::net::UdpSocket::bind("127.0.0.1:0").expect("server udp");
        let server_addr = server_sock.local_addr().expect("server addr");
        let client_sock = std::net::UdpSocket::bind("127.0.0.1:0").expect("client udp");

        let server_ep =
            create_quic_endpoint(server_sock, &server_cert, &client_cert.cert_der, true)
                .expect("server ep");
        let client_ep =
            create_quic_endpoint(client_sock, &client_cert, &server_cert.cert_der, false)
                .expect("client ep");

        const TOTAL_BYTES: usize = 32 * 1024 * 1024;
        const CHUNK_BYTES: usize = 64 * 1024;
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();

        let server_task = tokio::spawn(async move {
            let incoming = server_ep.accept().await.expect("incoming");
            let conn = incoming.await.expect("server conn");
            let (mut send, mut recv) = conn.accept_bi().await.expect("accept_bi");
            let mut buf = vec![0u8; CHUNK_BYTES];
            let mut total = 0usize;
            while let Some(n) = recv.read(&mut buf).await.expect("read") {
                total += n;
            }
            send.write_all(&total.to_be_bytes())
                .await
                .expect("ack write");
            let _ = send.finish();
            let _ = done_rx.await;
            drop(conn);
            drop(server_ep);
            total
        });

        let client_conn = client_ep
            .connect(server_addr, "ferryx-direct")
            .expect("connect")
            .await
            .expect("client conn");

        let start = std::time::Instant::now();
        let (mut send, mut recv) = client_conn.open_bi().await.expect("open_bi");
        let payload = vec![0x5au8; CHUNK_BYTES];
        let mut sent = 0usize;
        while sent < TOTAL_BYTES {
            let n = (TOTAL_BYTES - sent).min(CHUNK_BYTES);
            send.write_all(&payload[..n]).await.expect("write");
            sent += n;
        }
        let _ = send.finish();
        let mut ack = [0u8; 8];
        recv.read_exact(&mut ack).await.expect("ack read");
        let elapsed = start.elapsed();
        let _ = done_tx.send(());

        let received = server_task.await.expect("server task");
        assert_eq!(received, TOTAL_BYTES);
        assert_eq!(usize::from_be_bytes(ack), TOTAL_BYTES);
        let mib_s = (TOTAL_BYTES as f64 / (1024.0 * 1024.0)) / elapsed.as_secs_f64().max(1e-9);
        println!(
            "10WH_BENCH ferryx_paired_host::direct_quic_throughput total_mib={} elapsed_ms={:.2} throughput_mib_s={:.1}",
            TOTAL_BYTES / (1024 * 1024),
            elapsed.as_secs_f64() * 1_000.0,
            mib_s
        );
    }
}
