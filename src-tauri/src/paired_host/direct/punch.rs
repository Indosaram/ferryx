use std::io::ErrorKind;
use std::net::{SocketAddr, SocketAddrV4};
use std::time::Duration;
use thiserror::Error;
use tokio::net::UdpSocket;

pub const PUNCH_MAGIC: [u8; 8] = *b"FXPUNCH1";
pub const PUNCH_MSG_PROBE: u8 = 0x01;
pub const PUNCH_MSG_ACK: u8 = 0x02;
pub const PUNCH_PACKET_LEN: usize = 73;

#[derive(Debug, Error)]
pub enum PunchError {
    #[error("I/O error during UDP hole punch: {0}")]
    Io(#[from] std::io::Error),
    #[error("UDP hole punch timed out without mutual confirmation")]
    Timeout,
    #[error("Peer nonce verification failed")]
    InvalidNonce,
}

pub fn create_punch_packet(
    msg_type: u8,
    sender_nonce: &[u8; 32],
    expected_peer_nonce: &[u8; 32],
) -> [u8; PUNCH_PACKET_LEN] {
    let mut packet = [0u8; PUNCH_PACKET_LEN];
    packet[0..8].copy_from_slice(&PUNCH_MAGIC);
    packet[8] = msg_type;
    packet[9..41].copy_from_slice(sender_nonce);
    packet[41..73].copy_from_slice(expected_peer_nonce);
    packet
}

fn is_transient_reset(err: &std::io::Error) -> bool {
    let kind_reset = err.kind() == ErrorKind::ConnectionReset;

    #[cfg(windows)]
    let os_reset = err.raw_os_error() == Some(10054);
    #[cfg(not(windows))]
    let os_reset = false;

    kind_reset || os_reset
}

pub async fn execute_nonce_punch(
    socket: &UdpSocket,
    peer_endpoint: SocketAddrV4,
    local_nonce: [u8; 32],
    peer_nonce: [u8; 32],
    timeout: Duration,
) -> Result<(), PunchError> {
    execute_nonce_punch_any(
        socket,
        &[SocketAddr::V4(peer_endpoint)],
        local_nonce,
        peer_nonce,
        timeout,
    )
    .await
    .map(|_| ())
}

/// Compares addresses across an IPv6 socket's v4-mapped form and the plain IPv4 form.
pub fn canonical_addr(addr: SocketAddr) -> SocketAddr {
    SocketAddr::new(addr.ip().to_canonical(), addr.port())
}

#[derive(Clone, Copy, Default)]
struct PeerPunch {
    authenticated: bool,
    ack_received: bool,
    /// A non-transient send error: this candidate is unreachable from here (no route).
    dead: bool,
}

/// [`execute_nonce_punch`] over several candidate addresses of one peer on one socket (v2).
///
/// Probes go to every candidate; a packet counts only from a candidate address and only with
/// both nonces. The first candidate that is mutually confirmed (its probe authenticated and its
/// ack received, or a non-punch packet such as the QUIC Initial arriving from an authenticated
/// candidate) wins and is returned. A candidate whose send fails permanently is dropped; the
/// punch fails with that error only when every candidate has failed. With one candidate this is
/// exactly the v1 punch.
pub async fn execute_nonce_punch_any(
    socket: &UdpSocket,
    peers: &[SocketAddr],
    local_nonce: [u8; 32],
    peer_nonce: [u8; 32],
    timeout: Duration,
) -> Result<SocketAddr, PunchError> {
    if peers.is_empty() {
        return Err(PunchError::Timeout);
    }
    let keys: Vec<SocketAddr> = peers.iter().copied().map(canonical_addr).collect();
    let mut state = vec![PeerPunch::default(); peers.len()];
    let probe_packet = create_punch_packet(PUNCH_MSG_PROBE, &local_nonce, &peer_nonce);
    let ack_packet = create_punch_packet(PUNCH_MSG_ACK, &local_nonce, &peer_nonce);

    let deadline = tokio::time::Instant::now() + timeout;
    let mut send_interval = tokio::time::interval(Duration::from_millis(50));
    send_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut peek_buf = vec![0u8; 65535];
    let mut discard_buf = vec![0u8; 65535];
    // Diagnosis only (GAP-10): a peer behind endpoint-dependent NAT reaches us from a port other
    // than the one it published, which shows up here as punch packets from an unexpected source.
    let (mut probes_sent, mut from_peer, mut from_elsewhere) = (0u32, 0u32, 0u32);

    while tokio::time::Instant::now() < deadline {
        tokio::select! {
            _ = send_interval.tick() => {
                let mut last_error = None;
                for (index, peer_addr) in peers.iter().enumerate() {
                    if state[index].dead {
                        continue;
                    }
                    match socket.send_to(&probe_packet, *peer_addr).await {
                        Ok(_) => probes_sent += 1,
                        Err(e) if is_transient_reset(&e) => {}
                        Err(e) => {
                            tracing::trace!(%peer_addr, "punch candidate unreachable: {e}");
                            state[index].dead = true;
                            last_error = Some(e);
                            continue;
                        }
                    }
                    if state[index].authenticated {
                        match socket.send_to(&ack_packet, *peer_addr).await {
                            Ok(_) => {}
                            Err(e) if is_transient_reset(&e) => {}
                            Err(e) => {
                                state[index].dead = true;
                                last_error = Some(e);
                            }
                        }
                    }
                }
                if let Some(error) = last_error {
                    if state.iter().all(|peer| peer.dead) {
                        return Err(PunchError::Io(error));
                    }
                }
            }
            peek_res = socket.peek_from(&mut peek_buf) => {
                match peek_res {
                    Ok((len, from)) => {
                        let from_key = canonical_addr(from);
                        if let Some(index) = keys.iter().position(|key| *key == from_key) {
                            let peer_addr = peers[index];
                            if len >= 8 && peek_buf[0..8] == PUNCH_MAGIC {
                                match socket.recv_from(&mut discard_buf).await {
                                    Ok((recv_len, recv_from)) => {
                                        if canonical_addr(recv_from) == from_key && recv_len == PUNCH_PACKET_LEN {
                                            let msg_type = discard_buf[8];
                                            let incoming_sender_nonce = &discard_buf[9..41];
                                            let incoming_expected_nonce = &discard_buf[41..73];

                                            if incoming_sender_nonce == peer_nonce && incoming_expected_nonce == local_nonce {
                                                from_peer += 1;
                                                tracing::trace!(%peer_addr, msg_type, "authenticated punch packet");
                                                state[index].authenticated = true;
                                                if msg_type == PUNCH_MSG_PROBE {
                                                    match socket.send_to(&ack_packet, peer_addr).await {
                                                        Ok(_) => {}
                                                        Err(e) if is_transient_reset(&e) => {}
                                                        Err(e) => {
                                                            state[index].dead = true;
                                                            if state.iter().all(|peer| peer.dead) {
                                                                return Err(PunchError::Io(e));
                                                            }
                                                        }
                                                    }
                                                } else if msg_type == PUNCH_MSG_ACK {
                                                    state[index].ack_received = true;
                                                }
                                            }
                                        }
                                    }
                                    Err(e) if is_transient_reset(&e) => {}
                                    Err(e) => return Err(PunchError::Io(e)),
                                }
                            } else if state[index].authenticated {
                                return Ok(peer_addr);
                            } else {
                                let _ = socket.recv_from(&mut discard_buf).await;
                            }
                        } else {
                            if len >= 8 && peek_buf[0..8] == PUNCH_MAGIC {
                                from_elsewhere += 1;
                                tracing::trace!(%from, "punch packet from an unexpected source");
                            }
                            let _ = socket.recv_from(&mut discard_buf).await;
                        }
                    }
                    Err(e) => {
                        if is_transient_reset(&e) {
                            continue;
                        }
                        return Err(PunchError::Io(e));
                    }
                }
            }
        }

        if let Some(index) = state
            .iter()
            .position(|peer| peer.authenticated && peer.ack_received)
        {
            for _ in 0..3 {
                let _ = socket.send_to(&ack_packet, peers[index]).await;
            }
            return Ok(peers[index]);
        }
    }

    tracing::debug!(
        candidates = peers.len(),
        probes_sent,
        from_peer,
        from_elsewhere,
        authenticated = state.iter().filter(|peer| peer.authenticated).count(),
        "UDP hole punch timed out"
    );
    Err(PunchError::Timeout)
}
