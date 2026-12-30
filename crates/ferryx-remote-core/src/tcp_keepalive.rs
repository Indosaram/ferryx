//! Cross-platform TCP keepalive and WebSocket dial helpers for relay connections.
//!
//! OS default TCP keepalive timers are ~2 hours (macOS/Linux/Windows). When a laptop switches
//! Wi-Fi/VPN or wakes from sleep, half-open TCP sockets bound to the old local IP can linger in
//! `ESTABLISHED` state until either the application probes them or TCP keepalive fails. Enabling
//! moderate TCP keepalive on every relay WebSocket and exposing the bound local IP lets the
//! daemon reap stale old-IP sockets promptly without cutting live sessions on the same network.

use std::net::IpAddr;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::error::UrlError;
use tokio_tungstenite::tungstenite::handshake::client::Response;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

/// Idle duration before the OS begins probing an otherwise silent relay TCP socket.
pub const RELAY_TCP_KEEPALIVE_IDLE: Duration = Duration::from_secs(30);
/// Spacing between OS TCP keepalive probes once idle.
pub const RELAY_TCP_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);

pub type RelayWebSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Target OS UDP socket receive/send buffer sizes (4 MiB -> 1 MiB -> 512 KiB fallback)
/// for high-throughput direct QUIC / media sockets.
pub const UDP_BUFFER_SIZE_TIERS: [usize; 3] = [4 * 1024 * 1024, 1024 * 1024, 512 * 1024];

/// Best-effort tuning of OS `SO_RCVBUF` and `SO_SNDBUF` on a UDP socket (both
/// `std::net::UdpSocket` and `tokio::net::UdpSocket` via `socket2::SockRef`).
/// Tries 4 MiB, then 1 MiB, then 512 KiB independently for receive and send buffers so
/// platform sysctl caps degrade gracefully. Returns the `(recv, send)` tier that succeeded.
pub fn configure_udp_socket_buffers<'a, S>(socket: &'a S) -> (Option<usize>, Option<usize>)
where
    socket2::SockRef<'a>: From<&'a S>,
{
    let sock_ref = socket2::SockRef::from(socket);
    let recv = UDP_BUFFER_SIZE_TIERS
        .iter()
        .copied()
        .find(|&size| sock_ref.set_recv_buffer_size(size).is_ok());
    let send = UDP_BUFFER_SIZE_TIERS
        .iter()
        .copied()
        .find(|&size| sock_ref.set_send_buffer_size(size).is_ok());
    (recv, send)
}

/// Enables `TCP_NODELAY` and cross-platform TCP keepalive on `stream` (best-effort).
pub fn configure_relay_tcp(stream: &TcpStream) {
    let _ = stream.set_nodelay(true);
    let keepalive = socket2::TcpKeepalive::new()
        .with_time(RELAY_TCP_KEEPALIVE_IDLE)
        .with_interval(RELAY_TCP_KEEPALIVE_INTERVAL);
    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        target_os = "ios",
        target_os = "freebsd"
    ))]
    let keepalive = keepalive.with_retries(3);
    if let Err(error) = socket2::SockRef::from(stream).set_tcp_keepalive(&keepalive) {
        tracing::debug!(%error, "could not enable TCP keepalive on relay socket");
    }
}

/// True when both addresses are concrete non-loopback local IPs and differ, proving the host
/// moved onto a different network interface/address since `session_ip` was dialed.
pub fn local_ip_changed(session_ip: Option<IpAddr>, active_ip: Option<IpAddr>) -> bool {
    match (session_ip, active_ip) {
        (Some(old), Some(new)) if !old.is_loopback() && !new.is_loopback() => old != new,
        _ => false,
    }
}

/// True while `ip` is still assigned to this machine: the OS refuses to bind a socket to an
/// address it no longer has. Any other bind failure says nothing about the address.
pub fn local_ip_in_use(ip: IpAddr) -> bool {
    !matches!(
        std::net::UdpSocket::bind((ip, 0)),
        Err(error) if error.kind() == std::io::ErrorKind::AddrNotAvailable
    )
}

/// Dials a `ws://` or `wss://` relay endpoint with `TCP_NODELAY` and TCP keepalive configured,
/// returning the upgraded WebSocket, HTTP 101 response, and the socket's bound local IP.
pub async fn connect_relay_websocket<R>(
    request: R,
    config: Option<WebSocketConfig>,
) -> Result<(RelayWebSocket, Response, Option<IpAddr>), tungstenite::Error>
where
    R: IntoClientRequest + Unpin,
{
    let request = request.into_client_request()?;
    let uri = request.uri();
    let host = uri
        .host()
        .ok_or(tungstenite::Error::Url(UrlError::NoHostName))?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_owned();
    let port = uri
        .port_u16()
        .or(match uri.scheme_str() {
            Some("wss") => Some(443),
            Some("ws") => Some(80),
            _ => None,
        })
        .ok_or(tungstenite::Error::Url(UrlError::UnsupportedUrlScheme))?;
    let tcp = TcpStream::connect((host.as_str(), port)).await?;
    configure_relay_tcp(&tcp);
    let local_ip = tcp.local_addr().ok().map(|addr| addr.ip());
    let (ws, response) =
        tokio_tungstenite::client_async_tls_with_config(request, tcp, config, None).await?;
    Ok((ws, response, local_ip))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    #[test]
    fn local_ip_changed_detects_non_loopback_switch_and_ignores_same_or_loopback() {
        let wifi = Some(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10)));
        let tether = Some(IpAddr::V4(Ipv4Addr::new(172, 20, 10, 2)));
        let v6 = Some(IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1)));
        let lo = Some(IpAddr::V4(Ipv4Addr::LOCALHOST));

        assert!(local_ip_changed(wifi, tether));
        assert!(local_ip_changed(wifi, v6));
        assert!(!local_ip_changed(wifi, wifi));
        assert!(!local_ip_changed(lo, tether));
        assert!(!local_ip_changed(wifi, lo));
        assert!(!local_ip_changed(None, tether));
        assert!(!local_ip_changed(wifi, None));
    }

    #[test]
    fn local_ip_in_use_tells_an_assigned_address_from_one_that_is_gone() {
        assert!(local_ip_in_use(IpAddr::V4(Ipv4Addr::LOCALHOST)));
        // TEST-NET-1 is reserved for documentation, so no interface carries it.
        assert!(!local_ip_in_use(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1))));
    }

    #[tokio::test]
    async fn configure_relay_tcp_enables_keepalive_on_live_socket() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accept = tokio::spawn(async move { listener.accept().await.unwrap() });
        let stream = TcpStream::connect(addr).await.unwrap();
        configure_relay_tcp(&stream);
        assert!(stream.nodelay().unwrap());
        assert!(socket2::SockRef::from(&stream).keepalive().unwrap());
        let _ = accept.await;
    }
}
