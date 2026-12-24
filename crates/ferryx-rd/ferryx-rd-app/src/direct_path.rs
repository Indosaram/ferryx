//! Client half of the direct media path upgrade (see `ferryx_rd_proto::direct_path`).
//!
//! A session whose datagrams start on a loopback tunnel (an SSH `rd-bridge`, a relay or a direct
//! QUIC pump) opens a second UDP socket and offers its local addresses over the authenticated
//! control stream. Once the host answers with its own addresses, a short-lived prober sends
//! authenticated `Ping` probes to each of them and drains the host's punch datagrams. When the
//! host reports the path it moved media to, the session's datagram transport is swapped for the
//! direct socket; the tunnel transport is kept, and if nothing authenticated arrives on the
//! direct path within [`VERIFY_WINDOW`] the session swaps back and tells the host to return.
//! No step needs user input or trust beyond the session keys the tunnel already negotiated.

use super::*;
use ferryx_rd_proto::{DirectPathCandidates, DirectPathProbe, DirectPathSwitch};

/// Probe rounds and their spacing: about two seconds of attempts.
const PROBE_ROUNDS: usize = 20;
const PROBE_INTERVAL: Duration = Duration::from_millis(100);
/// How long the client waits for its public address before offering without it.
const STUN_WAIT: Duration = Duration::from_millis(700);
/// How long the direct path has to deliver an authenticated datagram after the switch.
pub(super) const VERIFY_WINDOW: Duration = Duration::from_secs(2);

/// Disable with `FERRYX_RD_DIRECT_PATH=0` (for example to measure the tunnel).
fn enabled() -> bool {
    std::env::var("FERRYX_RD_DIRECT_PATH").map_or(true, |value| value != "0")
}

#[derive(Default)]
pub(super) struct DirectPathClient {
    token: u64,
    /// The direct socket until the switch hands it to the datagram transport.
    socket: Option<UdpSocket>,
    host_candidates: Vec<SocketAddr>,
    prober_stop: Option<Arc<AtomicBool>>,
    /// The tunnel transport media left, for a return.
    tunnel: Option<Arc<UdpTransport>>,
    switched_at: Option<std::time::Instant>,
    authenticated_at_switch: u64,
}

impl DirectPathClient {
    fn stop_prober(&mut self) {
        if let Some(stop) = self.prober_stop.take() {
            stop.store(true, Ordering::SeqCst);
        }
    }

    /// Ends the attempt, returning the tunnel transport it held so the caller can cancel it.
    pub(super) fn reset(&mut self) -> Option<Arc<UdpTransport>> {
        self.stop_prober();
        let tunnel = self.tunnel.take();
        *self = Self::default();
        tunnel
    }
}

impl ClientSession {
    /// Starts an upgrade when this session's datagrams ride a loopback tunnel and both peers
    /// implement it. Failures only leave the session on the tunnel.
    pub(super) fn offer_direct_path(&self, udp_address: SocketAddr) {
        if !enabled() || !udp_address.ip().is_loopback() {
            return;
        }
        if !self.negotiated(Capabilities::DIRECT_PATH).unwrap_or(false) {
            return;
        }
        // Learning the public address waits on DNS and a STUN round trip; the session is
        // already streaming over the tunnel meanwhile.
        let session = self.clone();
        let spawned = thread::Builder::new()
            .name("ferryx-rd-direct-offer".into())
            .spawn(move || {
                if let Err(error) = session.try_offer_direct_path() {
                    tracing::debug!(%error, "direct media path offer failed; staying on the tunnel");
                }
            });
        if let Err(error) = spawned {
            tracing::debug!(%error, "direct media path offer thread failed to start");
        }
    }

    fn try_offer_direct_path(&self) -> Result<(), SessionError> {
        let socket = UdpSocket::bind("0.0.0.0:0")?;
        let port = socket.local_addr()?.port();
        let local: Vec<SocketAddr> = if ferryx_rd_net::direct_path::reflexive_only() {
            Vec::new()
        } else {
            ferryx_rd_net::direct_path::local_ipv4_candidates()
                .into_iter()
                .map(|ip| SocketAddr::new(std::net::IpAddr::V4(ip), port))
                .collect()
        };
        // The public address this socket's NAT maps it to, for a host on another network. The
        // query uses the socket that will carry media, so the mapping it reports is the one the
        // host's punches and the probes use.
        let servers = ferryx_rd_net::direct_path::resolve_stun_servers(
            &ferryx_rd_net::direct_path::stun_server_names(),
        );
        let reflexive = ferryx_rd_net::direct_path::query_reflexive(&socket, &servers, STUN_WAIT);
        let candidates = ferryx_rd_net::direct_path::with_reflexive(local, reflexive);
        if candidates.is_empty() || self.cancelled.load(Ordering::SeqCst) {
            return Ok(());
        }
        let _ = rustix::net::sockopt::set_socket_recv_buffer_size(&socket, 4 * 1024 * 1024);
        let _ = rustix::net::sockopt::set_socket_send_buffer_size(&socket, 4 * 1024 * 1024);
        if let Err(error) = ferryx_rd_net::udp_gcm::configure_media_qos(&socket, 34) {
            tracing::debug!(%error, "direct path DSCP AF41 request failed");
        }
        let token = OsRng.next_u64();
        let previous = {
            let mut direct = self
                .direct_path
                .lock()
                .map_err(|_| SessionError::Poisoned)?;
            let previous = direct.reset();
            direct.token = token;
            direct.socket = Some(socket);
            previous
        };
        if let Some(previous) = previous {
            previous.cancel.send_replace(true);
        }
        tracing::info!(
            candidates = candidates.len(),
            reflexive = ?reflexive,
            "offering a direct media path"
        );
        self.send_control(ControlMessage::DirectPathOffer(DirectPathCandidates {
            token,
            candidates,
        }))
    }

    /// The host's addresses: probe each from the direct socket until the host picks one.
    pub(super) fn on_direct_path_candidates(
        &self,
        answer: DirectPathCandidates,
    ) -> Result<(), SessionError> {
        let mut direct = self
            .direct_path
            .lock()
            .map_err(|_| SessionError::Poisoned)?;
        if direct.token != answer.token || direct.socket.is_none() || direct.switched_at.is_some() {
            return Ok(());
        }
        if answer.candidates.is_empty() {
            tracing::info!("host offers no direct media path; staying on the tunnel");
            direct.reset();
            return Ok(());
        }
        let probes = {
            let mut cipher = self.udp_send.lock().map_err(|_| SessionError::Poisoned)?;
            let cipher = cipher.as_mut().ok_or(SessionError::NotReady)?;
            let mut probes = Vec::with_capacity(PROBE_ROUNDS * answer.candidates.len());
            for _ in 0..PROBE_ROUNDS {
                for (index, address) in answer.candidates.iter().enumerate() {
                    let payload = DirectPathProbe {
                        token: answer.token,
                        candidate_index: index as u8,
                    }
                    .encode()?;
                    let header =
                        PacketHeader::new(PacketType::Ping, 0, current_unix_ms() as u32, 0);
                    probes.push((*address, cipher.seal_datagram(&header, &payload)?));
                }
            }
            probes
        };
        let socket = direct.socket.as_ref().expect("checked above").try_clone()?;
        socket.set_read_timeout(Some(PROBE_INTERVAL))?;
        let stop = Arc::new(AtomicBool::new(false));
        direct.stop_prober();
        direct.prober_stop = Some(Arc::clone(&stop));
        direct.host_candidates = answer.candidates.clone();
        let per_round = answer.candidates.len();
        drop(direct);
        thread::Builder::new()
            .name("ferryx-rd-direct-probe".into())
            .spawn(move || {
                let mut buffer = [0_u8; 2048];
                for round in probes.chunks(per_round) {
                    if stop.load(Ordering::SeqCst) {
                        return;
                    }
                    for (address, datagram) in round {
                        let _ = socket.send_to(datagram, address);
                    }
                    // Drains the host's punch datagrams; media only follows the host's switch
                    // report, which also stops this thread before the socket is handed over.
                    let until = std::time::Instant::now() + PROBE_INTERVAL;
                    while std::time::Instant::now() < until && !stop.load(Ordering::SeqCst) {
                        let _ = socket.recv_from(&mut buffer);
                    }
                }
            })?;
        Ok(())
    }

    /// The host moved media to the direct socket: make it the session's datagram transport.
    pub(super) fn on_direct_path_switch(
        &self,
        switch: DirectPathSwitch,
    ) -> Result<(), SessionError> {
        if !switch.direct {
            return Ok(());
        }
        let mut direct = self
            .direct_path
            .lock()
            .map_err(|_| SessionError::Poisoned)?;
        if direct.token != switch.token || direct.switched_at.is_some() {
            return Ok(());
        }
        let Some(host) = direct
            .host_candidates
            .get(usize::from(switch.candidate_index))
            .copied()
        else {
            return Ok(());
        };
        let Some(socket) = direct.socket.take() else {
            return Ok(());
        };
        direct.stop_prober();
        socket.connect(host)?;
        let mut udp = self.udp.lock().map_err(|_| SessionError::Poisoned)?;
        let Some(tunnel) = udp.as_ref().cloned() else {
            return Ok(());
        };
        let timeout = *tunnel.timeout.lock().map_err(|_| SessionError::Poisoned)?;
        socket.set_read_timeout(timeout)?;
        let transport = Arc::new(UdpTransport::new(socket)?);
        *udp = Some(transport);
        drop(udp);
        direct.tunnel = Some(tunnel);
        direct.switched_at = Some(std::time::Instant::now());
        direct.authenticated_at_switch = self.udp_authenticated.load(Ordering::Relaxed);
        self.direct_path_verifying.store(true, Ordering::Release);
        drop(direct);
        tracing::info!(%host, "media moved to a direct UDP path");
        // Guarantees authenticated traffic on the new path and repairs a frame split across it.
        self.send_control(ControlMessage::RequestKeyFrame)
    }

    /// Settles a switched path: verified once an authenticated datagram arrived on it, returned
    /// to the tunnel when none did within [`VERIFY_WINDOW`].
    pub(super) fn check_direct_path(&self, now: std::time::Instant) -> Result<(), SessionError> {
        if !self.direct_path_verifying.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut direct = self
            .direct_path
            .lock()
            .map_err(|_| SessionError::Poisoned)?;
        let Some(switched_at) = direct.switched_at else {
            self.direct_path_verifying.store(false, Ordering::Release);
            return Ok(());
        };
        if self.udp_authenticated.load(Ordering::Relaxed) > direct.authenticated_at_switch {
            self.direct_path_verifying.store(false, Ordering::Release);
            tracing::info!("direct UDP path verified");
            return Ok(());
        }
        if now.duration_since(switched_at) < VERIFY_WINDOW {
            return Ok(());
        }
        self.direct_path_verifying.store(false, Ordering::Release);
        let token = direct.token;
        let Some(tunnel) = direct.tunnel.take() else {
            return Ok(());
        };
        direct.reset();
        drop(direct);
        if let Some(abandoned) = self
            .udp
            .lock()
            .map_err(|_| SessionError::Poisoned)?
            .replace(tunnel)
        {
            abandoned.cancel.send_replace(true);
        }
        tracing::warn!("no authenticated datagram on the direct UDP path; back on the tunnel");
        self.send_control(ControlMessage::DirectPathSwitch(DirectPathSwitch {
            token,
            direct: false,
            candidate_index: 0,
        }))?;
        self.send_control(ControlMessage::RequestKeyFrame)
    }

    /// Whether the session's media currently uses a direct path (diagnostics).
    pub fn direct_path_active(&self) -> bool {
        self.direct_path
            .lock()
            .map(|direct| direct.tunnel.is_some())
            .unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(dir: &tempfile::TempDir) -> ClientSession {
        let mut config = SessionConfig::direct("127.0.0.1", "direct path unit");
        config.pairing_store_path = Some(dir.path().join("pairings.json"));
        ClientSession::new(config).unwrap()
    }

    /// Installs a tunnel transport and a pending attempt whose host candidate is `host`.
    fn armed(session: &ClientSession, host: SocketAddr) -> Arc<UdpTransport> {
        let tunnel_socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        tunnel_socket.connect(host).unwrap();
        tunnel_socket
            .set_read_timeout(Some(Duration::from_millis(4)))
            .unwrap();
        let tunnel = Arc::new(UdpTransport::new(tunnel_socket).unwrap());
        *session.udp.lock().unwrap() = Some(Arc::clone(&tunnel));
        let mut direct = session.direct_path.lock().unwrap();
        direct.token = 5;
        direct.socket = Some(UdpSocket::bind("127.0.0.1:0").unwrap());
        direct.host_candidates = vec![host];
        tunnel
    }

    fn current(session: &ClientSession) -> Arc<UdpTransport> {
        session.udp.lock().unwrap().as_ref().cloned().unwrap()
    }

    fn switch(token: u64) -> DirectPathSwitch {
        DirectPathSwitch {
            token,
            direct: true,
            candidate_index: 0,
        }
    }

    #[test]
    fn silent_direct_path_returns_to_the_tunnel_after_the_window() {
        let dir = tempfile::tempdir().unwrap();
        let session = session(&dir);
        let host = UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let tunnel = armed(&session, host);
        // A stale token never switches.
        let _ = session.on_direct_path_switch(switch(4));
        assert!(Arc::ptr_eq(&current(&session), &tunnel));
        // The keyframe request fails without a control stream; the swap has happened by then.
        let _ = session.on_direct_path_switch(switch(5));
        assert!(session.direct_path_active());
        let direct = current(&session);
        assert!(!Arc::ptr_eq(&direct, &tunnel));
        assert_eq!(direct.socket.peer_addr().unwrap(), host);
        assert_eq!(
            *direct.timeout.lock().unwrap(),
            Some(Duration::from_millis(4))
        );

        let switched = std::time::Instant::now();
        let _ = session.check_direct_path(switched + Duration::from_secs(1));
        assert!(session.direct_path_active(), "inside the window");
        let _ = session.check_direct_path(switched + VERIFY_WINDOW + Duration::from_millis(10));
        assert!(!session.direct_path_active());
        assert!(
            Arc::ptr_eq(&current(&session), &tunnel),
            "back on the tunnel"
        );
        assert!(
            *direct.cancel.borrow(),
            "the abandoned direct transport is cancelled"
        );
    }

    #[test]
    fn an_authenticated_datagram_verifies_the_direct_path() {
        let dir = tempfile::tempdir().unwrap();
        let session = session(&dir);
        let host = UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        armed(&session, host);
        let _ = session.on_direct_path_switch(switch(5));
        session.udp_authenticated.fetch_add(1, Ordering::Relaxed);
        let late = std::time::Instant::now() + VERIFY_WINDOW * 3;
        session.check_direct_path(late).unwrap();
        assert!(session.direct_path_active());
        assert!(!session.direct_path_verifying.load(Ordering::Acquire));
        // Ending the session releases the held tunnel.
        session.end_direct_path().unwrap();
        assert!(!session.direct_path_active());
    }

    #[test]
    fn mic_frame_seq_stays_contiguous_across_direct_path_switches() {
        let dir = tempfile::tempdir().unwrap();
        let session = session(&dir);
        let key = [0x21; 32];
        let salt = [0x42; 16];
        *session.udp_send.lock().unwrap() =
            Some(DatagramCipher::derive(&key, &salt, Direction::ClientToHost).unwrap());
        session.mic_lane.store(true, Ordering::Release);
        let receiver = |socket: &UdpSocket| {
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
        };
        let tunnel_host = UdpSocket::bind("127.0.0.1:0").unwrap();
        let direct_host = UdpSocket::bind("127.0.0.1:0").unwrap();
        receiver(&tunnel_host);
        receiver(&direct_host);
        let tunnel_socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        tunnel_socket
            .connect(tunnel_host.local_addr().unwrap())
            .unwrap();
        *session.udp.lock().unwrap() = Some(Arc::new(UdpTransport::new(tunnel_socket).unwrap()));
        {
            let mut direct = session.direct_path.lock().unwrap();
            direct.token = 5;
            direct.socket = Some(UdpSocket::bind("127.0.0.1:0").unwrap());
            direct.host_candidates = vec![direct_host.local_addr().unwrap()];
        }

        let mut opener = DatagramCipher::derive(&key, &salt, Direction::ClientToHost).unwrap();
        let mut next_seq = 0u32;
        let mut send_and_collect = |host: &UdpSocket, count: u32| -> Vec<u32> {
            let mut seen = Vec::new();
            for _ in 0..count {
                let frame = ferryx_rd_proto::MicFrame {
                    frame_seq: next_seq,
                    flags: 0,
                    capture_us: u64::from(next_seq) * 10_000,
                    opus: vec![0xf8, 0x01],
                };
                next_seq += 1;
                session.send_mic_frame(&frame).unwrap();
                let mut buffer = [0u8; 512];
                let (len, _) = host.recv_from(&mut buffer).unwrap();
                let (header, payload) = opener.open_datagram(&buffer[..len]).unwrap();
                assert_eq!(header.packet_type, PacketType::MicFrame);
                seen.push(
                    ferryx_rd_proto::MicFrame::decode(&payload)
                        .unwrap()
                        .frame_seq,
                );
            }
            seen
        };

        let mut delivered = send_and_collect(&tunnel_host, 3);
        // The keyframe request fails without a control stream; the swap has happened by then.
        let _ = session.on_direct_path_switch(switch(5));
        assert!(session.direct_path_active());
        delivered.extend(send_and_collect(&direct_host, 3));
        let switched = std::time::Instant::now();
        let _ = session.check_direct_path(switched + VERIFY_WINDOW + Duration::from_millis(10));
        assert!(!session.direct_path_active(), "back on the tunnel");
        delivered.extend(send_and_collect(&tunnel_host, 3));
        assert_eq!(delivered, (0..9).collect::<Vec<_>>());
    }
}
