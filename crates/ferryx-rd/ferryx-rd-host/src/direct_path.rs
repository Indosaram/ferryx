//! Host half of the direct media path upgrade (see `ferryx_rd_proto::direct_path`).
//!
//! A tunneled client offers the addresses of a fresh UDP socket over the authenticated control
//! stream. The host sends a few plaintext punch datagrams toward them from its media socket, so a
//! stateful host firewall (Windows Defender, macOS, nftables/iptables conntrack) admits the
//! client's probes as replies without any inbound rule. It also asks STUN servers, from that same
//! socket, for the public address its NAT maps it to, and answers with its interface addresses
//! plus that one once it is known (or after [`STUN_WAIT`]). Punching first is what lets a client
//! behind another NAT reach the host's public address: the host's NAT then holds a mapping toward
//! the client's own public address, which the client offered. The first `Ping` from an offered
//! client IP that opens with the session's client-to-host key and carries this attempt's token
//! moves the media to that address. Only the offered IPs and this attempt's STUN replies are
//! taken from the shared admission inbox, so other sessions' datagrams are never consumed.
//!
//! With `DIRECT_PATH_ECHO` negotiated, the client measures instead: the host answers each
//! authenticated echo request from an offered client IP with its nonce, remembers where the
//! request came from, and moves media only when the client names a candidate.

use std::collections::VecDeque;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

use ferryx_rd_net::direct_path::{stun_mapped_address, stun_request, stun_transaction_id};
use ferryx_rd_proto::{
    Capabilities, DirectPathCandidates, DirectPathEchoReply, DirectPathEchoRequest,
    DirectPathProbe, PacketType, WireCodec, DIRECT_PATH_PUNCH,
};

use super::udp_recovery::UdpRecoveryRoutes;

/// How long after an offer probes are accepted.
pub(super) const DIRECT_PATH_WINDOW: Duration = Duration::from_secs(10);
/// Offers one session may make; each punches at most `MAX_DIRECT_PATH_CANDIDATES` addresses.
pub(super) const MAX_DIRECT_PATH_OFFERS: u8 = 4;
/// Punch datagrams per offered address.
const PUNCH_ROUNDS: usize = 3;
/// How long an answer waits for the host's public address before going out without it.
pub(super) const STUN_WAIT: Duration = Duration::from_millis(700);
/// How long the punch check waits for a network filter's verdict on its punches (measured on a
/// corporate Mac: the rejection arrived 2-100 ms after the send).
const FILTER_VERDICT_WAIT: Duration = Duration::from_millis(150);
/// How long the punch check waits for the datagram it sends itself over loopback.
const LOOPBACK_WAIT: Duration = Duration::from_millis(100);
/// Echo replies one offered candidate gets within [`ECHO_RATE_WINDOW`].
const ECHO_REPLIES_PER_WINDOW: usize = 10;
const ECHO_RATE_WINDOW: Duration = Duration::from_secs(1);

/// Whether the client measures the host's candidates by echo: both peers implement the upgrade
/// and the echo.
pub(super) fn echo_negotiated(host: Capabilities, peer: Capabilities) -> bool {
    let both = Capabilities::DIRECT_PATH | Capabilities::DIRECT_PATH_ECHO;
    host.contains(both) && peer.contains(both)
}

/// Sends `reply` from the media socket. A lost reply only costs the client one sample.
pub(super) fn send_echo_reply(socket: &UdpSocket, to: SocketAddr, reply: DirectPathEchoReply) {
    if let Err(error) = socket.send_to(&reply.encode(), to) {
        tracing::debug!(%error, "direct path echo reply not sent");
    }
}

/// What echo requests for one offered host candidate showed.
#[derive(Default)]
struct EchoRoute {
    /// Where the latest request came from.
    peer: Option<SocketAddr>,
    /// When the replies of the last [`ECHO_RATE_WINDOW`] went out.
    replies: VecDeque<Instant>,
}

/// An accepted offer whose answer waits for the STUN reply.
struct PendingAnswer {
    token: u64,
    port: u16,
    client: Vec<SocketAddr>,
    transaction: [u8; 12],
    /// The servers asked, once their addresses were known.
    servers: Option<Vec<SocketAddr>>,
    deadline: Instant,
}

#[derive(Default)]
pub(super) struct DirectPathHost {
    token: Option<u64>,
    client_ips: Vec<IpAddr>,
    offered_at: Option<Instant>,
    offers: u8,
    answer: Option<PendingAnswer>,
    /// The candidates answered, in the order a probe's index names them.
    candidates: Vec<SocketAddr>,
    /// The addresses among `candidates` that belong to this machine's interfaces.
    local_ips: Vec<IpAddr>,
    /// The tunnel endpoint media left, kept registered so the client can ask to return.
    tunnel: Option<SocketAddr>,
    /// The current offer's client measures by echo and chooses; its probes never switch.
    echo: bool,
    /// One per host candidate the answer offered.
    echo_routes: Vec<EchoRoute>,
}

impl DirectPathHost {
    /// Records `offer` and punches toward its addresses from `socket`. A refused offer (an
    /// exhausted or already direct session, a host bound to one address, no usable client
    /// address) is answered at once with no candidates, which ends the client's attempt; an
    /// accepted one is answered by [`Self::poll_answer`]. `echo` is [`echo_negotiated`].
    pub(super) fn offer(
        &mut self,
        offer: DirectPathCandidates,
        socket: &UdpSocket,
        now: Instant,
        echo: bool,
    ) -> Option<DirectPathCandidates> {
        let empty = Some(DirectPathCandidates {
            token: offer.token,
            candidates: Vec::new(),
        });
        if self.tunnel.is_some() || self.offers >= MAX_DIRECT_PATH_OFFERS {
            return empty;
        }
        self.offers += 1;
        let Ok(local) = socket.local_addr() else {
            return empty;
        };
        // A host bound to one loopback or specific address has nothing else to offer.
        if !local.ip().is_unspecified() {
            return empty;
        }
        let client: Vec<SocketAddr> = offer
            .candidates
            .into_iter()
            .filter(|address| usable(address.ip()) && address.port() != 0)
            .collect();
        if client.is_empty() {
            return empty;
        }
        if !punch_keeps_socket_reachable(&client) {
            tracing::warn!(
                candidates = client.len(),
                "a network filter rejects UDP to the client's addresses; media stays on the tunnel"
            );
            return empty;
        }
        punch(socket, &client);
        self.token = Some(offer.token);
        self.client_ips = client.iter().map(SocketAddr::ip).collect();
        self.offered_at = Some(now);
        self.echo = echo;
        self.echo_routes.clear();
        self.answer = Some(PendingAnswer {
            token: offer.token,
            port: local.port(),
            client,
            transaction: stun_transaction_id(),
            servers: None,
            deadline: now + STUN_WAIT,
        });
        None
    }

    /// The answer to the accepted offer once it is ready: asks the STUN servers `stun` names
    /// (`None` while they still resolve, empty when reflexive candidates are off) and returns
    /// the host's interface addresses, plus its public address when a reply arrived before
    /// [`STUN_WAIT`]. Punches the client's addresses again as the answer leaves, because the
    /// client starts probing only once it has it.
    pub(super) fn poll_answer(
        &mut self,
        socket: &UdpSocket,
        routes: &mut UdpRecoveryRoutes,
        stun: impl FnOnce() -> Option<Vec<SocketAddr>>,
        now: Instant,
    ) -> io::Result<Option<DirectPathCandidates>> {
        let Some(pending) = self.answer.as_mut() else {
            return Ok(None);
        };
        if pending.servers.is_none() {
            if let Some(servers) = stun() {
                let request = stun_request(pending.transaction);
                for server in &servers {
                    let _ = socket.send_to(&request, server);
                }
                pending.servers = Some(servers);
            }
        }
        let mut reflexive = None;
        let mut disabled = false;
        if let Some(servers) = &pending.servers {
            disabled = servers.is_empty();
            let transaction = pending.transaction;
            if let Some((reply, _)) = routes.take_admission(socket, |from, bytes| {
                servers.contains(&from) && stun_mapped_address(bytes, transaction).is_some()
            })? {
                reflexive = stun_mapped_address(&reply, transaction);
            }
        }
        if reflexive.is_none() && !disabled && now < pending.deadline {
            return Ok(None);
        }
        let pending = self.answer.take().expect("checked above");
        punch(socket, &pending.client);
        let local = if ferryx_rd_net::direct_path::reflexive_only() {
            Vec::new()
        } else {
            ferryx_rd_net::direct_path::local_ipv4_candidates()
                .into_iter()
                .map(|ip| SocketAddr::new(IpAddr::V4(ip), pending.port))
                .collect()
        };
        self.local_ips = local.iter().map(SocketAddr::ip).collect();
        self.candidates = ferryx_rd_net::direct_path::with_reflexive(local, reflexive);
        self.echo_routes = self
            .candidates
            .iter()
            .map(|_| EchoRoute::default())
            .collect();
        Ok(Some(DirectPathCandidates {
            token: pending.token,
            candidates: self.candidates.clone(),
        }))
    }

    /// Whether an accepted offer still waits for its answer.
    pub(super) fn answering(&self) -> bool {
        self.answer.is_some()
    }

    /// Whether probes for the current offer are still accepted.
    pub(super) fn pending(&self, now: Instant) -> bool {
        self.tunnel.is_none()
            && self.token.is_some()
            && self
                .offered_at
                .is_some_and(|at| now.duration_since(at) < DIRECT_PATH_WINDOW)
    }

    pub(super) fn client_ips(&self) -> &[IpAddr] {
        &self.client_ips
    }

    /// The host candidate index an authenticated datagram names, when it is this attempt's probe
    /// from a client without the echo.
    pub(super) fn accept_probe(&self, packet_type: PacketType, payload: &[u8]) -> Option<u8> {
        if self.echo || packet_type != PacketType::Ping {
            return None;
        }
        let probe = DirectPathProbe::decode(payload).ok()?;
        (Some(probe.token) == self.token).then_some(probe.candidate_index)
    }

    /// The reply owed to an authenticated datagram from `from`, when it is an echo request for
    /// the current offer from an offered client IP within the candidate's rate limit. Remembers
    /// `from` as the address that candidate is reached from.
    pub(super) fn answer_echo(
        &mut self,
        from: SocketAddr,
        packet_type: PacketType,
        payload: &[u8],
        now: Instant,
    ) -> Option<DirectPathEchoReply> {
        if !self.echo || packet_type != PacketType::Ping || !self.client_ips.contains(&from.ip()) {
            return None;
        }
        let request = DirectPathEchoRequest::decode(payload).ok()?;
        if Some(request.token) != self.token {
            return None;
        }
        let route = self
            .echo_routes
            .get_mut(usize::from(request.candidate_index))?;
        route.peer = Some(from);
        while route
            .replies
            .front()
            .is_some_and(|sent| now.duration_since(*sent) >= ECHO_RATE_WINDOW)
        {
            route.replies.pop_front();
        }
        if route.replies.len() >= ECHO_REPLIES_PER_WINDOW {
            return None;
        }
        route.replies.push_back(now);
        Some(DirectPathEchoReply {
            nonce: request.nonce,
        })
    }

    /// Where media goes when the client chooses `candidate_index`: the address its echo requests
    /// last came from. `None` without the echo, for another token, while already direct and for
    /// a candidate no request named.
    pub(super) fn chosen(&self, token: u64, candidate_index: u8) -> Option<SocketAddr> {
        if !self.echo || self.tunnel.is_some() || self.token != Some(token) {
            return None;
        }
        self.echo_routes.get(usize::from(candidate_index))?.peer
    }

    /// Whether the client can receive what this socket sends to `peer`, the sender of an accepted
    /// probe of candidate `index`. The client takes media only from the address it probed, while
    /// this socket is bound to every interface and its datagrams leave from the address the route
    /// to `peer` picks. The two differ when another of this machine's addresses reaches `peer`
    /// (two interfaces on one network), or when NAT rewrote the probe's source. A candidate that
    /// is not one of this machine's addresses is mapped back by the NAT that owns it.
    pub(super) fn replies_from_candidate(&self, index: u8, peer: SocketAddr) -> bool {
        let Some(probed) = self.candidates.get(usize::from(index)).map(SocketAddr::ip) else {
            return false;
        };
        !self.local_ips.contains(&probed) || reply_source(peer) == Some(probed)
    }

    /// Media moved from `tunnel` to the direct path; returns the token to report.
    pub(super) fn switched(&mut self, tunnel: SocketAddr) -> u64 {
        self.tunnel = Some(tunnel);
        self.token.expect("switch follows an accepted offer")
    }

    /// The tunnel endpoint to return to when the client gives up on `token`. A session returns
    /// at most once per offer and makes no further attempt with that token.
    pub(super) fn revert(&mut self, token: u64) -> Option<SocketAddr> {
        if self.token != Some(token) {
            return None;
        }
        self.token = None;
        self.client_ips.clear();
        self.answer = None;
        self.echo_routes.clear();
        self.candidates.clear();
        self.local_ips.clear();
        self.tunnel.take()
    }

    pub(super) fn tunnel(&self) -> Option<SocketAddr> {
        self.tunnel
    }
}

/// The source address the route to `peer` gives a socket bound to every interface.
fn reply_source(peer: SocketAddr) -> Option<IpAddr> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.connect(peer).ok()?;
    socket.local_addr().ok().map(|address| address.ip())
}

fn punch(socket: &UdpSocket, client: &[SocketAddr]) {
    for _ in 0..PUNCH_ROUNDS {
        for address in client {
            // Best effort: an unreachable address only means that candidate fails.
            let _ = socket.send_to(DIRECT_PATH_PUNCH, address);
        }
    }
}

/// Whether a socket that punched `client` still receives datagrams from a new loopback peer.
///
/// A macOS network extension that rejects a new outbound UDP flow (measured: GlobalProtect's
/// content filter on a corporate Mac) leaves the sending socket refusing every peer that writes
/// to it afterwards. The media socket's tunnel peer is the loopback gateway bridge, which opens a
/// new socket per stream, so punching from the media socket there refused the bridge's first
/// datagram and ended each stream. The check punches from a throwaway socket instead, waits out
/// the filter's verdict, then sends that socket a datagram from a fresh loopback socket.
fn punch_keeps_socket_reachable(client: &[SocketAddr]) -> bool {
    let check = || -> io::Result<bool> {
        let probe = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
        let port = probe.local_addr()?.port();
        punch(&probe, client);
        let mut buffer = [0_u8; 64];
        // A rejection surfaces here as an error; a socket nobody answers waits the bound out.
        probe.set_read_timeout(Some(FILTER_VERDICT_WAIT))?;
        let _ = probe.recv_from(&mut buffer);
        let peer = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
        let peer_address = peer.local_addr()?;
        peer.send_to(&[0], (Ipv4Addr::LOCALHOST, port))?;
        probe.set_read_timeout(Some(LOOPBACK_WAIT))?;
        let deadline = Instant::now() + LOOPBACK_WAIT;
        while Instant::now() < deadline {
            match probe.recv_from(&mut buffer) {
                Ok((_, from)) if from == peer_address => return Ok(true),
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    return Ok(false)
                }
                // A client's reply or the ICMP feedback for a punch: keep waiting.
                Ok(_) | Err(_) => {}
            }
        }
        Ok(false)
    };
    check().unwrap_or(false)
}

fn usable(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            !ip.is_loopback()
                && !ip.is_unspecified()
                && !ip.is_broadcast()
                && !ip.is_multicast()
                && !ip.is_link_local()
        }
        IpAddr::V6(ip) => !ip.is_loopback() && !ip.is_unspecified() && !ip.is_multicast(),
    }
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use super::*;

    fn offer(token: u64, candidates: &[&str]) -> DirectPathCandidates {
        DirectPathCandidates {
            token,
            candidates: candidates.iter().map(|c| c.parse().unwrap()).collect(),
        }
    }

    /// A STUN server answering every binding request with `mapped`.
    fn fake_stun(mapped: SocketAddr) -> SocketAddr {
        let server = UdpSocket::bind("127.0.0.1:0").unwrap();
        let address = server.local_addr().unwrap();
        std::thread::spawn(move || {
            let mut buffer = [0_u8; 512];
            while let Ok((length, from)) = server.recv_from(&mut buffer) {
                if length < 20 {
                    continue;
                }
                let SocketAddr::V4(mapped) = mapped else {
                    unreachable!()
                };
                let cookie = 0x2112_a442_u32;
                let mut response = vec![0x01, 0x01, 0, 12];
                response.extend_from_slice(&cookie.to_be_bytes());
                response.extend_from_slice(&buffer[8..20]);
                response.extend_from_slice(&[0x00, 0x20, 0, 8, 0, 1]);
                response.extend_from_slice(&(mapped.port() ^ (cookie >> 16) as u16).to_be_bytes());
                response.extend_from_slice(&(u32::from(*mapped.ip()) ^ cookie).to_be_bytes());
                let _ = server.send_to(&response, from);
            }
        });
        address
    }

    fn host_socket() -> UdpSocket {
        let host = UdpSocket::bind("0.0.0.0:0").unwrap();
        host.set_nonblocking(true).unwrap();
        host
    }

    /// Polls until the answer is ready, as the session loop does every few milliseconds.
    fn answer(
        direct: &mut DirectPathHost,
        host: &UdpSocket,
        routes: &mut UdpRecoveryRoutes,
        stun: Option<Vec<SocketAddr>>,
    ) -> DirectPathCandidates {
        let started = Instant::now();
        loop {
            let stun = stun.clone();
            if let Some(answer) = direct
                .poll_answer(host, routes, move || stun, Instant::now())
                .unwrap()
            {
                return answer;
            }
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "answer is bounded"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn loopback_bound_host_offers_nothing_and_punches_nothing() {
        let host = UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut direct = DirectPathHost::default();
        let answer = direct.offer(offer(7, &["127.0.0.1:9"]), &host, Instant::now(), false);
        assert!(answer.unwrap().candidates.is_empty());
        assert!(!direct.pending(Instant::now()));
    }

    #[test]
    fn punches_offered_addresses_and_accepts_only_this_token() {
        let host = host_socket();
        // The client socket listens on every interface; its offered address is a real local
        // address when one exists, and the punch must reach it.
        let client = UdpSocket::bind("0.0.0.0:0").unwrap();
        client
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let Some(ip) = crate::session::self_deliverable_ipv4_candidates()
            .into_iter()
            .next()
        else {
            eprintln!("skipped: no interface address delivers this process its own datagrams (host firewall)");
            return;
        };
        let client_address = SocketAddr::new(IpAddr::V4(ip), client.local_addr().unwrap().port());
        let mut direct = DirectPathHost::default();
        let mut routes = UdpRecoveryRoutes::default();
        let now = Instant::now();
        let staged = direct.offer(
            DirectPathCandidates {
                token: 42,
                candidates: vec![client_address, "127.0.0.1:1".parse().unwrap()],
            },
            &host,
            now,
            false,
        );
        assert!(staged.is_none(), "an accepted offer is answered later");
        let mut buffer = [0; 64];
        let (length, _) = client.recv_from(&mut buffer).unwrap();
        assert_eq!(&buffer[..length], DIRECT_PATH_PUNCH);
        assert_eq!(
            direct.client_ips(),
            &[IpAddr::V4(ip)],
            "loopback offers are dropped"
        );
        assert!(direct.pending(now));
        assert!(!direct.pending(now + DIRECT_PATH_WINDOW));

        // Reflexive candidates off: the answer goes out at once with interface addresses.
        let answer = answer(&mut direct, &host, &mut routes, Some(Vec::new()));
        assert_eq!(answer.token, 42);
        assert!(!answer.candidates.is_empty());
        assert!(answer
            .candidates
            .iter()
            .all(|c| c.port() == host.local_addr().unwrap().port()));

        let probe = DirectPathProbe {
            token: 42,
            candidate_index: 1,
        }
        .encode()
        .unwrap();
        assert_eq!(direct.accept_probe(PacketType::Ping, &probe), Some(1));
        assert_eq!(direct.accept_probe(PacketType::Control, &probe), None);
        let other = DirectPathProbe {
            token: 41,
            candidate_index: 1,
        }
        .encode()
        .unwrap();
        assert_eq!(direct.accept_probe(PacketType::Ping, &other), None);
        assert_eq!(direct.accept_probe(PacketType::Ping, &[]), None);

        let tunnel: SocketAddr = "127.0.0.1:5000".parse().unwrap();
        assert_eq!(direct.switched(tunnel), 42);
        assert!(!direct.pending(now), "no second switch while direct");
        assert_eq!(direct.revert(41), None);
        assert_eq!(direct.revert(42), Some(tunnel));
        assert_eq!(direct.tunnel(), None);
        assert!(!direct.pending(now));
    }

    #[test]
    fn a_probe_is_usable_only_when_replies_leave_from_the_probed_address() {
        let candidates: Vec<SocketAddr> = ["10.255.0.1:9", "127.0.0.1:9", "198.51.100.20:61000"]
            .iter()
            .map(|c| c.parse().unwrap())
            .collect();
        let direct = DirectPathHost {
            local_ips: candidates[..2].iter().map(SocketAddr::ip).collect(),
            candidates,
            ..DirectPathHost::default()
        };
        // The route to a loopback peer always leaves from the loopback address.
        let peer: SocketAddr = "127.0.0.1:5000".parse().unwrap();
        assert!(
            !direct.replies_from_candidate(0, peer),
            "another local address"
        );
        assert!(direct.replies_from_candidate(1, peer), "the probed address");
        assert!(direct.replies_from_candidate(2, peer), "mapped back by NAT");
        assert!(!direct.replies_from_candidate(3, peer), "never answered");
    }

    #[test]
    fn answer_carries_the_public_address_stun_reports() {
        let host = host_socket();
        let public: SocketAddr = "198.51.100.20:61000".parse().unwrap();
        let stun = fake_stun(public);
        let mut routes = UdpRecoveryRoutes::default();
        // Another session's datagram waiting in the shared inbox must survive.
        let foreign: SocketAddr = "127.0.0.1:7".parse().unwrap();
        routes.admission.push_back((foreign, vec![1, 2, 3]));
        let mut direct = DirectPathHost::default();
        assert!(direct
            .offer(
                offer(9, &["203.0.113.50:40000"]),
                &host,
                Instant::now(),
                false,
            )
            .is_none());
        let answer = answer(&mut direct, &host, &mut routes, Some(vec![stun]));
        assert_eq!(answer.token, 9);
        assert_eq!(answer.candidates.last(), Some(&public));
        assert_eq!(
            answer.candidates.iter().filter(|c| **c == public).count(),
            1
        );
        assert_eq!(
            direct.client_ips(),
            &["203.0.113.50".parse::<IpAddr>().unwrap()]
        );
        assert_eq!(routes.admission.len(), 1);
        assert_eq!(routes.admission[0], (foreign, vec![1, 2, 3]));
    }

    #[test]
    fn silent_stun_delays_the_answer_by_at_most_the_wait() {
        let host = host_socket();
        let silent = UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut routes = UdpRecoveryRoutes::default();
        let mut direct = DirectPathHost::default();
        let offered = Instant::now();
        assert!(direct
            .offer(offer(3, &["203.0.113.50:40000"]), &host, offered, false)
            .is_none());
        let servers = Some(vec![silent.local_addr().unwrap()]);
        let early = direct
            .poll_answer(&host, &mut routes, || servers.clone(), offered)
            .unwrap();
        assert!(early.is_none(), "waits for the STUN reply");
        // Servers still resolving: nothing is sent and the wait still bounds the answer.
        let mut resolving = DirectPathHost::default();
        resolving.offer(offer(4, &["203.0.113.50:40000"]), &host, offered, false);
        assert!(resolving
            .poll_answer(&host, &mut routes, || None, offered)
            .unwrap()
            .is_none());
        let late = offered + STUN_WAIT;
        let answer = direct
            .poll_answer(&host, &mut routes, || unreachable!("asked once"), late)
            .unwrap()
            .unwrap();
        assert_eq!(answer.token, 3);
        assert!(answer.candidates.iter().all(|c| !c.ip().is_loopback()));
        assert!(resolving
            .poll_answer(&host, &mut routes, || None, late)
            .unwrap()
            .is_some());
        assert!(
            direct
                .poll_answer(&host, &mut routes, || None, late)
                .unwrap()
                .is_none(),
            "answered once"
        );
    }

    #[test]
    fn punch_check_passes_when_the_punching_socket_stays_reachable() {
        let client = UdpSocket::bind("127.0.0.1:0").unwrap();
        let address = client.local_addr().unwrap();
        assert!(punch_keeps_socket_reachable(&[address]));
        let mut buffer = [0; 64];
        client
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let (length, _) = client.recv_from(&mut buffer).unwrap();
        assert_eq!(
            &buffer[..length],
            DIRECT_PATH_PUNCH,
            "the check punches the client"
        );
    }

    #[test]
    fn offers_are_bounded() {
        let host = host_socket();
        let mut direct = DirectPathHost::default();
        for token in 0..u64::from(MAX_DIRECT_PATH_OFFERS) {
            direct.offer(
                offer(token, &["10.255.255.1:9"]),
                &host,
                Instant::now(),
                false,
            );
        }
        let late = direct.offer(offer(99, &["10.255.255.1:9"]), &host, Instant::now(), false);
        assert!(late.unwrap().candidates.is_empty());
        assert_ne!(direct.token, Some(99));
    }

    /// An accepted offer from a loopback client with two offered host candidates, as the session
    /// holds it once answered (`offer` itself drops loopback addresses).
    fn armed(echo: bool, now: Instant) -> DirectPathHost {
        DirectPathHost {
            token: Some(7),
            client_ips: vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
            offered_at: Some(now),
            echo,
            echo_routes: vec![EchoRoute::default(), EchoRoute::default()],
            candidates: vec!["127.0.0.1:9".parse().unwrap(); 2],
            ..DirectPathHost::default()
        }
    }

    fn request(token: u64, candidate_index: u8, nonce: u8) -> Vec<u8> {
        DirectPathEchoRequest {
            token,
            candidate_index,
            nonce: [nonce; 16],
        }
        .encode()
    }

    fn probe() -> Vec<u8> {
        DirectPathProbe {
            token: 7,
            candidate_index: 1,
        }
        .encode()
        .unwrap()
    }

    #[test]
    fn echo_needs_both_peers_to_advertise_it_with_the_upgrade() {
        let both = Capabilities::DIRECT_PATH | Capabilities::DIRECT_PATH_ECHO;
        assert!(echo_negotiated(both, both));
        assert!(!echo_negotiated(both, Capabilities::DIRECT_PATH));
        assert!(!echo_negotiated(Capabilities::DIRECT_PATH, both));
        assert!(!echo_negotiated(Capabilities::DIRECT_PATH_ECHO, both));
    }

    #[test]
    fn only_a_valid_echo_from_an_offered_ip_is_answered_and_can_be_chosen() {
        let now = Instant::now();
        let from: SocketAddr = "127.0.0.1:2000".parse().unwrap();
        let ping = PacketType::Ping;
        let mut without = armed(false, now);
        assert_eq!(
            without.answer_echo(from, ping, &request(7, 0, 1), now),
            None
        );
        assert_eq!(without.chosen(7, 0), None);

        let mut direct = armed(true, now);
        let stranger: SocketAddr = "10.0.0.9:2000".parse().unwrap();
        for (sender, packet_type, payload) in [
            (stranger, ping, request(7, 0, 1)),
            (from, PacketType::Control, request(7, 0, 1)),
            (from, ping, request(6, 0, 1)),
            (from, ping, request(7, 2, 1)),
            (from, ping, probe()),
        ] {
            assert_eq!(direct.answer_echo(sender, packet_type, &payload, now), None);
        }
        assert_eq!(direct.chosen(7, 0), None, "no request named this candidate");

        assert_eq!(
            direct.answer_echo(from, ping, &request(7, 0, 1), now),
            Some(DirectPathEchoReply { nonce: [1; 16] })
        );
        assert_eq!(direct.chosen(7, 0), Some(from));
        assert_eq!(direct.chosen(7, 1), None, "unprobed candidate");
        assert_eq!(direct.chosen(6, 0), None, "another token");
        let moved: SocketAddr = "127.0.0.1:2001".parse().unwrap();
        direct.answer_echo(moved, ping, &request(7, 0, 2), now);
        assert_eq!(direct.chosen(7, 0), Some(moved), "latest source");
        direct.switched("127.0.0.1:5000".parse().unwrap());
        assert_eq!(direct.chosen(7, 0), None, "already direct");
    }

    #[test]
    fn echo_replies_are_limited_to_ten_a_second_for_each_candidate() {
        let now = Instant::now();
        let from: SocketAddr = "127.0.0.1:2000".parse().unwrap();
        let mut direct = armed(true, now);
        let mut answered = |index, at| {
            direct
                .answer_echo(from, PacketType::Ping, &request(7, index, 1), at)
                .is_some()
        };
        for _ in 0..10 {
            assert!(answered(0, now));
        }
        assert!(!answered(0, now + Duration::from_millis(999)));
        assert!(answered(1, now + Duration::from_millis(999)));
        assert!(answered(0, now + Duration::from_secs(1)));
    }

    fn server(directory: &tempfile::TempDir) -> HostServer {
        let (consent, _) = mpsc::channel();
        let config = HostConfig {
            tcp_addr: "127.0.0.1:0".parse().unwrap(),
            udp_addr: "127.0.0.1:0".parse().unwrap(),
            bootstrap_pin: Some("12345678".into()),
            pairing_window: Duration::from_secs(5),
            pairing_store: PairingStore::new(directory.path().join("pairing.json")),
            host_name: "echo".into(),
            display: DisplayInfo {
                desktop_x: 0,
                desktop_y: 0,
                logical_width: 2,
                logical_height: 2,
                pixel_width: 2,
                pixel_height: 2,
                scale_factor_milli: 1000,
            },
            frames_per_second: 60,
            bitrate: 12_000_000,
            capture_audio: false,
            output_name: None,
            consent_sender: Some(consent),
            allow_input: Arc::new(AtomicBool::new(true)),
            allow_clipboard: Arc::new(AtomicBool::new(true)),
            allow_microphone: Arc::new(AtomicBool::new(false)),
            max_udp_payload_bytes: DEFAULT_MAX_UDP_PAYLOAD_BYTES,
        };
        HostServer::bind_synthetic(config, 1).unwrap()
    }

    /// A client media socket and both ends of the session's client-to-host cipher.
    fn client() -> (UdpSocket, DatagramCipher, DatagramCipher) {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let cipher =
            || DatagramCipher::derive(&[3; 32], &[4; 16], Direction::ClientToHost).unwrap();
        (socket, cipher(), cipher())
    }

    fn sealed(cipher: &mut DatagramCipher, sequence: u32, payload: &[u8]) -> Vec<u8> {
        let header = PacketHeader::new(PacketType::Ping, sequence, 0, 0);
        cipher.seal_datagram(&header, payload).unwrap()
    }

    /// Sends `datagram` and waits until the host's media socket holds it.
    fn deliver(server: &HostServer, client: &UdpSocket, datagram: &[u8]) {
        client
            .send_to(datagram, server.udp_addr().unwrap())
            .unwrap();
        server.udp_socket.set_nonblocking(false).unwrap();
        server
            .udp_socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        server.udp_socket.peek_from(&mut [0; 2048]).unwrap();
        server.udp_socket.set_nonblocking(true).unwrap();
    }

    fn reply(client: &UdpSocket) -> Vec<u8> {
        let mut buffer = [0; 128];
        let (length, _) = client.recv_from(&mut buffer).unwrap();
        buffer[..length].to_vec()
    }

    fn replied(nonce: u8) -> Vec<u8> {
        DirectPathEchoReply { nonce: [nonce; 16] }.encode()
    }

    #[test]
    fn echoes_never_move_media_and_a_replay_gets_no_second_reply() {
        let directory = tempfile::tempdir().unwrap();
        let server = server(&directory);
        let (client, mut send, mut receive) = client();
        let now = Instant::now();
        let mut direct = armed(true, now);
        let first = sealed(&mut send, 1, &request(7, 1, 1));
        let probed = sealed(&mut send, 2, &probe());
        let second = sealed(&mut send, 3, &request(7, 1, 2));
        for datagram in [&first, &first, &probed, &second] {
            deliver(&server, &client, datagram);
            let switch = server
                .discover_direct_path(&mut direct, &mut receive, now)
                .unwrap();
            assert_eq!(switch, None);
        }
        assert_eq!(reply(&client), replied(1));
        assert_eq!(reply(&client), replied(2), "the replay got no reply");
        assert_eq!(direct.chosen(7, 1), Some(client.local_addr().unwrap()));
    }

    #[test]
    fn a_client_without_the_echo_still_switches_on_its_probe() {
        let directory = tempfile::tempdir().unwrap();
        let server = server(&directory);
        let (client, mut send, mut receive) = client();
        let now = Instant::now();
        let mut direct = armed(false, now);
        deliver(&server, &client, &sealed(&mut send, 1, &probe()));
        let switch = server
            .discover_direct_path(&mut direct, &mut receive, now)
            .unwrap();
        assert_eq!(switch, Some((client.local_addr().unwrap(), 1)));
    }

    #[test]
    fn echoes_from_the_registered_direct_peer_are_answered_after_the_switch() {
        let directory = tempfile::tempdir().unwrap();
        let server = server(&directory);
        let (client, mut send, mut receive) = client();
        let mut direct = armed(true, Instant::now());
        direct.switched("127.0.0.1:5000".parse().unwrap());
        let peer = client.local_addr().unwrap();
        server.udp_recovery.lock().unwrap().register(peer);
        deliver(&server, &client, &sealed(&mut send, 1, &request(7, 0, 9)));
        server
            .receive_udp_datagrams(peer, &mut receive, None, None, Some(&mut direct), None)
            .unwrap();
        assert_eq!(reply(&client), replied(9));
    }
}
