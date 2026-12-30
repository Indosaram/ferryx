use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::time::Duration;
use thiserror::Error;
use tokio::net::UdpSocket;

pub const STUN_MAGIC_COOKIE: u32 = 0x2112_a442;
pub const STUN_MAGIC_COOKIE_UPPER_16: u16 = 0x2112;
pub const STUN_BINDING_REQUEST: u16 = 0x0001;
pub const STUN_BINDING_RESPONSE: u16 = 0x0101;
pub const STUN_ATTR_MAPPED_ADDRESS: u16 = 0x0001;
pub const STUN_ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;

#[derive(Debug, Error)]
pub enum StunError {
    #[error("I/O error during STUN exchange: {0}")]
    Io(#[from] std::io::Error),
    #[error("STUN transaction timed out")]
    Timeout,
    #[error("No STUN servers responded")]
    NoServersResponded,
    #[error("Invalid STUN packet format: {0}")]
    InvalidPacket(&'static str),
    #[error("Non-IPv4 address returned by STUN server")]
    NonIpv4Address,
    #[error("No mapped address attribute found in STUN response")]
    AddressNotFound,
}

/// How a NAT maps one local UDP socket, judged from the full `ip:port` two STUN servers saw.
///
/// The wire form (`directNatClass` in capabilities, `natClass` in v2 offers) is snake_case. A
/// missing or unrecognised value reads as [`NatClass::Unknown`], which never skips a punch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NatClass {
    /// Every server saw the same `ip:port`: a punch to the published endpoint can land.
    EndpointIndependent,
    /// The servers saw a different port or a different IP (per-destination mapping, or a
    /// multi-egress network): the published endpoint is not the one a peer will see.
    EndpointDependent,
    /// Fewer than two answers.
    #[default]
    #[serde(other)]
    Unknown,
}

impl NatClass {
    /// Classifies one socket from the mapped addresses of each server, in server order (`None`
    /// for a server that did not answer).
    pub fn from_mapped(mapped: &[Option<SocketAddrV4>]) -> Self {
        let answers: Vec<SocketAddrV4> = mapped.iter().flatten().copied().collect();
        if answers.len() < 2 {
            return Self::Unknown;
        }
        if answers.iter().any(|addr| *addr != answers[0]) {
            return Self::EndpointDependent;
        }
        if answers.len() < mapped.len() {
            return Self::Unknown;
        }
        Self::EndpointIndependent
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::EndpointIndependent => "endpoint_independent",
            Self::EndpointDependent => "endpoint_dependent",
            Self::Unknown => "unknown",
        }
    }
}

/// The one skip rule (D1.14): a punch is futile only when BOTH ends map per destination. One
/// endpoint-independent end still gets an attempt, and `Unknown` is never skipped.
pub fn symmetric_nat_skip(own: NatClass, peer: NatClass) -> bool {
    own == NatClass::EndpointDependent && peer == NatClass::EndpointDependent
}

/// Total time [`probe_nat_mapping`] waits for answers.
pub const NAT_PROBE_TIMEOUT: Duration = Duration::from_millis(3000);
const NAT_PROBE_RETRANSMIT: Duration = Duration::from_millis(500);
/// Once at least one STUN server answers, give remaining stragglers a short grace window
/// instead of stalling the full `NAT_PROBE_TIMEOUT` on a dead/blocked server.
const NAT_PROBE_STRAGGLER_GRACE: Duration = Duration::from_millis(200);

/// Asks every server in `servers` for this socket's mapped address and returns the answers in
/// server order (`None` = no answer within `timeout`). Unlike [`discover_public_endpoint`], which
/// returns the first answer, this waits for each server so [`NatClass::from_mapped`] can compare
/// them. Unanswered servers are re-asked every 500 ms; once the first answer arrives, remaining
/// unanswered servers are bounded by [`NAT_PROBE_STRAGGLER_GRACE`] so a single unreachable STUN
/// server cannot stall NAT probing for the full timeout. Send failures (for example a firewall
/// refusing outbound UDP) count as no answer, so the call always ends by `timeout`.
pub async fn probe_nat_mapping(
    socket: &UdpSocket,
    servers: &[SocketAddr],
    timeout: Duration,
) -> Vec<Option<SocketAddrV4>> {
    let tx_ids: Vec<[u8; 12]> = servers.iter().map(|_| rand::random()).collect();
    let mut mapped: Vec<Option<SocketAddrV4>> = vec![None; servers.len()];
    let mut effective_deadline = tokio::time::Instant::now() + timeout;
    let mut saw_any_answer = false;
    let mut next_send = tokio::time::Instant::now();
    let mut recv_buf = [0u8; 512];
    while mapped.iter().any(Option::is_none) && tokio::time::Instant::now() < effective_deadline {
        tokio::select! {
            _ = tokio::time::sleep_until(next_send) => {
                for (index, server) in servers.iter().enumerate() {
                    if mapped[index].is_some() || !server.is_ipv4() {
                        continue;
                    }
                    let request = create_binding_request(tx_ids[index]);
                    if let Err(e) = socket.send_to(&request, *server).await {
                        tracing::debug!(%server, "NAT probe send failed: {e}");
                    }
                }
                next_send += NAT_PROBE_RETRANSMIT;
            }
            received = tokio::time::timeout_at(effective_deadline, socket.recv_from(&mut recv_buf)) => {
                match received {
                    Ok(Ok((len, from))) => {
                        for (index, server) in servers.iter().enumerate() {
                            if *server != from || mapped[index].is_some() {
                                continue;
                            }
                            if let Ok(addr) = parse_binding_response(&recv_buf[..len], &tx_ids[index]) {
                                tracing::trace!(%from, mapped = %addr, "NAT probe answer");
                                mapped[index] = Some(addr);
                                if !saw_any_answer {
                                    saw_any_answer = true;
                                    let grace_deadline =
                                        tokio::time::Instant::now() + NAT_PROBE_STRAGGLER_GRACE;
                                    effective_deadline = effective_deadline.min(grace_deadline);
                                }
                                break;
                            }
                        }
                    }
                    Ok(Err(e)) if is_transient_recv_error(&e) => {}
                    Ok(Err(e)) => {
                        tracing::debug!("NAT probe receive failed: {e}");
                        break;
                    }
                    Err(_) => break,
                }
            }
        }
    }
    mapped
}

pub fn create_binding_request(transaction_id: [u8; 12]) -> [u8; 20] {
    let mut packet = [0u8; 20];
    packet[0..2].copy_from_slice(&STUN_BINDING_REQUEST.to_be_bytes());
    packet[2..4].copy_from_slice(&0u16.to_be_bytes());
    packet[4..8].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
    packet[8..20].copy_from_slice(&transaction_id);
    packet
}

/// The IPv4-only parser the v1 path uses: an IPv6 mapped address is refused.
pub fn parse_binding_response(
    buf: &[u8],
    expected_transaction_id: &[u8; 12],
) -> Result<SocketAddrV4, StunError> {
    match parse_binding_response_addr(buf, expected_transaction_id)? {
        SocketAddr::V4(addr) => Ok(addr),
        SocketAddr::V6(_) => Err(StunError::NonIpv4Address),
    }
}

/// Parses a binding success response for either address family (RFC 5389 XOR-MAPPED-ADDRESS,
/// or the legacy MAPPED-ADDRESS). The first address attribute decides, as in the v1 parser.
pub fn parse_binding_response_addr(
    buf: &[u8],
    expected_transaction_id: &[u8; 12],
) -> Result<SocketAddr, StunError> {
    if buf.len() < 20 {
        return Err(StunError::InvalidPacket("packet shorter than 20 bytes"));
    }

    let msg_type = u16::from_be_bytes([buf[0], buf[1]]);
    if msg_type != STUN_BINDING_RESPONSE {
        return Err(StunError::InvalidPacket("not a binding success response"));
    }

    let msg_len = usize::from(u16::from_be_bytes([buf[2], buf[3]]));
    if buf.len() < 20 + msg_len {
        return Err(StunError::InvalidPacket("truncated STUN message body"));
    }

    let magic = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
    if magic != STUN_MAGIC_COOKIE {
        return Err(StunError::InvalidPacket("invalid magic cookie"));
    }

    if &buf[8..20] != expected_transaction_id {
        return Err(StunError::InvalidPacket("transaction ID mismatch"));
    }

    let mut offset = 20;
    let end = 20 + msg_len;

    while offset + 4 <= end {
        let attr_type = u16::from_be_bytes([buf[offset], buf[offset + 1]]);
        let attr_len = usize::from(u16::from_be_bytes([buf[offset + 2], buf[offset + 3]]));
        offset += 4;

        if offset + attr_len > end {
            return Err(StunError::InvalidPacket("truncated attribute"));
        }

        let attr_val = &buf[offset..offset + attr_len];
        let padded_len = (attr_len + 3) & !3;
        offset += padded_len;

        if attr_type == STUN_ATTR_XOR_MAPPED_ADDRESS && attr_val.len() >= 8 {
            let family = attr_val[1];
            let raw_port = u16::from_be_bytes([attr_val[2], attr_val[3]]);
            let port = raw_port ^ STUN_MAGIC_COOKIE_UPPER_16;
            if family == 0x02 && attr_val.len() >= 20 {
                // IPv6: XOR with the magic cookie followed by the transaction id.
                let mut key = [0u8; 16];
                key[..4].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
                key[4..].copy_from_slice(expected_transaction_id);
                let mut octets = [0u8; 16];
                for (index, byte) in octets.iter_mut().enumerate() {
                    *byte = attr_val[4 + index] ^ key[index];
                }
                return Ok(SocketAddr::V6(SocketAddrV6::new(
                    Ipv6Addr::from(octets),
                    port,
                    0,
                    0,
                )));
            }
            if family != 0x01 {
                return Err(StunError::NonIpv4Address);
            }

            let raw_ip = u32::from_be_bytes([attr_val[4], attr_val[5], attr_val[6], attr_val[7]]);
            let ip = Ipv4Addr::from(raw_ip ^ STUN_MAGIC_COOKIE);

            return Ok(SocketAddr::V4(SocketAddrV4::new(ip, port)));
        }

        if attr_type == STUN_ATTR_MAPPED_ADDRESS && attr_val.len() >= 8 {
            let family = attr_val[1];
            let port = u16::from_be_bytes([attr_val[2], attr_val[3]]);
            if family == 0x02 && attr_val.len() >= 20 {
                let mut octets = [0u8; 16];
                octets.copy_from_slice(&attr_val[4..20]);
                return Ok(SocketAddr::V6(SocketAddrV6::new(
                    Ipv6Addr::from(octets),
                    port,
                    0,
                    0,
                )));
            }
            if family != 0x01 {
                return Err(StunError::NonIpv4Address);
            }
            let ip = Ipv4Addr::new(attr_val[4], attr_val[5], attr_val[6], attr_val[7]);
            return Ok(SocketAddr::V4(SocketAddrV4::new(ip, port)));
        }
    }

    Err(StunError::AddressNotFound)
}

/// Receive errors a UDP socket survives: an ICMP unreachable reported on a later `recv_from`
/// (Windows), an interrupted call, or a spurious wakeup.
pub fn is_transient_recv_error(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionRefused
            | std::io::ErrorKind::Interrupted
            | std::io::ErrorKind::WouldBlock
    )
}

/// Every address each STUN server name resolves to, in `names` order: the lookups run
/// concurrently, and a name that fails or misses `deadline` yields an empty list. Callers pick the
/// addresses (and families) they ask.
pub async fn resolve_stun_names<S: AsRef<str> + Sync>(
    names: &[S],
    deadline: tokio::time::Instant,
) -> Vec<Vec<SocketAddr>> {
    let lookups = names.iter().map(|name| async move {
        match tokio::time::timeout_at(deadline, tokio::net::lookup_host(name.as_ref())).await {
            Ok(Ok(addrs)) => addrs.collect(),
            _ => Vec::new(),
        }
    });
    futures_util::future::join_all(lookups).await
}

/// IPv4 server-reflexive address of `socket` (the v1 path; IPv6 servers are skipped).
pub async fn discover_public_endpoint(
    socket: &UdpSocket,
    stun_servers: &[SocketAddr],
) -> Result<SocketAddrV4, StunError> {
    match discover_mapped(socket, stun_servers, false).await? {
        SocketAddr::V4(addr) => Ok(addr),
        SocketAddr::V6(_) => Err(StunError::NonIpv4Address),
    }
}

/// IPv6 server-reflexive address of an IPv6 `socket` (v2 candidates); IPv4 servers are skipped.
pub async fn discover_public_endpoint_v6(
    socket: &UdpSocket,
    stun_servers: &[SocketAddr],
) -> Result<SocketAddrV6, StunError> {
    match discover_mapped(socket, stun_servers, true).await? {
        SocketAddr::V6(addr) => Ok(addr),
        SocketAddr::V4(_) => Err(StunError::AddressNotFound),
    }
}

/// First mapped address of the family `v6` any server in `stun_servers` reports for `socket`.
async fn discover_mapped(
    socket: &UdpSocket,
    stun_servers: &[SocketAddr],
    v6: bool,
) -> Result<SocketAddr, StunError> {
    let mut pending = HashMap::new();
    for &server_addr in stun_servers {
        if server_addr.is_ipv6() != v6 || pending.contains_key(&server_addr) {
            continue;
        }

        let tx_id = loop {
            let candidate: [u8; 12] = rand::random();
            if !pending.values().any(|id| *id == candidate) {
                break candidate;
            }
        };
        pending.insert(server_addr, tx_id);
    }
    if pending.is_empty() {
        return Err(StunError::NoServersResponded);
    }

    let deadline = tokio::time::Instant::now() + Duration::from_millis(1500);
    let mut sent = false;
    for (&server_addr, &tx_id) in &pending {
        let send = tokio::time::timeout_at(
            deadline,
            socket.send_to(&create_binding_request(tx_id), server_addr),
        )
        .await;
        match send {
            Ok(Ok(_)) => sent = true,
            Ok(Err(e)) => {
                tracing::debug!("Failed to send STUN request to {server_addr}: {e}");
            }
            Err(_) => return Err(StunError::NoServersResponded),
        }
    }
    if !sent {
        return Err(StunError::NoServersResponded);
    }

    let mut recv_buf = [0u8; 512];
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout_at(deadline, socket.recv_from(&mut recv_buf)).await {
            Ok(Ok((len, from))) => {
                if let Some(tx_id) = pending.get(&from) {
                    let parsed =
                        parse_binding_response_addr(&recv_buf[..len], tx_id).and_then(|addr| {
                            if addr.is_ipv6() == v6 {
                                Ok(addr)
                            } else {
                                Err(StunError::NonIpv4Address)
                            }
                        });
                    match parsed {
                        Ok(addr) => {
                            tracing::trace!(%from, mapped = %addr, "STUN answer");
                            return Ok(addr);
                        }
                        Err(e) => {
                            tracing::debug!("Failed parsing STUN response from {from}: {e}");
                        }
                    }
                }
            }
            Ok(Err(e)) => {
                if is_transient_recv_error(&e) {
                    tracing::debug!("Transient error receiving from socket during STUN: {e}");
                    continue;
                }
                tracing::debug!("Error receiving from socket during STUN: {e}");
                break;
            }
            Err(_) => break,
        }
    }

    Err(StunError::NoServersResponded)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn binding_response(request: &[u8], mapped: SocketAddrV4) -> [u8; 32] {
        let mut response = [0u8; 32];
        response[..20].copy_from_slice(&request[..20]);
        response[..2].copy_from_slice(&STUN_BINDING_RESPONSE.to_be_bytes());
        response[2..4].copy_from_slice(&12u16.to_be_bytes());
        response[20..22].copy_from_slice(&STUN_ATTR_XOR_MAPPED_ADDRESS.to_be_bytes());
        response[22..24].copy_from_slice(&8u16.to_be_bytes());
        response[25] = 1;
        response[26..28]
            .copy_from_slice(&(mapped.port() ^ STUN_MAGIC_COOKIE_UPPER_16).to_be_bytes());
        response[28..32]
            .copy_from_slice(&(u32::from(*mapped.ip()) ^ STUN_MAGIC_COOKIE).to_be_bytes());
        response
    }

    #[test]
    fn nat_class_compares_full_mapped_addr() {
        let addr = |a: u8, port: u16| Some(SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, a), port));
        // Equal ip:port from both servers.
        assert_eq!(
            NatClass::from_mapped(&[addr(7, 40000), addr(7, 40000)]),
            NatClass::EndpointIndependent
        );
        // Same IP, different port: per-destination port mapping.
        assert_eq!(
            NatClass::from_mapped(&[addr(7, 40000), addr(7, 40001)]),
            NatClass::EndpointDependent
        );
        // Same port, different IP: a multi-egress network is endpoint-dependent too.
        assert_eq!(
            NatClass::from_mapped(&[addr(7, 40000), addr(8, 40000)]),
            NatClass::EndpointDependent
        );
        // A missing answer is unknown, never a guess.
        assert_eq!(
            NatClass::from_mapped(&[addr(7, 40000), None]),
            NatClass::Unknown
        );
        assert_eq!(NatClass::from_mapped(&[None, None]), NatClass::Unknown);
        assert_eq!(NatClass::from_mapped(&[addr(7, 40000)]), NatClass::Unknown);
        assert_eq!(NatClass::from_mapped(&[]), NatClass::Unknown);
        // Two answers that already differ decide it even if a third server is silent.
        assert_eq!(
            NatClass::from_mapped(&[addr(7, 40000), addr(7, 40002), None]),
            NatClass::EndpointDependent
        );

        // Wire form: snake_case, and an unrecognised class reads as unknown.
        assert_eq!(
            serde_json::to_string(&NatClass::EndpointDependent).unwrap(),
            "\"endpoint_dependent\""
        );
        for class in [
            NatClass::EndpointIndependent,
            NatClass::EndpointDependent,
            NatClass::Unknown,
        ] {
            let wire = serde_json::to_string(&class).unwrap();
            assert_eq!(wire, format!("\"{}\"", class.as_str()));
            assert_eq!(serde_json::from_str::<NatClass>(&wire).unwrap(), class);
        }
        assert_eq!(
            serde_json::from_str::<NatClass>("\"carrier_grade\"").unwrap(),
            NatClass::Unknown
        );
    }

    #[tokio::test]
    async fn nat_probe_asks_every_server_on_one_socket() {
        let first = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let second = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let servers = [first.local_addr().unwrap(), second.local_addr().unwrap()];
        let answer = |server: &'static str, port: u16| {
            let socket = if server == "first" { &first } else { &second };
            async move {
                let mut request = [0u8; 512];
                let (len, from) = socket.recv_from(&mut request).await.unwrap();
                assert_eq!(len, 20);
                let mapped = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 9), port);
                socket
                    .send_to(&binding_response(&request, mapped), from)
                    .await
                    .unwrap();
                from
            }
        };
        let (mapped, from_first, from_second) = tokio::join!(
            probe_nat_mapping(&client, &servers, Duration::from_millis(1000)),
            answer("first", 40000),
            answer("second", 40001)
        );
        assert_eq!(
            from_first, from_second,
            "both servers must see the same local socket"
        );
        assert_eq!(
            mapped,
            vec![
                Some(SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 9), 40000)),
                Some(SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 9), 40001)),
            ]
        );
        assert_eq!(NatClass::from_mapped(&mapped), NatClass::EndpointDependent);
    }

    #[tokio::test]
    async fn nat_probe_ends_by_its_timeout_when_nothing_answers() {
        let silent_a = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let silent_b = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let servers = [
            silent_a.local_addr().unwrap(),
            silent_b.local_addr().unwrap(),
        ];
        let start = tokio::time::Instant::now();
        let mapped = tokio::time::timeout(
            Duration::from_secs(5),
            probe_nat_mapping(&client, &servers, Duration::from_millis(300)),
        )
        .await
        .expect("the probe must end by its own timeout");
        assert_eq!(mapped, vec![None, None]);
        assert!(start.elapsed() >= Duration::from_millis(300));
        assert_eq!(NatClass::from_mapped(&mapped), NatClass::Unknown);
    }

    #[tokio::test]
    async fn discovery_races_past_a_blackholed_first_server() {
        let blackhole = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let responder = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let servers = [
            blackhole.local_addr().unwrap(),
            responder.local_addr().unwrap(),
        ];
        let mapped = SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 7), 54321);
        let respond = async {
            let mut request = [0u8; 512];
            let (len, from) = responder.recv_from(&mut request).await.unwrap();
            assert_eq!(len, 20);
            let mut response = [0u8; 32];
            response[..20].copy_from_slice(&request[..20]);
            response[..2].copy_from_slice(&STUN_BINDING_RESPONSE.to_be_bytes());
            response[2..4].copy_from_slice(&12u16.to_be_bytes());
            response[20..22].copy_from_slice(&STUN_ATTR_XOR_MAPPED_ADDRESS.to_be_bytes());
            response[22..24].copy_from_slice(&8u16.to_be_bytes());
            response[25] = 1;
            response[26..28]
                .copy_from_slice(&(mapped.port() ^ STUN_MAGIC_COOKIE_UPPER_16).to_be_bytes());
            response[28..32]
                .copy_from_slice(&(u32::from(*mapped.ip()) ^ STUN_MAGIC_COOKIE).to_be_bytes());

            let mut mismatched = response;
            mismatched[8] ^= 1;
            mismatched[27] ^= 1;
            responder.send_to(&mismatched, from).await.unwrap();
            mismatched[8] ^= 1;
            blackhole.send_to(&mismatched, from).await.unwrap();
            responder.send_to(&response, from).await.unwrap();
        };

        let start = tokio::time::Instant::now();
        let (result, ()) = tokio::time::timeout(Duration::from_millis(500), async {
            tokio::join!(discover_public_endpoint(&client, &servers), respond)
        })
        .await
        .expect("a responding server must not wait for a blackholed peer");

        assert_eq!(result.unwrap(), mapped);
        assert!(start.elapsed() < Duration::from_millis(500));
    }

    #[tokio::test]
    async fn discovery_rejects_an_ipv6_only_server_list() {
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let result = discover_public_endpoint(&client, &["[::1]:3478".parse().unwrap()]).await;
        assert!(matches!(result, Err(StunError::NoServersResponded)));
    }

    #[test]
    fn transient_recv_error_classification_allows_peer_errors_and_stops_on_fatal() {
        for kind in [
            std::io::ErrorKind::ConnectionReset,
            std::io::ErrorKind::ConnectionRefused,
            std::io::ErrorKind::Interrupted,
            std::io::ErrorKind::WouldBlock,
        ] {
            assert!(
                is_transient_recv_error(&std::io::Error::from(kind)),
                "{kind:?} must be treated as transient during parallel STUN discovery"
            );
        }
        for kind in [
            std::io::ErrorKind::InvalidInput,
            std::io::ErrorKind::PermissionDenied,
            std::io::ErrorKind::BrokenPipe,
        ] {
            assert!(
                !is_transient_recv_error(&std::io::Error::from(kind)),
                "{kind:?} must remain fatal during STUN discovery"
            );
        }
    }

    #[tokio::test]
    async fn discovery_continues_past_closed_port_peer_to_healthy_responder() {
        let closed_addr = {
            let dead = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            dead.local_addr().unwrap()
        };
        let responder = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let servers = [closed_addr, responder.local_addr().unwrap()];
        let mapped = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 42), 45678);

        let respond = async {
            let mut request = [0u8; 512];
            let (len, from) = responder.recv_from(&mut request).await.unwrap();
            assert_eq!(len, 20);
            let mut response = [0u8; 32];
            response[..20].copy_from_slice(&request[..20]);
            response[..2].copy_from_slice(&STUN_BINDING_RESPONSE.to_be_bytes());
            response[2..4].copy_from_slice(&12u16.to_be_bytes());
            response[20..22].copy_from_slice(&STUN_ATTR_XOR_MAPPED_ADDRESS.to_be_bytes());
            response[22..24].copy_from_slice(&8u16.to_be_bytes());
            response[25] = 1;
            response[26..28]
                .copy_from_slice(&(mapped.port() ^ STUN_MAGIC_COOKIE_UPPER_16).to_be_bytes());
            response[28..32]
                .copy_from_slice(&(u32::from(*mapped.ip()) ^ STUN_MAGIC_COOKIE).to_be_bytes());
            responder.send_to(&response, from).await.unwrap();
        };

        let (result, ()) = tokio::time::timeout(Duration::from_millis(500), async {
            tokio::join!(discover_public_endpoint(&client, &servers), respond)
        })
        .await
        .expect("a healthy STUN responder must not stall behind a closed-port peer");

        assert_eq!(result.unwrap(), mapped);
    }

    #[tokio::test]
    async fn probe_nat_mapping_returns_fast_on_straggler() {
        let blackhole = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let responder = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let servers = [
            responder.local_addr().unwrap(),
            blackhole.local_addr().unwrap(),
        ];
        let mapped = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 77), 34567);

        let respond = async {
            let mut request = [0u8; 512];
            let (len, from) = responder.recv_from(&mut request).await.unwrap();
            assert_eq!(len, 20);
            let mut response = [0u8; 32];
            response[..20].copy_from_slice(&request[..20]);
            response[..2].copy_from_slice(&STUN_BINDING_RESPONSE.to_be_bytes());
            response[2..4].copy_from_slice(&12u16.to_be_bytes());
            response[20..22].copy_from_slice(&STUN_ATTR_XOR_MAPPED_ADDRESS.to_be_bytes());
            response[22..24].copy_from_slice(&8u16.to_be_bytes());
            response[25] = 1;
            response[26..28]
                .copy_from_slice(&(mapped.port() ^ STUN_MAGIC_COOKIE_UPPER_16).to_be_bytes());
            response[28..32]
                .copy_from_slice(&(u32::from(*mapped.ip()) ^ STUN_MAGIC_COOKIE).to_be_bytes());
            responder.send_to(&response, from).await.unwrap();
        };

        let start = std::time::Instant::now();
        let (result, ()) = tokio::join!(
            probe_nat_mapping(&client, &servers, NAT_PROBE_TIMEOUT),
            respond
        );
        let elapsed = start.elapsed();
        assert_eq!(result, vec![Some(mapped), None]);
        assert!(
            elapsed < Duration::from_millis(1000),
            "straggler STUN server must terminate via grace window, took {elapsed:?}"
        );
    }

    #[tokio::test]
    #[ignore = "10WH benchmark"]
    async fn bench_10wh_probe_nat_mapping_blackhole() {
        let blackhole = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let responder = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let servers = [
            responder.local_addr().unwrap(),
            blackhole.local_addr().unwrap(),
        ];
        let mapped = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 88), 34568);
        let respond = async {
            let mut request = [0u8; 512];
            if let Ok((_, from)) = responder.recv_from(&mut request).await {
                let mut response = [0u8; 32];
                response[..20].copy_from_slice(&request[..20]);
                response[..2].copy_from_slice(&STUN_BINDING_RESPONSE.to_be_bytes());
                response[2..4].copy_from_slice(&12u16.to_be_bytes());
                response[20..22].copy_from_slice(&STUN_ATTR_XOR_MAPPED_ADDRESS.to_be_bytes());
                response[22..24].copy_from_slice(&8u16.to_be_bytes());
                response[25] = 1;
                response[26..28]
                    .copy_from_slice(&(mapped.port() ^ STUN_MAGIC_COOKIE_UPPER_16).to_be_bytes());
                response[28..32]
                    .copy_from_slice(&(u32::from(*mapped.ip()) ^ STUN_MAGIC_COOKIE).to_be_bytes());
                let _ = responder.send_to(&response, from).await;
            }
        };
        let start = std::time::Instant::now();
        let (result, ()) = tokio::join!(
            probe_nat_mapping(&client, &servers, NAT_PROBE_TIMEOUT),
            respond
        );
        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(result, vec![Some(mapped), None]);
        println!("10WH_BENCH probe_nat_mapping_straggler ms={elapsed_ms:.3}");
    }
}
