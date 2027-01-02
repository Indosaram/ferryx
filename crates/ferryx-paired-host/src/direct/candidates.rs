//! v2 direct candidates (D1.2): gathering host (LAN) and server-reflexive (STUN) addresses for
//! one IPv4 and one IPv6 UDP socket, their canonical order, and the punch plus pinned QUIC
//! handshake raced across every candidate pair. Both the desktop client (`direct_connect`) and
//! the host (`remote::direct_host_task`) use it, so the two ends agree on every rule.
use super::cert::EphemeralCert;
use super::punch::{canonical_addr, execute_nonce_punch_any};
use super::quic::create_quic_endpoint;
use super::stun::{discover_public_endpoint_v6, probe_nat_mapping, resolve_stun_names, NatClass};
use std::net::{IpAddr, Ipv6Addr, SocketAddr, SocketAddrV4};
use std::time::Duration;
use tokio::net::UdpSocket;

/// Most candidates one side may publish in a v2 offer or answer.
pub const MAX_DIRECT_CANDIDATES: usize = 8;
/// Budget for DNS, STUN and interface enumeration on each side of a v2 negotiation.
pub const CANDIDATE_GATHER_BUDGET: Duration = Duration::from_millis(1000);
/// Once an IPv4 reflexive endpoint is known, give IPv6 STUN a short grace window so an
/// IPv6-blackholed network cannot burn the full candidate gathering budget.
const V6_REFLEXIVE_GRACE: Duration = Duration::from_millis(100);

/// Wire order of candidates: IPv4 before IPv6, then address octets, then port.
fn candidate_order(addr: &SocketAddr) -> (u8, [u8; 16], u16) {
    match addr {
        SocketAddr::V4(v4) => {
            let mut octets = [0u8; 16];
            octets[..4].copy_from_slice(&v4.ip().octets());
            (4, octets, v4.port())
        }
        SocketAddr::V6(v6) => (6, v6.ip().octets(), v6.port()),
    }
}

/// Sorts into wire order and drops duplicates.
pub fn sort_candidates(candidates: &mut Vec<SocketAddr>) {
    candidates.sort_by_key(candidate_order);
    candidates.dedup();
}

/// Whether a signed candidate may be dialled. Loopback stays allowed (two endpoints on one
/// machine), exactly as v1's `endpoint_is_routable` allows `127.0.0.1`.
pub fn candidate_is_routable(addr: &SocketAddr) -> bool {
    match addr {
        SocketAddr::V4(v4) => crate::direct_wire::endpoint_is_routable(*v4),
        SocketAddr::V6(v6) => {
            let ip = v6.ip();
            v6.port() != 0
                && v6.scope_id() == 0
                && v6.flowinfo() == 0
                && !ip.is_unspecified()
                && !ip.is_multicast()
                && ip.to_ipv4_mapped().is_none()
        }
    }
}

/// Whether a local interface address is worth publishing as a host candidate: no loopback,
/// link-local or multicast (D1.2), and nothing a peer could never route to. The WebRTC host
/// (`remote::webrtc_direct`) binds its ICE sockets by the same rule.
pub fn is_host_candidate_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            !v4.is_loopback()
                && !v4.is_link_local()
                && !v4.is_multicast()
                && !v4.is_unspecified()
                && !v4.is_broadcast()
        }
        IpAddr::V6(v6) => {
            !v6.is_loopback()
                && !v6.is_multicast()
                && !v6.is_unspecified()
                && !v6.is_unicast_link_local()
                && v6.to_ipv4_mapped().is_none()
        }
    }
}

/// Builds the published list: server-reflexive candidates first, then host candidates, so the
/// [`MAX_DIRECT_CANDIDATES`] cut keeps the NAT-facing addresses; then wire order.
pub fn assemble_candidates(
    reflexive: &[SocketAddr],
    interface_ips: &[IpAddr],
    v4_port: Option<u16>,
    v6_port: Option<u16>,
) -> Vec<SocketAddr> {
    let mut ordered: Vec<SocketAddr> = reflexive.to_vec();
    for ip in interface_ips
        .iter()
        .copied()
        .filter(|ip| is_host_candidate_ip(*ip))
    {
        let port = if ip.is_ipv4() { v4_port } else { v6_port };
        if let Some(port) = port {
            ordered.push(SocketAddr::new(ip, port));
        }
    }
    let mut out: Vec<SocketAddr> = Vec::with_capacity(MAX_DIRECT_CANDIDATES);
    for candidate in ordered {
        if out.len() == MAX_DIRECT_CANDIDATES {
            break;
        }
        if candidate_is_routable(&candidate) && !out.contains(&candidate) {
            out.push(candidate);
        }
    }
    sort_candidates(&mut out);
    out
}

/// Binds the optional IPv6 socket. `None` on a host without IPv6; v2 then publishes IPv4 only.
pub async fn bind_v6_socket() -> Option<UdpSocket> {
    match UdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0)).await {
        Ok(socket) => {
            ferryx_remote_core::tcp_keepalive::configure_udp_socket_buffers(&socket);
            Some(socket)
        }
        Err(error) => {
            tracing::debug!(
                "direct: no IPv6 UDP socket ({error}); publishing IPv4 candidates only"
            );
            None
        }
    }
}

/// What one side publishes in a v2 offer or answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatheredCandidates {
    pub candidates: Vec<SocketAddr>,
    /// The IPv4 server-reflexive address, if any STUN server answered (the v1 endpoint).
    pub reflexive_v4: Option<SocketAddrV4>,
    /// This side's NAT class from the same IPv4 socket (D1.14).
    pub nat_class: NatClass,
}

/// Gathers candidates for `v4` (and `v6` when bound) within `budget`: the IPv4 mapped address
/// from every STUN server (which also classifies the NAT, D1.14), the IPv6 mapped address, and
/// the local interface addresses. Every step is optional; the result may be empty.
pub async fn gather_candidates(
    v4: &UdpSocket,
    v6: Option<&UdpSocket>,
    stun_servers: &[String],
    budget: Duration,
) -> GatheredCandidates {
    let deadline = tokio::time::Instant::now() + budget;
    let stun_work = async {
        let resolved = resolve_stun_names(stun_servers, deadline).await;
        // One server address per name and family, as `diagnose_nat` does, so two answers compare
        // two different servers.
        let v4_servers: Vec<SocketAddr> = resolved
            .iter()
            .filter_map(|addrs| addrs.iter().copied().find(SocketAddr::is_ipv4))
            .collect();
        let v6_servers: Vec<SocketAddr> = resolved
            .iter()
            .filter_map(|addrs| addrs.iter().copied().find(SocketAddr::is_ipv6))
            .collect();

        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return (Vec::new(), None);
        }
        let (v4_done_tx, mut v4_done_rx) = tokio::sync::oneshot::channel::<bool>();
        let mapped_v4 = async move {
            let mapped = probe_nat_mapping(v4, &v4_servers, remaining).await;
            let _ = v4_done_tx.send(mapped.iter().any(Option::is_some));
            mapped
        };
        let reflexive_v6 = async {
            match v6 {
                Some(socket) if !v6_servers.is_empty() => {
                    let v6_call = discover_public_endpoint_v6(socket, &v6_servers);
                    tokio::pin!(v6_call);
                    tokio::select! {
                        res = tokio::time::timeout_at(deadline, &mut v6_call) => {
                            res.ok().and_then(Result::ok)
                        }
                        has_v4 = &mut v4_done_rx => {
                            let wait_until = if matches!(has_v4, Ok(true)) {
                                deadline.min(tokio::time::Instant::now() + V6_REFLEXIVE_GRACE)
                            } else {
                                deadline
                            };
                            tokio::time::timeout_at(wait_until, &mut v6_call)
                                .await
                                .ok()
                                .and_then(Result::ok)
                        }
                    }
                }
                _ => None,
            }
        };
        tokio::join!(mapped_v4, reflexive_v6)
    };
    // Enumerate local interfaces concurrently with STUN DNS/probing under the same deadline so a
    // slow or offline DNS resolver cannot starve LAN/Tailscale host candidates.
    let ((mapped_v4, reflexive_v6), interface_ips) =
        tokio::join!(stun_work, list_interface_ips(deadline));

    let reflexive_v4 = mapped_v4.iter().flatten().next().copied();
    let nat_class = NatClass::from_mapped(&mapped_v4);
    let mut reflexive: Vec<SocketAddr> = reflexive_v4.map(SocketAddr::V4).into_iter().collect();
    reflexive.extend(reflexive_v6.map(SocketAddr::V6));
    let port = |socket: Option<&UdpSocket>| {
        socket
            .and_then(|socket| socket.local_addr().ok())
            .map(|addr| addr.port())
    };
    GatheredCandidates {
        candidates: assemble_candidates(&reflexive, &interface_ips, port(Some(v4)), port(v6)),
        reflexive_v4,
        nat_class,
    }
}

/// This machine's interface addresses, listed on a blocking worker; empty when the listing fails
/// or misses `deadline`. Unfiltered: callers keep what [`is_host_candidate_ip`] accepts.
pub async fn list_interface_ips(deadline: tokio::time::Instant) -> Vec<IpAddr> {
    let listed = ferryx_foundation::blocking::run_blocking(|| {
        Ok(if_addrs::get_if_addrs()
            .map(|interfaces| interfaces.iter().map(if_addrs::Interface::ip).collect())
            .unwrap_or_else(|error| {
                tracing::debug!("direct: interface enumeration failed: {error}");
                Vec::new()
            }))
    });
    tokio::time::timeout_at(deadline, listed)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default()
}

/// Which end of the pinned QUIC handshake this side runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandshakeSide {
    /// Dials the punched peer address with this server name.
    Client(&'static str),
    /// Accepts the first handshake from any address in the peer's signed candidate set.
    Server,
}

/// The per-negotiation inputs of [`punch_and_handshake`].
pub struct HandshakePlan<'a> {
    pub cert: &'a EphemeralCert,
    pub peer_cert_der: &'a [u8],
    pub local_nonce: [u8; 32],
    pub peer_nonce: [u8; 32],
    pub punch_budget: Duration,
    pub side: HandshakeSide,
}

/// Punches every candidate pair and runs the pinned QUIC handshake (D1.2). Each socket punches
/// the peer candidates of its own address family; the first family whose handshake completes
/// wins and the others are dropped with their endpoints. ALPN and certificate pinning are those
/// of [`create_quic_endpoint`]. The caller bounds the whole race.
pub async fn punch_and_handshake(
    sockets: Vec<UdpSocket>,
    peers: &[SocketAddr],
    plan: HandshakePlan<'_>,
) -> Result<(quinn::Connection, quinn::Endpoint), String> {
    let HandshakePlan {
        cert,
        peer_cert_der,
        local_nonce,
        peer_nonce,
        punch_budget,
        side,
    } = plan;
    let allowed: Vec<SocketAddr> = peers.iter().copied().map(canonical_addr).collect();
    let mut races = Vec::new();
    for socket in sockets {
        let Ok(local) = socket.local_addr() else {
            continue;
        };
        let family: Vec<SocketAddr> = peers
            .iter()
            .copied()
            .filter(|peer| peer.is_ipv6() == local.is_ipv6())
            .collect();
        if family.is_empty() {
            continue;
        }
        let allowed = &allowed;
        races.push(Box::pin(async move {
            let winner =
                execute_nonce_punch_any(&socket, &family, local_nonce, peer_nonce, punch_budget)
                    .await
                    .map_err(|error| format!("punch failed: {error}"))?;
            let std_socket = socket.into_std().map_err(|error| error.to_string())?;
            let endpoint = create_quic_endpoint(
                std_socket,
                cert,
                peer_cert_der,
                side == HandshakeSide::Server,
            )
            .map_err(|error| error.to_string())?;
            let connection = match side {
                HandshakeSide::Client(server_name) => endpoint
                    .connect(winner, server_name)
                    .map_err(|error| error.to_string())?
                    .await
                    .map_err(|error| error.to_string())?,
                HandshakeSide::Server => loop {
                    let incoming = endpoint
                        .accept()
                        .await
                        .ok_or_else(|| "QUIC endpoint closed".to_owned())?;
                    if !allowed.contains(&canonical_addr(incoming.remote_address())) {
                        incoming.refuse();
                        continue;
                    }
                    break incoming.await.map_err(|error| error.to_string())?;
                },
            };
            Ok::<_, String>((connection, endpoint))
        }));
    }
    if races.is_empty() {
        return Err("no candidate shares an address family with this side".to_owned());
    }
    futures_util::future::select_ok(races)
        .await
        .map(|(won, _losers)| won)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assembled_candidates_keep_reflexive_first_then_sort_and_cap() {
        let reflexive: Vec<SocketAddr> = vec![
            "203.0.113.7:40000".parse().unwrap(),
            "[2001:db8::7]:40001".parse().unwrap(),
        ];
        let mut interfaces: Vec<IpAddr> = vec![
            "127.0.0.1".parse().unwrap(),
            "169.254.1.1".parse().unwrap(),
            "fe80::1".parse().unwrap(),
            "::1".parse().unwrap(),
            "192.168.1.20".parse().unwrap(),
            "2001:db8::20".parse().unwrap(),
        ];
        let out = assemble_candidates(&reflexive, &interfaces, Some(5000), Some(6000));
        let expected: Vec<SocketAddr> = vec![
            "192.168.1.20:5000".parse().unwrap(),
            "203.0.113.7:40000".parse().unwrap(),
            "[2001:db8::7]:40001".parse().unwrap(),
            "[2001:db8::20]:6000".parse().unwrap(),
        ];
        assert_eq!(out, expected, "loopback and link-local are never published");

        // Many interfaces: the cap keeps the reflexive candidates.
        interfaces = (1..=20).map(|n| IpAddr::from([10, 0, 0, n])).collect();
        let out = assemble_candidates(&reflexive, &interfaces, Some(5000), None);
        assert_eq!(out.len(), MAX_DIRECT_CANDIDATES);
        for addr in &reflexive {
            assert!(out.contains(addr), "{addr} kept under the cap");
        }
        // No IPv6 socket: no IPv6 host candidates, but the reflexive v6 stays as given.
        assert!(out
            .iter()
            .all(|addr| addr.is_ipv4() || reflexive.contains(addr)));
    }

    #[tokio::test]
    async fn gather_candidates_respects_single_budget_with_silent_stun_servers() {
        let silent_1 = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let silent_2 = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let stun_servers = vec![
            silent_1.local_addr().unwrap().to_string(),
            silent_2.local_addr().unwrap().to_string(),
        ];
        let v4 = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let budget = Duration::from_millis(120);
        let started = std::time::Instant::now();
        let gathered = gather_candidates(&v4, None, &stun_servers, budget).await;
        let elapsed = started.elapsed();

        assert_eq!(gathered.reflexive_v4, None);
        assert_eq!(gathered.nat_class, NatClass::Unknown);
        assert!(
            elapsed < budget * 3,
            "gather_candidates must share one budget deadline, took {elapsed:?}"
        );
    }
}
