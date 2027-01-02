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
//!
//! A host with `DIRECT_PATH_ECHO` never moves media on a probe. The client measures every
//! candidate with echo requests against the tunnel's control round trip, names the one that is
//! about as fast, keeps echoing it after the switch, and returns when the echoes stop or stay
//! slow. After a return or a refusal it offers again later.
//! No step needs user input or trust beyond the session keys the tunnel already negotiated.

use std::{collections::HashMap, sync::MutexGuard, time::Instant};

use super::*;
use ferryx_rd_proto::{
    DirectPathCandidates, DirectPathEchoReply, DirectPathEchoRequest, DirectPathProbe,
    DirectPathSwitch, DIRECT_PATH_ECHO_NONCE_LEN,
};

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

/// Echo requests per candidate while measuring, their spacing, and the whole period including
/// the 500 ms the last replies may take.
const MEASURE_ROUNDS: u32 = 10;
const MEASURE_INTERVAL: Duration = Duration::from_millis(100);
const MEASURE_PERIOD: Duration = Duration::from_millis(1400);
const MEASURE_TICK: Duration = Duration::from_millis(10);
/// Replies a candidate needs out of [`MEASURE_ROUNDS`].
const MIN_REPLIES: usize = 7;
/// Control round trips sampled while measuring, and their spacing.
const TUNNEL_SAMPLES: u32 = 3;
const TUNNEL_SAMPLE_SPACING: Duration = Duration::from_millis(300);
/// What a direct path may add to a tunnel so fast that a quarter of it is less than this.
const TUNNEL_SLACK: Duration = Duration::from_millis(10);
/// The slowest direct path taken when no control round trip was answered.
const BLIND_CEILING: Duration = Duration::from_millis(150);
/// After the switch: one echo per interval, unanswered once its timeout passes.
const ECHO_INTERVAL: Duration = Duration::from_secs(1);
const ECHO_TIMEOUT: Duration = Duration::from_secs(1);
const TUNNEL_SAMPLE_INTERVAL: Duration = Duration::from_secs(10);
/// Consecutive unanswered echoes that return media when nothing else arrived either, and the
/// number that returns it regardless.
const QUIET_MISSES: usize = 3;
const MAX_MISSES: usize = 6;
/// Media returns once the median of the last replies stayed above twice the tunnel's round trip
/// plus the slack for the whole period.
const SLOW_REPLIES: usize = 10;
const SLOW_SLACK: Duration = Duration::from_millis(20);
const SLOW_PERIOD: Duration = Duration::from_secs(10);
/// Longest UDP read on a watched echo path, so echoes leave on time while media is quiet.
const WATCH_TICK: Duration = Duration::from_millis(100);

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
    /// last grew. Unused on an echo path.
    heard: Option<(u64, Instant)>,
    /// The tunnel round trip measured before asking the host to switch.
    tunnel_rtt: Option<Duration>,
    /// The echo rules of a switched path, when the host answers echoes.
    watch: Option<PathWatch>,
    /// Offers made in this session, and when the next one is due.
    offers: u32,
    retry_at: Option<Instant>,
}

impl DirectPathClient {
    fn stop_prober(&mut self) {
        if let Some(stop) = self.prober_stop.take() {
            stop.store(true, Ordering::SeqCst);
        }
    }

    /// Ends the current attempt, returning the tunnel transport it held. The session's offer
    /// count survives.
    fn end_attempt(&mut self) -> Option<Arc<UdpTransport>> {
        self.stop_prober();
        let tunnel = self.tunnel.take();
        *self = Self {
            offers: self.offers,
            ..Self::default()
        };
        tunnel
    }

    /// Forgets the session's attempts, returning the tunnel transport so the caller can cancel
    /// it.
    pub(super) fn reset(&mut self) -> Option<Arc<UdpTransport>> {
        self.offers = 0;
        self.end_attempt()
    }
}

/// The echo requests of one measurement and the round trips of the answered ones, per candidate.
struct Measurement {
    candidates: Vec<SocketAddr>,
    pending: HashMap<[u8; DIRECT_PATH_ECHO_NONCE_LEN], (usize, Instant)>,
    replies: Vec<Vec<Duration>>,
}

impl Measurement {
    fn new(candidates: &[SocketAddr]) -> Self {
        Self {
            candidates: candidates.to_vec(),
            pending: HashMap::new(),
            replies: vec![Vec::new(); candidates.len()],
        }
    }

    fn sent(&mut self, nonce: [u8; DIRECT_PATH_ECHO_NONCE_LEN], candidate: usize, at: Instant) {
        self.pending.insert(nonce, (candidate, at));
    }

    /// Credits the candidate whose request carried the reply's nonce. Anything else, such as the
    /// host's punches or a forged reply, is ignored. So is a reply from another address of the
    /// host: the switched socket is connected to the candidate and would never receive it.
    fn reply(&mut self, datagram: &[u8], from: SocketAddr, at: Instant) {
        let Ok(reply) = DirectPathEchoReply::decode(datagram) else {
            return;
        };
        let Some((candidate, sent)) = self.pending.remove(&reply.nonce) else {
            return;
        };
        if self.candidates[candidate] == from {
            self.replies[candidate].push(at.saturating_duration_since(sent));
        }
    }
}

/// An echo request awaiting its reply.
struct SentEcho {
    nonce: [u8; DIRECT_PATH_ECHO_NONCE_LEN],
    at: Instant,
    /// Datagrams the direct transport had received when the request left.
    heard: u64,
}

/// The echoes on a switched path and the rules that send media back. Media silence alone is
/// never a reason.
struct PathWatch {
    candidate_index: u8,
    pending: VecDeque<SentEcho>,
    /// `heard` of each request in the current run of unanswered ones, oldest first.
    misses: Vec<u64>,
    /// Round trips of the latest replies, oldest first, and their median.
    recent: Vec<Duration>,
    typical: Option<Duration>,
    slow_since: Option<Instant>,
    tunnel: Option<Duration>,
    next_echo: Instant,
    next_sample: Instant,
}

impl PathWatch {
    fn new(candidate_index: u8, tunnel: Option<Duration>, now: Instant) -> Self {
        Self {
            candidate_index,
            pending: VecDeque::new(),
            misses: Vec::new(),
            recent: Vec::new(),
            typical: None,
            slow_since: None,
            tunnel,
            next_echo: now,
            next_sample: now + TUNNEL_SAMPLE_INTERVAL,
        }
    }

    fn sent(&mut self, nonce: [u8; DIRECT_PATH_ECHO_NONCE_LEN], at: Instant, heard: u64) {
        self.pending.push_back(SentEcho { nonce, at, heard });
    }

    fn reply(&mut self, nonce: [u8; DIRECT_PATH_ECHO_NONCE_LEN], at: Instant) {
        let Some(position) = self.pending.iter().position(|echo| echo.nonce == nonce) else {
            return;
        };
        let round_trip = at.saturating_duration_since(self.pending[position].at);
        // A late reply leaves its request to expire as unanswered.
        if round_trip >= ECHO_TIMEOUT {
            return;
        }
        // Requests sent before an answered one no longer continue a run of misses.
        self.pending.drain(..=position);
        self.misses.clear();
        self.recent.push(round_trip);
        if self.recent.len() > SLOW_REPLIES {
            self.recent.remove(0);
        }
        self.typical = median(&self.recent);
    }

    /// Why media must return to the tunnel at `now`, if it must; `heard` is the direct
    /// transport's authenticated datagram count.
    fn verdict(&mut self, now: Instant, heard: u64) -> Option<StreamPathReason> {
        while let Some(echo) = self.pending.front() {
            if now.saturating_duration_since(echo.at) < ECHO_TIMEOUT {
                break;
            }
            self.misses.push(echo.heard);
            self.pending.pop_front();
        }
        let missed = self.misses.len();
        if missed >= MAX_MISSES {
            return Some(StreamPathReason::DirectEchoesUnanswered);
        }
        if missed >= QUIET_MISSES && self.misses[missed - QUIET_MISSES] == heard {
            return Some(StreamPathReason::DirectSilent);
        }
        let slow = self
            .tunnel
            .zip(self.typical)
            .is_some_and(|(tunnel, direct)| direct > tunnel * 2 + SLOW_SLACK);
        if !slow {
            self.slow_since = None;
            return None;
        }
        let since = *self.slow_since.get_or_insert(now);
        (now.saturating_duration_since(since) >= SLOW_PERIOD)
            .then_some(StreamPathReason::DirectSlow)
    }
}

fn median(samples: &[Duration]) -> Option<Duration> {
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let middle = sorted.len() / 2;
    match sorted.len() {
        0 => None,
        length if length % 2 == 1 => Some(sorted[middle]),
        _ => Some((sorted[middle - 1] + sorted[middle]) / 2),
    }
}

/// The candidate with the lowest median round trip among those that answered often enough.
fn best_candidate(replies: &[Vec<Duration>]) -> Option<(usize, Duration)> {
    replies
        .iter()
        .enumerate()
        .filter(|(_, samples)| samples.len() >= MIN_REPLIES)
        .filter_map(|(index, samples)| median(samples).map(|round_trip| (index, round_trip)))
        .min_by_key(|(_, round_trip)| *round_trip)
}

/// Whether a direct round trip is about as fast as the tunnel's.
fn about_as_fast(direct: Duration, tunnel: Option<Duration>) -> bool {
    match tunnel {
        Some(tunnel) => direct <= (tunnel * 5 / 4).max(tunnel + TUNNEL_SLACK),
        None => direct <= BLIND_CEILING,
    }
}

/// How long after a return or a refusal the next offer is due; `None` once the host's limit of
/// four offers per session is used.
fn retry_delay(offers: u32) -> Option<Duration> {
    match offers {
        1 => Some(Duration::from_secs(60)),
        2 => Some(Duration::from_secs(300)),
        3 => Some(Duration::from_secs(900)),
        _ => None,
    }
}

fn echo_nonce() -> [u8; DIRECT_PATH_ECHO_NONCE_LEN] {
    let mut nonce = [0_u8; DIRECT_PATH_ECHO_NONCE_LEN];
    OsRng.fill_bytes(&mut nonce);
    nonce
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
        self.spawn_direct_offer();
    }

    fn spawn_direct_offer(&self) {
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
            let previous = direct.end_attempt();
            direct.offers += 1;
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

    /// The host's addresses: measure them when the host answers echoes, otherwise probe each
    /// from the direct socket until the host picks one.
    pub(super) fn on_direct_path_candidates(
        &self,
        answer: DirectPathCandidates,
    ) -> Result<(), SessionError> {
        let echo = self.negotiated(Capabilities::DIRECT_PATH_ECHO)?;
        let mut direct = self
            .direct_path
            .lock()
            .map_err(|_| SessionError::Poisoned)?;
        if direct.token != answer.token || direct.socket.is_none() || direct.switched_at.is_some() {
            return Ok(());
        }
        if answer.candidates.is_empty() {
            tracing::info!("host offers no direct media path; staying on the tunnel");
            direct.end_attempt();
            self.stream_path
                .not_upgraded(StreamPathReason::DirectNotOffered);
            return Ok(());
        }
        if echo {
            let socket = direct.socket.as_ref().expect("checked above").try_clone()?;
            socket.set_read_timeout(Some(MEASURE_TICK))?;
            let stop = Arc::new(AtomicBool::new(false));
            direct.stop_prober();
            direct.prober_stop = Some(Arc::clone(&stop));
            direct.host_candidates = answer.candidates.clone();
            drop(direct);
            let session = self.clone();
            thread::Builder::new()
                .name("ferryx-rd-direct-measure".into())
                .spawn(move || {
                    if let Err(error) = session.measure_direct_path(
                        answer.token,
                        &socket,
                        &answer.candidates,
                        &stop,
                    ) {
                        tracing::warn!(%error, "direct path measurement failed; staying on the tunnel");
                    }
                })?;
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
        let session = self.clone();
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
                session.probes_unanswered(&stop);
            })?;
        Ok(())
    }

    /// Every probe was sent and the host has not switched. It still may, which `stop` and the
    /// later switch both settle.
    fn probes_unanswered(&self, stop: &AtomicBool) {
        // A switch, a new attempt and the session's end all set `stop` under this lock.
        let Ok(_direct) = self.direct_path.lock() else {
            return;
        };
        if !stop.load(Ordering::SeqCst) {
            self.stream_path
                .not_upgraded(StreamPathReason::DirectProbeFailed);
        }
    }

    /// Echoes every candidate at once while sampling the control round trip, then asks the host
    /// to switch to the best one, or stays on the tunnel and offers again later.
    fn measure_direct_path(
        &self,
        token: u64,
        socket: &UdpSocket,
        candidates: &[SocketAddr],
        stop: &AtomicBool,
    ) -> Result<(), SessionError> {
        // Samples left by an earlier path are not from this period.
        self.take_path_samples()?;
        let started = Instant::now();
        let mut measured = Measurement::new(candidates);
        let mut rounds = 0;
        let mut samples = 0;
        let mut buffer = [0_u8; 2048];
        loop {
            if stop.load(Ordering::SeqCst) {
                return Ok(());
            }
            let elapsed = started.elapsed();
            if samples < TUNNEL_SAMPLES && elapsed >= TUNNEL_SAMPLE_SPACING * samples {
                samples += 1;
                if let Err(error) = self.send_path_probe() {
                    tracing::debug!(%error, "control round trip probe not sent");
                }
            }
            if rounds < MEASURE_ROUNDS && elapsed >= MEASURE_INTERVAL * rounds {
                rounds += 1;
                for (index, address) in candidates.iter().enumerate() {
                    let nonce = echo_nonce();
                    let datagram = self.seal_echo(token, index as u8, nonce)?;
                    measured.sent(nonce, index, Instant::now());
                    if let Err(error) = socket.send_to(&datagram, address) {
                        tracing::debug!(%error, %address, "direct path echo not sent");
                    }
                }
            }
            if elapsed >= MEASURE_PERIOD {
                break;
            }
            // A read timeout only means it is time to look at the schedule again.
            if let Ok((length, from)) = socket.recv_from(&mut buffer) {
                measured.reply(&buffer[..length], from, Instant::now());
            }
        }
        let tunnel = median(&self.take_path_samples()?);
        let best = best_candidate(&measured.replies);
        let mut direct = self
            .direct_path
            .lock()
            .map_err(|_| SessionError::Poisoned)?;
        if direct.token != token || stop.load(Ordering::SeqCst) {
            return Ok(());
        }
        let tunnel_ms = tunnel.map(|round_trip| round_trip.as_millis() as u64);
        match best {
            Some((index, round_trip)) if about_as_fast(round_trip, tunnel) => {
                direct.tunnel_rtt = tunnel;
                drop(direct);
                tracing::info!(
                    host = %candidates[index],
                    direct_ms = round_trip.as_millis() as u64,
                    ?tunnel_ms,
                    "direct path measured; asking the host to switch"
                );
                self.send_control(ControlMessage::DirectPathSwitch(DirectPathSwitch {
                    token,
                    direct: true,
                    candidate_index: index as u8,
                }))
            }
            _ => {
                direct.end_attempt();
                self.schedule_offer(&mut direct, Instant::now());
                self.stream_path.not_upgraded(if best.is_some() {
                    StreamPathReason::DirectSlow
                } else {
                    StreamPathReason::DirectProbeFailed
                });
                drop(direct);
                tracing::info!(
                    host = ?best.map(|(index, _)| candidates[index]),
                    direct_ms = ?best.map(|(_, round_trip)| round_trip.as_millis() as u64),
                    ?tunnel_ms,
                    "no direct path as fast as the tunnel; staying on it"
                );
                Ok(())
            }
        }
    }

    fn seal_echo(
        &self,
        token: u64,
        candidate_index: u8,
        nonce: [u8; DIRECT_PATH_ECHO_NONCE_LEN],
    ) -> Result<Vec<u8>, SessionError> {
        let payload = DirectPathEchoRequest {
            token,
            candidate_index,
            nonce,
        }
        .encode();
        let header = PacketHeader::new(PacketType::Ping, 0, current_unix_ms() as u32, 0);
        let mut cipher = self.udp_send.lock().map_err(|_| SessionError::Poisoned)?;
        let cipher = cipher.as_mut().ok_or(SessionError::NotReady)?;
        Ok(cipher.seal_datagram(&header, &payload)?)
    }

    fn take_path_samples(&self) -> Result<Vec<Duration>, SessionError> {
        let mut state = self.state.lock().map_err(|_| SessionError::Poisoned)?;
        Ok(std::mem::take(&mut state.parity.path_samples))
    }

    fn schedule_offer(&self, direct: &mut DirectPathClient, now: Instant) {
        direct.retry_at = retry_delay(direct.offers).map(|delay| now + delay);
        self.direct_path_watched
            .store(direct.retry_at.is_some(), Ordering::Release);
    }

    /// Consumes a plaintext echo reply that arrived on the switched direct transport.
    pub(super) fn take_echo_reply(
        &self,
        udp: &Arc<UdpTransport>,
        datagram: &[u8],
        at: Instant,
    ) -> Result<bool, SessionError> {
        let Ok(reply) = DirectPathEchoReply::decode(datagram) else {
            return Ok(false);
        };
        let mut direct = self
            .direct_path
            .lock()
            .map_err(|_| SessionError::Poisoned)?;
        if !direct
            .transport
            .as_ref()
            .is_some_and(|transport| Arc::ptr_eq(transport, udp))
        {
            return Ok(false);
        }
        if let Some(watch) = direct.watch.as_mut() {
            watch.reply(reply.nonce, at);
        }
        Ok(true)
    }

    /// The host moved media to the direct socket: make it the session's datagram transport.
    pub(super) fn on_direct_path_switch(
        &self,
        switch: DirectPathSwitch,
    ) -> Result<(), SessionError> {
        if !switch.direct {
            return Ok(());
        }
        let echo = self.negotiated(Capabilities::DIRECT_PATH_ECHO)?;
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
        let mut timeout = *tunnel.timeout.lock().map_err(|_| SessionError::Poisoned)?;
        if echo {
            timeout = Some(timeout.map_or(WATCH_TICK, |timeout| timeout.min(WATCH_TICK)));
        }
        socket.set_read_timeout(timeout)?;
        let transport = Arc::new(UdpTransport::new(socket)?);
        *udp = Some(Arc::clone(&transport));
        drop(udp);
        let is_overlay = ferryx_rd_net::direct_path::is_cgnat_overlay(host.ip());
        let now = Instant::now();
        let tunnel_rtt = direct.tunnel_rtt;
        direct.tunnel = Some(tunnel);
        direct.transport = Some(transport);
        direct.switched_at = Some(now);
        direct.is_overlay = is_overlay;
        direct.heard = None;
        direct.watch = echo.then(|| PathWatch::new(switch.candidate_index, tunnel_rtt, now));
        self.direct_path_watched.store(true, Ordering::Release);
        self.stream_path.upgraded();
        drop(direct);
        tracing::info!(%host, is_overlay, echo, "media moved to a direct UDP path");
        // Guarantees authenticated traffic on the new path and repairs a frame split across it.
        self.send_control(ControlMessage::RequestKeyFrame)
    }

    /// Returns media to the held tunnel transport and tells the host to send it there again. An
    /// echo path is offered again later.
    fn revert_direct_path(
        &self,
        mut direct: MutexGuard<'_, DirectPathClient>,
        reason: StreamPathReason,
        now: Instant,
    ) -> Result<(), SessionError> {
        let token = direct.token;
        let echo = direct.watch.is_some();
        let host = direct
            .transport
            .as_ref()
            .and_then(|transport| transport.socket.peer_addr().ok());
        let watch = direct.watch.as_ref();
        let missed = watch.map(|watch| watch.misses.len());
        let direct_ms = watch
            .and_then(|watch| watch.typical)
            .map(|round_trip| round_trip.as_millis() as u64);
        let tunnel_ms = watch
            .and_then(|watch| watch.tunnel)
            .map(|round_trip| round_trip.as_millis() as u64);
        let Some(tunnel) = direct.end_attempt() else {
            self.direct_path_watched.store(false, Ordering::Release);
            return Ok(());
        };
        if echo {
            self.schedule_offer(&mut direct, now);
        } else {
            self.direct_path_watched.store(false, Ordering::Release);
        }
        self.stream_path.not_upgraded(reason);
        drop(direct);
        if let Some(abandoned) = self
            .udp
            .lock()
            .map_err(|_| SessionError::Poisoned)?
            .replace(tunnel)
        {
            abandoned.cancel.send_replace(true);
        }
        tracing::warn!(
            reason = reason.as_str(),
            ?host,
            ?missed,
            ?direct_ms,
            ?tunnel_ms,
            "reverting direct UDP path back to the tunnel"
        );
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

    /// Watches the direct path, and starts a scheduled offer once it is due.
    ///
    /// An echo path follows its [`PathWatch`]. For a host without echoes, the path is verified
    /// once its own transport received an authenticated datagram within
    /// [`OVERLAY_VERIFY_WINDOW`] (CGNAT/overlay peers) or [`VERIFY_WINDOW`], and returns to the
    /// tunnel otherwise. A verified path to a host that repeats frames also returns after
    /// [`DIRECT_STALL_WINDOW`] of silence.
    pub(super) fn check_direct_path(&self, now: Instant) -> Result<(), SessionError> {
        if !self.direct_path_watched.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut direct = self
            .direct_path
            .lock()
            .map_err(|_| SessionError::Poisoned)?;
        let Some(switched_at) = direct.switched_at else {
            if direct.retry_at.is_some_and(|due| now < due) {
                return Ok(());
            }
            self.direct_path_watched.store(false, Ordering::Release);
            let due = direct.retry_at.take().is_some();
            drop(direct);
            if due {
                self.spawn_direct_offer();
            }
            return Ok(());
        };
        if direct.watch.is_some() {
            return self.check_echo_path(direct, now);
        }
        let Some(transport) = &direct.transport else {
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
            return self.revert_direct_path(direct, StreamPathReason::DirectUnverified, now);
        };
        if authenticated > heard {
            direct.heard = Some((authenticated, now));
            return Ok(());
        }
        if now.saturating_duration_since(heard_at) < DIRECT_STALL_WINDOW
            || !self.host_repeats_frames()?
        {
            return Ok(());
        }
        self.revert_direct_path(direct, StreamPathReason::DirectStalled, now)
    }

    /// Sends the echo and the control probe that are due on a switched echo path, or returns
    /// media to the tunnel.
    fn check_echo_path(
        &self,
        mut direct: MutexGuard<'_, DirectPathClient>,
        now: Instant,
    ) -> Result<(), SessionError> {
        let token = direct.token;
        let Some(transport) = direct.transport.clone() else {
            return Ok(());
        };
        let sample = self.take_path_samples()?.pop();
        let Some(watch) = direct.watch.as_mut() else {
            return Ok(());
        };
        watch.tunnel = sample.or(watch.tunnel);
        let heard = transport.authenticated.load(Ordering::Relaxed);
        if let Some(reason) = watch.verdict(now, heard) {
            return self.revert_direct_path(direct, reason, now);
        }
        let echo = (now >= watch.next_echo).then(|| {
            watch.next_echo = now + ECHO_INTERVAL;
            let nonce = echo_nonce();
            watch.sent(nonce, now, heard);
            (watch.candidate_index, nonce)
        });
        let sample_due = now >= watch.next_sample;
        if sample_due {
            watch.next_sample = now + TUNNEL_SAMPLE_INTERVAL;
        }
        drop(direct);
        // Both are retried on their next turn, and a lost echo is what the rules measure.
        if let Some((candidate_index, nonce)) = echo {
            let sent = self
                .seal_echo(token, candidate_index, nonce)
                .and_then(|datagram| Ok(transport.socket.send(&datagram)?));
            if let Err(error) = sent {
                tracing::debug!(%error, "direct path echo not sent");
            }
        }
        if sample_due {
            if let Err(error) = self.send_path_probe() {
                tracing::debug!(%error, "control round trip probe not sent");
            }
        }
        Ok(())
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

    /// The path and reason the next viewer update carries.
    fn published(
        viewer: &mut tokio::sync::watch::Receiver<Option<StreamPathState>>,
    ) -> (ferryx_rd_proto::StreamPath, String) {
        assert!(viewer.has_changed().unwrap(), "no update was published");
        let state = viewer.borrow_and_update().clone().unwrap();
        (state.update.path, state.update.reason)
    }

    #[test]
    fn viewers_see_the_upgrade_from_the_relay_and_the_named_return_to_it() {
        use ferryx_rd_proto::StreamPath;
        let dir = tempfile::tempdir().unwrap();
        let session = session(&dir);
        session
            .stream_path
            .connected(true, crate::AbrProfile::Relay);
        let host = loopback_host();
        armed(&session, host.local_addr().unwrap());
        let mut viewer = session.subscribe_stream_path();
        assert_eq!(
            published(&mut viewer),
            (StreamPath::Relay, "relay tunnel".into())
        );

        let _ = session.on_direct_path_switch(switch(5));
        assert_eq!(
            published(&mut viewer),
            (StreamPath::Direct, "direct upgraded".into())
        );
        let _ = session.check_direct_path(Instant::now() + VERIFY_WINDOW);
        assert_eq!(
            published(&mut viewer),
            (StreamPath::Relay, "direct not verified".into())
        );
    }

    #[test]
    fn a_failed_probe_is_named_unless_the_host_switched_meanwhile() {
        let dir = tempfile::tempdir().unwrap();
        let session = session(&dir);
        session
            .stream_path
            .connected(true, crate::AbrProfile::Relay);
        let mut viewer = session.subscribe_stream_path();
        viewer.borrow_and_update();
        session.probes_unanswered(&AtomicBool::new(true));
        assert!(!viewer.has_changed().unwrap());
        session.probes_unanswered(&AtomicBool::new(false));
        assert_eq!(
            published(&mut viewer),
            (
                ferryx_rd_proto::StreamPath::Relay,
                "direct probe failed".into()
            )
        );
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

    fn millis(value: u64) -> Duration {
        Duration::from_millis(value)
    }

    fn seconds(value: u64) -> Duration {
        Duration::from_secs(value)
    }

    fn nonce(value: u8) -> [u8; DIRECT_PATH_ECHO_NONCE_LEN] {
        [value; DIRECT_PATH_ECHO_NONCE_LEN]
    }

    #[test]
    fn a_direct_path_must_be_about_as_fast_as_the_tunnel() {
        assert!(!about_as_fast(seconds(2), Some(millis(60))));
        assert!(about_as_fast(millis(40), Some(millis(66))));
        // A very fast tunnel allows the fixed slack instead of the quarter.
        assert!(about_as_fast(millis(15), Some(millis(5))));
        assert!(!about_as_fast(millis(16), Some(millis(5))));
        // Without a tunnel sample only a fast path is taken.
        assert!(about_as_fast(millis(150), None));
        assert!(!about_as_fast(millis(200), None));
        // One answered sample is the tunnel's round trip.
        assert_eq!(median(&[millis(66)]), Some(millis(66)));
        assert_eq!(median(&[millis(70), millis(60)]), Some(millis(65)));
        assert_eq!(median(&[]), None);
    }

    #[test]
    fn a_candidate_needs_seven_replies_and_the_lowest_median_wins() {
        assert_eq!(best_candidate(&[vec![millis(10); 6]]), None);
        let replies = [
            vec![millis(50); 7],
            vec![millis(40); 10],
            vec![millis(1); 6],
        ];
        assert_eq!(best_candidate(&replies), Some((1, millis(40))));
    }

    #[test]
    fn candidates_measured_together_each_get_their_own_replies() {
        let start = Instant::now();
        let hosts: Vec<SocketAddr> = (1..=8)
            .map(|last| SocketAddr::from(([192, 0, 2, last], 9000)))
            .collect();
        let mut measured = Measurement::new(&hosts);
        for round in 0..10_u8 {
            for candidate in 0..8_u8 {
                measured.sent(nonce(round * 8 + candidate), usize::from(candidate), start);
            }
        }
        for round in 0..10_u8 {
            for candidate in (0..8_u8).rev() {
                let reply = DirectPathEchoReply {
                    nonce: nonce(round * 8 + candidate),
                };
                let at = start + millis(10 + u64::from(candidate));
                measured.reply(&reply.encode(), hosts[usize::from(candidate)], at);
            }
        }
        // A forged nonce, a replayed reply, a punch and an answer from another address of the
        // host credit nothing.
        for forged in [nonce(0xff), nonce(0)] {
            let reply = DirectPathEchoReply { nonce: forged };
            measured.reply(&reply.encode(), hosts[0], start);
        }
        measured.reply(ferryx_rd_proto::DIRECT_PATH_PUNCH, hosts[0], start);
        measured.sent(nonce(200), 0, start);
        let reply = DirectPathEchoReply { nonce: nonce(200) };
        measured.reply(&reply.encode(), hosts[1], start);
        assert!(measured.replies.iter().all(|replies| replies.len() == 10));
        assert_eq!(best_candidate(&measured.replies), Some((0, millis(10))));
    }

    #[test]
    fn three_missed_echoes_return_only_when_nothing_else_arrived() {
        for (heard, returns) in [(5, true), (6, false)] {
            let start = Instant::now();
            let mut watch = PathWatch::new(0, None, start);
            for second in 0..3_u8 {
                watch.sent(nonce(second), start + seconds(u64::from(second)), 5);
            }
            assert_eq!(watch.verdict(start + millis(2900), heard), None);
            assert_eq!(watch.verdict(start + seconds(3), heard).is_some(), returns);
        }
    }

    #[test]
    fn six_missed_echoes_return_whatever_else_arrives() {
        let start = Instant::now();
        let mut watch = PathWatch::new(0, None, start);
        for second in 0..6_u8 {
            let at = start + seconds(u64::from(second));
            assert_eq!(watch.verdict(at, u64::from(second)), None);
            watch.sent(nonce(second), at, u64::from(second));
        }
        assert!(watch.verdict(start + seconds(6), 100).is_some());
    }

    #[test]
    fn forged_and_late_replies_do_not_answer_an_echo() {
        let start = Instant::now();
        let mut watch = PathWatch::new(0, None, start);
        for second in 0..3_u8 {
            let at = start + seconds(u64::from(second));
            watch.sent(nonce(second), at, 0);
            watch.reply(nonce(0xff), at + millis(10));
            watch.reply(nonce(second), at + millis(1500));
        }
        assert!(watch.verdict(start + seconds(3), 0).is_some());
    }

    #[test]
    fn ten_slow_seconds_return_and_nine_do_not() {
        let start = Instant::now();
        let mut watch = PathWatch::new(0, Some(millis(20)), start);
        for second in 0..=10_u8 {
            let at = start + seconds(u64::from(second));
            watch.sent(nonce(second), at, 0);
            watch.reply(nonce(second), at + millis(100));
            let verdict = watch.verdict(at + millis(100), 0);
            assert_eq!(verdict.is_some(), second == 10, "second {second}");
        }
    }

    #[test]
    fn a_minute_without_media_stays_direct_while_echoes_are_answered() {
        let start = Instant::now();
        let mut watch = PathWatch::new(0, Some(millis(20)), start);
        for second in 0..60_u8 {
            let at = start + seconds(u64::from(second));
            watch.sent(nonce(second), at, 0);
            watch.reply(nonce(second), at + millis(30));
            assert_eq!(watch.verdict(at + millis(30), 0), None);
        }
    }

    #[test]
    fn later_offers_wait_longer_and_stop_at_the_hosts_limit() {
        let dir = tempfile::tempdir().unwrap();
        let session = session(&dir);
        let now = Instant::now();
        let mut direct = DirectPathClient::default();
        for (offers, delay) in [(1, 60), (2, 300), (3, 900)] {
            direct.offers = offers;
            session.schedule_offer(&mut direct, now);
            assert_eq!(direct.retry_at, Some(now + seconds(delay)));
            assert!(session.direct_path_watched.load(Ordering::Acquire));
        }
        direct.offers = 4;
        session.schedule_offer(&mut direct, now);
        assert_eq!(direct.retry_at, None);
        assert!(!session.direct_path_watched.load(Ordering::Acquire));
    }

    #[test]
    fn unanswered_echoes_return_to_the_tunnel_and_schedule_the_next_offer() {
        let dir = tempfile::tempdir().unwrap();
        let session = session(&dir);
        host_advertises(&session, Capabilities::DIRECT_PATH_ECHO);
        let host = loopback_host();
        let (tunnel, _bridge) = armed(&session, host.local_addr().unwrap());
        session.direct_path.lock().unwrap().offers = 1;
        let _ = session.on_direct_path_switch(switch(5));
        assert!(session.direct_path.lock().unwrap().watch.is_some());

        let start = Instant::now();
        for second in 0..3 {
            session.check_direct_path(start + seconds(second)).unwrap();
            assert!(session.direct_path_active());
        }
        let _ = session.check_direct_path(start + seconds(3));
        assert!(!session.direct_path_active());
        assert!(Arc::ptr_eq(&current(&session), &tunnel));
        assert_eq!(
            session.direct_path.lock().unwrap().retry_at,
            Some(start + seconds(3) + seconds(60))
        );
        // Ending the session forgets the offers it made.
        session.end_direct_path().unwrap();
        assert_eq!(session.direct_path.lock().unwrap().offers, 0);
    }

    #[test]
    fn an_echo_reply_is_taken_only_from_the_direct_transport() {
        let dir = tempfile::tempdir().unwrap();
        let session = session(&dir);
        host_advertises(&session, Capabilities::DIRECT_PATH_ECHO);
        let host = loopback_host();
        let (tunnel, _bridge) = armed(&session, host.local_addr().unwrap());
        let _ = session.on_direct_path_switch(switch(5));
        let direct = current(&session);
        let reply = DirectPathEchoReply { nonce: nonce(3) }.encode();
        assert!(!session
            .take_echo_reply(&tunnel, &reply, Instant::now())
            .unwrap());

        session
            .direct_path
            .lock()
            .unwrap()
            .watch
            .as_mut()
            .unwrap()
            .sent(nonce(3), Instant::now(), 0);
        *direct.timeout.lock().unwrap() = Some(Duration::from_secs(10));
        host.send_to(&reply, direct.socket.local_addr().unwrap())
            .unwrap();
        assert_eq!(session.receive_udp_event().unwrap(), SessionEvent::Ignored);
        assert_eq!(
            session
                .direct_path
                .lock()
                .unwrap()
                .watch
                .as_ref()
                .unwrap()
                .recent
                .len(),
            1
        );
        assert_eq!(direct.authenticated.load(Ordering::Relaxed), 0);
        session.end_direct_path().unwrap();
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
