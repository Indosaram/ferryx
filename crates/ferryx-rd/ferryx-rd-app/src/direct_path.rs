//! Client half of the direct media path upgrade (see `ferryx_rd_proto::direct_path`).
//!
//! A session whose datagrams start on a loopback tunnel (an SSH `rd-bridge`, a relay or a direct
//! QUIC pump) opens a second UDP socket and offers its local addresses over the authenticated
//! control stream. Once the host answers with its own addresses, a short-lived prober sends
//! authenticated `Ping` probes to each of them and drains the host's punch datagrams. When the
//! host reports the path it moved media to, the session's datagram transport is swapped for the
//! direct socket; the tunnel transport is kept, and if the direct transport itself receives
//! nothing authenticated within its verify window the session swaps back and tells the host to
//! return.
//! No step needs user input or trust beyond the session keys the tunnel already negotiated.

use std::sync::MutexGuard;

use super::*;
use ferryx_rd_proto::{DirectPathCandidates, DirectPathProbe, DirectPathSwitch};

/// Probe rounds and their spacing: about two seconds of attempts.
const PROBE_ROUNDS: usize = 20;
const PROBE_INTERVAL: Duration = Duration::from_millis(100);
/// How long the client waits for its public address before offering without it.
const STUN_WAIT: Duration = Duration::from_millis(700);
/// How long the direct path has to deliver an authenticated datagram after the switch.
pub(super) const VERIFY_WINDOW: Duration = Duration::from_secs(2);
/// Stricter verification ceiling for CGNAT/overlay paths (e.g. Tailscale): a real P2P overlay
/// answers in tens of milliseconds, whereas a DERP-relayed overlay can take 1-3+ seconds and
/// should fall back to the tunnel instead of being treated as a fast direct path.
pub(super) const OVERLAY_VERIFY_WINDOW: Duration = Duration::from_millis(500);
/// How long a verified path to a Windows host may stay silent before media returns to the
/// tunnel. Only that host repeats frames (every 500 ms) while its screen is still.
pub(super) const DIRECT_STALL_WINDOW: Duration = Duration::from_secs(3);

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
    /// The switched transport; only datagrams it received itself vouch for the direct path.
    transport: Option<Arc<UdpTransport>>,
    /// Whether the active direct peer is in RFC 6598 CGNAT (`100.64.0.0/10`, e.g. Tailscale).
    is_overlay: bool,
    /// Set once the path is verified: the datagrams `transport` had received and when that count
    /// last grew.
    heard: Option<(u64, std::time::Instant)>,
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
        *udp = Some(Arc::clone(&transport));
        drop(udp);
        let is_overlay = ferryx_rd_net::direct_path::is_cgnat_overlay(host.ip());
        direct.tunnel = Some(tunnel);
        direct.transport = Some(transport);
        direct.switched_at = Some(std::time::Instant::now());
        direct.is_overlay = is_overlay;
        direct.heard = None;
        self.direct_path_watched.store(true, Ordering::Release);
        drop(direct);
        tracing::info!(%host, is_overlay, "media moved to a direct UDP path");
        // Guarantees authenticated traffic on the new path and repairs a frame split across it.
        self.send_control(ControlMessage::RequestKeyFrame)
    }

    /// Returns media to the held tunnel transport and tells the host to send it there again.
    fn revert_direct_path(
        &self,
        mut direct: MutexGuard<'_, DirectPathClient>,
        reason: &'static str,
    ) -> Result<(), SessionError> {
        self.direct_path_watched.store(false, Ordering::Release);
        let token = direct.token;
        let Some(tunnel) = direct.reset() else {
            return Ok(());
        };
        drop(direct);
        if let Some(abandoned) = self
            .udp
            .lock()
            .map_err(|_| SessionError::Poisoned)?
            .replace(tunnel)
        {
            abandoned.cancel.send_replace(true);
        }
        tracing::warn!(reason, "reverting direct UDP path back to the tunnel");
        self.send_control(ControlMessage::DirectPathSwitch(DirectPathSwitch {
            token,
            direct: false,
            candidate_index: 0,
        }))?;
        self.send_control(ControlMessage::RequestKeyFrame)
    }

    /// Whether silence on a verified path means it stalled. `negotiated()` cannot answer this:
    /// the client never advertises host OS bits.
    fn host_repeats_frames(&self) -> Result<bool, SessionError> {
        Ok(self
            .state
            .lock()
            .map_err(|_| SessionError::Poisoned)?
            .server
            .as_ref()
            .is_some_and(|server| server.capabilities.contains(Capabilities::HOST_OS_WINDOWS)))
    }

    /// Watches a switched direct path. It is verified once its own transport received an
    /// authenticated datagram within [`OVERLAY_VERIFY_WINDOW`] (CGNAT/overlay peers) or
    /// [`VERIFY_WINDOW`], and returns to the tunnel otherwise. A verified path to a host that
    /// repeats frames also returns after [`DIRECT_STALL_WINDOW`] of silence.
    pub(super) fn check_direct_path(&self, now: std::time::Instant) -> Result<(), SessionError> {
        if !self.direct_path_watched.load(Ordering::Acquire) {
            return Ok(());
        }
        let host_repeats_frames = self.host_repeats_frames()?;
        let mut direct = self
            .direct_path
            .lock()
            .map_err(|_| SessionError::Poisoned)?;
        let (Some(switched_at), Some(transport)) = (direct.switched_at, &direct.transport) else {
            self.direct_path_watched.store(false, Ordering::Release);
            return Ok(());
        };
        let authenticated = transport.authenticated.load(Ordering::Relaxed);
        let Some((heard, heard_at)) = direct.heard else {
            let window = if direct.is_overlay {
                OVERLAY_VERIFY_WINDOW
            } else {
                VERIFY_WINDOW
            };
            let elapsed = now.saturating_duration_since(switched_at);
            // An overlay answering later than its window is a relayed overlay, not a fast path.
            if authenticated > 0 && (!direct.is_overlay || elapsed <= window) {
                direct.heard = Some((authenticated, now));
                tracing::info!(
                    elapsed_ms = elapsed.as_millis() as u64,
                    is_overlay = direct.is_overlay,
                    "direct UDP path verified"
                );
                return Ok(());
            }
            if authenticated == 0 && elapsed < window {
                return Ok(());
            }
            return self.revert_direct_path(direct, "direct UDP path not verified in its window");
        };
        if authenticated > heard {
            direct.heard = Some((authenticated, now));
            return Ok(());
        }
        if !host_repeats_frames || now.saturating_duration_since(heard_at) < DIRECT_STALL_WINDOW {
            return Ok(());
        }
        self.revert_direct_path(direct, "direct UDP path stalled")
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

    /// Installs a tunnel transport and a pending attempt whose host candidate is `host`. Returns
    /// the transport and the loopback bridge it is connected to.
    fn armed(session: &ClientSession, host: SocketAddr) -> (Arc<UdpTransport>, UdpSocket) {
        let bridge = loopback_host();
        let tunnel_socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        tunnel_socket.connect(bridge.local_addr().unwrap()).unwrap();
        tunnel_socket
            .set_read_timeout(Some(Duration::from_millis(4)))
            .unwrap();
        let tunnel = Arc::new(UdpTransport::new(tunnel_socket).unwrap());
        *session.udp.lock().unwrap() = Some(Arc::clone(&tunnel));
        let mut direct = session.direct_path.lock().unwrap();
        direct.token = 5;
        direct.socket = Some(UdpSocket::bind("0.0.0.0:0").unwrap());
        direct.host_candidates = vec![host];
        (tunnel, bridge)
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

    fn loopback_host() -> UdpSocket {
        UdpSocket::bind("127.0.0.1:0").unwrap()
    }

    /// Records a handshake from a host advertising `capabilities`.
    fn host_advertises(session: &ClientSession, capabilities: Capabilities) {
        session.state.lock().unwrap().server = Some(Handshake {
            name: "host".into(),
            width: 0,
            height: 0,
            scale: 1.0,
            version: PROTOCOL_VERSION,
            capabilities,
            pairing_id: "pairing".into(),
            session_salt: [0; 16],
        });
    }

    /// Delivers one authenticated datagram's worth of credit to the current transport.
    fn hear(session: &ClientSession) {
        current(session)
            .authenticated
            .fetch_add(1, Ordering::Relaxed);
    }

    fn verified(session: &ClientSession) -> bool {
        session.direct_path.lock().unwrap().heard.is_some()
    }

    #[test]
    fn silent_direct_path_returns_to_the_tunnel_after_the_window() {
        let dir = tempfile::tempdir().unwrap();
        let session = session(&dir);
        let host = UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let (tunnel, _bridge) = armed(&session, host);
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
        hear(&session);
        let late = std::time::Instant::now() + VERIFY_WINDOW * 3;
        session.check_direct_path(late).unwrap();
        assert!(session.direct_path_active());
        assert!(verified(&session));
        // Ending the session releases the held tunnel.
        session.end_direct_path().unwrap();
        assert!(!session.direct_path_active());
    }

    #[test]
    fn an_overlay_peer_first_heard_after_its_window_returns_to_the_tunnel() {
        let dir = tempfile::tempdir().unwrap();
        let session = session(&dir);
        let host: SocketAddr = "100.65.239.35:19731".parse().unwrap();
        let (tunnel, _bridge) = armed(&session, host);
        let _ = session.on_direct_path_switch(switch(5));
        assert!(session.direct_path_active());
        let direct = current(&session);

        let switched = std::time::Instant::now();
        hear(&session);
        let _ = session.check_direct_path(switched + Duration::from_millis(550));
        assert!(!session.direct_path_active());
        assert!(Arc::ptr_eq(&current(&session), &tunnel));
        assert!(*direct.cancel.borrow());
    }

    #[test]
    fn an_overlay_peer_heard_within_its_window_is_verified() {
        let dir = tempfile::tempdir().unwrap();
        let session = session(&dir);
        let host: SocketAddr = "100.65.239.35:19731".parse().unwrap();
        armed(&session, host);
        let _ = session.on_direct_path_switch(switch(5));
        hear(&session);
        session
            .check_direct_path(std::time::Instant::now() + Duration::from_millis(50))
            .unwrap();
        assert!(session.direct_path_active());
        assert!(verified(&session));
        session.end_direct_path().unwrap();
    }

    #[test]
    fn a_silent_verified_path_returns_only_for_a_host_that_repeats_frames() {
        for (capabilities, returns) in [
            (Capabilities::HOST_OS_WINDOWS, true),
            (Capabilities::HOST_OS_MACOS, false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let session = session(&dir);
            host_advertises(&session, capabilities);
            let host = loopback_host();
            let (tunnel, _bridge) = armed(&session, host.local_addr().unwrap());
            let _ = session.on_direct_path_switch(switch(5));
            let verified_at = std::time::Instant::now() + Duration::from_millis(20);
            hear(&session);
            session.check_direct_path(verified_at).unwrap();
            assert!(verified(&session));

            session
                .check_direct_path(verified_at + DIRECT_STALL_WINDOW - Duration::from_millis(100))
                .unwrap();
            assert!(session.direct_path_active());

            let _ = session
                .check_direct_path(verified_at + DIRECT_STALL_WINDOW + Duration::from_millis(10));
            assert_eq!(session.direct_path_active(), !returns);
            assert_eq!(Arc::ptr_eq(&current(&session), &tunnel), returns);
        }
    }

    #[test]
    fn a_datagram_on_the_old_tunnel_transport_does_not_verify_the_direct_path() {
        let dir = tempfile::tempdir().unwrap();
        let session = session(&dir);
        let host = loopback_host();
        let (tunnel, bridge) = armed(&session, host.local_addr().unwrap());
        *tunnel.timeout.lock().unwrap() = Some(Duration::from_secs(10));
        let (key, salt) = ([7_u8; 32], [9_u8; 16]);
        *session.udp_receive.lock().unwrap() =
            Some(DatagramCipher::derive(&key, &salt, Direction::HostToClient).unwrap());
        session.state.lock().unwrap().state = SessionState::Ready;
        let (entered, reading_tunnel) = mpsc::channel();
        *tunnel.entered.lock().unwrap() = Some(entered);
        let receiver = session.clone();
        let reading = thread::spawn(move || receiver.receive_udp_event());
        reading_tunnel
            .recv_timeout(Duration::from_secs(10))
            .unwrap();

        // The switch happens while that read is still waiting on the tunnel transport.
        let _ = session.on_direct_path_switch(switch(5));
        let datagram = DatagramCipher::derive(&key, &salt, Direction::HostToClient)
            .unwrap()
            .seal_datagram(&PacketHeader::new(PacketType::Ping, 1, 0, 0), &[])
            .unwrap();
        bridge
            .send_to(&datagram, tunnel.socket.local_addr().unwrap())
            .unwrap();
        assert_eq!(reading.join().unwrap().unwrap(), SessionEvent::Ping);

        let _ = session.check_direct_path(std::time::Instant::now() + VERIFY_WINDOW);
        assert!(!session.direct_path_active());
        assert!(Arc::ptr_eq(&current(&session), &tunnel));
    }
}
