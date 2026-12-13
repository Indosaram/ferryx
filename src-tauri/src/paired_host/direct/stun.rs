use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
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

pub fn create_binding_request(transaction_id: [u8; 12]) -> [u8; 20] {
    let mut packet = [0u8; 20];
    packet[0..2].copy_from_slice(&STUN_BINDING_REQUEST.to_be_bytes());
    packet[2..4].copy_from_slice(&0u16.to_be_bytes());
    packet[4..8].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
    packet[8..20].copy_from_slice(&transaction_id);
    packet
}

pub fn parse_binding_response(
    buf: &[u8],
    expected_transaction_id: &[u8; 12],
) -> Result<SocketAddrV4, StunError> {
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
            if family != 0x01 {
                return Err(StunError::NonIpv4Address);
            }
            let raw_port = u16::from_be_bytes([attr_val[2], attr_val[3]]);
            let port = raw_port ^ STUN_MAGIC_COOKIE_UPPER_16;

            let raw_ip = u32::from_be_bytes([attr_val[4], attr_val[5], attr_val[6], attr_val[7]]);
            let ip = Ipv4Addr::from(raw_ip ^ STUN_MAGIC_COOKIE);

            return Ok(SocketAddrV4::new(ip, port));
        }

        if attr_type == STUN_ATTR_MAPPED_ADDRESS && attr_val.len() >= 8 {
            let family = attr_val[1];
            if family != 0x01 {
                return Err(StunError::NonIpv4Address);
            }
            let port = u16::from_be_bytes([attr_val[2], attr_val[3]]);
            let ip = Ipv4Addr::new(attr_val[4], attr_val[5], attr_val[6], attr_val[7]);
            return Ok(SocketAddrV4::new(ip, port));
        }
    }

    Err(StunError::AddressNotFound)
}

fn is_transient_recv_error(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionRefused
            | std::io::ErrorKind::Interrupted
            | std::io::ErrorKind::WouldBlock
    )
}

pub async fn discover_public_endpoint(
    socket: &UdpSocket,
    stun_servers: &[SocketAddr],
) -> Result<SocketAddrV4, StunError> {
    let mut pending = HashMap::new();
    for &server_addr in stun_servers {
        if !server_addr.is_ipv4() || pending.contains_key(&server_addr) {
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
                    match parse_binding_response(&recv_buf[..len], tx_id) {
                        Ok(addr) => return Ok(addr),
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
}
