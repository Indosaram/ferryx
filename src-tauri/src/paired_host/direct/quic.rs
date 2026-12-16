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

/// How often [`spawn_liveness_watch`] sends its probe.
const LIVENESS_PROBE_INTERVAL: Duration = Duration::from_millis(500);
/// A connection whose peer acknowledged nothing for this long (or four RTTs, if longer) is
/// closed as lost. The QUIC idle timeout alone takes 20 s, and longer still when only one
/// direction is dropped, because the packets that still arrive keep resetting it.
pub const LIVENESS_DEADLINE: Duration = Duration::from_secs(2);
/// How often the watch reads the connection's ACK count. Detection lands at most this much after
/// the deadline.
const LIVENESS_CHECK_INTERVAL: Duration = Duration::from_millis(250);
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
    transport.max_concurrent_bidi_streams(VarInt::from_u32(64));
    transport.max_concurrent_uni_streams(VarInt::from_u32(0));
    // Remote-desktop media rides unreliable datagrams. The ALPN stays `ferryx-direct-v1`:
    // an older peer simply advertises no datagram support and senders fall back to streams.
    transport.datagram_receive_buffer_size(Some(DIRECT_DATAGRAM_BUFFER_BYTES));
    transport.datagram_send_buffer_size(DIRECT_DATAGRAM_BUFFER_BYTES);
    transport.mtu_discovery_config(Some(quinn::MtuDiscoveryConfig::default()));
    Ok(Arc::new(transport))
}

/// Watches a direct connection from the client side and closes it once the peer stops
/// acknowledging, so whoever awaits `closed()` falls back to the relay within
/// [`LIVENESS_DEADLINE`] of the last ACK.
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
        let mut acks = connection.stats().frame_rx.acks;
        let mut heard = tokio::time::Instant::now();
        let mut probed: Option<tokio::time::Instant> = None;
        loop {
            let now = tokio::select! {
                _ = &mut closed => return,
                now = check.tick() => now,
            };
            let seen = connection.stats().frame_rx.acks;
            if seen != acks {
                acks = seen;
                heard = now;
            } else if now.duration_since(heard) >= LIVENESS_DEADLINE.max(connection.rtt() * 4) {
                tracing::info!(
                    silent_ms = now.duration_since(heard).as_millis() as u64,
                    "direct path stopped acknowledging; closing it"
                );
                connection.close(VarInt::from_u32(LIVENESS_CLOSE_CODE), b"liveness lost");
                return;
            }
            if probed.is_none_or(|at| now.duration_since(at) >= LIVENESS_PROBE_INTERVAL) {
                probed = Some(now);
                if let Err(error) = connection.send_datagram(Bytes::from_static(LIVENESS_PROBE)) {
                    tracing::debug!(%error, "direct liveness probe not sent");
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
