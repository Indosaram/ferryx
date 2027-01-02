use std::collections::HashMap;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, OnceLock, Weak};
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpStream, ToSocketAddrs};
use tokio::sync::watch;

use crate::relay_mux::ResumeHost;
use crate::resume_pipe::ResumeOwner;
use ferryx_attach_core::crypto::{AttachError, AttachResponder, SecureStream};
use ferryx_attach_core::identity::AttachIdentity;

/// What a relay data session turned out to be: the raw stream (legacy HTTP proxy
/// traffic) or a stream that already completed the attach handshake.
pub enum SessionTransport<S> {
    Plain(S),
    /// A completed attach handshake and the initiator's static attach key, which names the
    /// device for the whole session (D1.12).
    Attached {
        secure: SecureStream<S>,
        device_key: [u8; 32],
    },
}

impl<S: AsyncRead + AsyncWrite + Unpin> SessionTransport<S> {
    pub fn is_attached(&self) -> bool {
        matches!(self, Self::Attached { .. })
    }
}

/// Loopback gateway connections opened for an authenticated attach session (D1.12): the
/// connection's own address and the gateway address it reached, mapped to the device's static
/// attach key. A gateway route that only an attached device may call (the WebRTC offer) looks up
/// the peer address axum reports. A plain loopback caller, a LAN bearer caller and the relay's
/// plaintext `/host/` path are never registered.
#[derive(Default)]
pub struct AttachPeerRegistry {
    peers: parking_lot::Mutex<HashMap<(SocketAddr, SocketAddr), AttachPeer>>,
    len_tx: watch::Sender<usize>,
}

#[derive(Clone, Copy)]
struct AttachPeer {
    device_key: [u8; 32],
    /// Whether the session reached this machine through the relay, not a LAN or WebRTC attach.
    relayed: bool,
}

/// Removes its connection from the registry on drop.
pub struct AttachPeerGuard {
    registry: Weak<AttachPeerRegistry>,
    key: (SocketAddr, SocketAddr),
}

impl Drop for AttachPeerGuard {
    fn drop(&mut self) {
        if let Some(registry) = self.registry.upgrade() {
            let mut peers = registry.peers.lock();
            peers.remove(&self.key);
            registry.len_tx.send_replace(peers.len());
        }
    }
}

impl AttachPeerRegistry {
    /// The one registry of this process. The relay client opens attach gateway connections
    /// without a handle on the gateway state, so the state points at this same registry.
    pub fn process() -> Arc<Self> {
        static REGISTRY: OnceLock<Arc<AttachPeerRegistry>> = OnceLock::new();
        Arc::clone(REGISTRY.get_or_init(Arc::default))
    }

    pub fn register(
        self: &Arc<Self>,
        local: SocketAddr,
        gateway: SocketAddr,
        device_key: [u8; 32],
    ) -> AttachPeerGuard {
        self.insert(
            local,
            gateway,
            AttachPeer {
                device_key,
                relayed: false,
            },
        )
    }

    fn insert(
        self: &Arc<Self>,
        local: SocketAddr,
        gateway: SocketAddr,
        peer: AttachPeer,
    ) -> AttachPeerGuard {
        let mut peers = self.peers.lock();
        peers.insert((local, gateway), peer);
        self.len_tx.send_replace(peers.len());
        AttachPeerGuard {
            registry: Arc::downgrade(self),
            key: (local, gateway),
        }
    }

    /// The device key of the attach session that opened the connection `peer` -> `gateway`.
    pub fn device_key(&self, peer: SocketAddr, gateway: SocketAddr) -> Option<[u8; 32]> {
        self.peers
            .lock()
            .get(&(peer, gateway))
            .map(|peer| peer.device_key)
    }

    /// [`Self::device_key`], only for a session the relay carried.
    pub fn relayed_device_key(&self, peer: SocketAddr, gateway: SocketAddr) -> Option<[u8; 32]> {
        self.peers
            .lock()
            .get(&(peer, gateway))
            .filter(|peer| peer.relayed)
            .map(|peer| peer.device_key)
    }

    /// Observes the entry count; lets callers await a registration or removal.
    pub fn subscribe_len(&self) -> watch::Receiver<usize> {
        self.len_tx.subscribe()
    }
}

/// A loopback gateway connection that stays registered in an [`AttachPeerRegistry`] for exactly
/// as long as it is open. The registration lives in the stream, so under FXMUX1 each channel's
/// gateway connection is registered until that channel closes.
pub struct RegisteredGatewayStream<S> {
    inner: S,
    _registration: AttachPeerGuard,
}

/// Opens the loopback gateway connection for one attach-session request (or one FXMUX1 channel)
/// and registers it with `device_key` right after connect, before its first byte, so the gateway
/// never sees a request on an unregistered attach connection (D1.12).
pub async fn connect_registered_gateway<A: ToSocketAddrs>(
    gateway_addr: A,
    device_key: [u8; 32],
    registry: &Arc<AttachPeerRegistry>,
) -> std::io::Result<RegisteredGatewayStream<TcpStream>> {
    open_gateway(
        gateway_addr,
        AttachPeer {
            device_key,
            relayed: false,
        },
        registry,
    )
    .await
}

/// [`connect_registered_gateway`] for an attach session the relay carried.
pub async fn connect_relayed_gateway<A: ToSocketAddrs>(
    gateway_addr: A,
    device_key: [u8; 32],
    registry: &Arc<AttachPeerRegistry>,
) -> std::io::Result<RegisteredGatewayStream<TcpStream>> {
    open_gateway(
        gateway_addr,
        AttachPeer {
            device_key,
            relayed: true,
        },
        registry,
    )
    .await
}

async fn open_gateway<A: ToSocketAddrs>(
    gateway_addr: A,
    peer: AttachPeer,
    registry: &Arc<AttachPeerRegistry>,
) -> std::io::Result<RegisteredGatewayStream<TcpStream>> {
    let gateway = TcpStream::connect(gateway_addr).await?;
    gateway.set_nodelay(true)?;
    let registration = registry.insert(gateway.local_addr()?, gateway.peer_addr()?, peer);
    Ok(RegisteredGatewayStream {
        inner: gateway,
        _registration: registration,
    })
}

impl<S: AsyncRead + Unpin> AsyncRead for RegisteredGatewayStream<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for RegisteredGatewayStream<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, data)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

/// Decides how a data session is carried. `opaque` comes from the control notice that
/// announced the session; `authorize` receives the initiator's static attach key and is
/// the caller's policy for whether that device may attach to this machine.
pub async fn establish_session<S, F>(
    stream: S,
    opaque: bool,
    attach: Option<&AttachIdentity>,
    machine_id: &str,
    session_id: &str,
    enrollment_epoch: &str,
    authorize: F,
) -> Result<SessionTransport<S>, AttachError>
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: Fn(&[u8; 32]) -> bool + Send,
{
    if !opaque {
        return Ok(SessionTransport::Plain(stream));
    }
    let attach = attach.ok_or(AttachError::BadKeyEncoding)?;
    let responder = AttachResponder::new(attach, machine_id, session_id, enrollment_epoch)?;
    let (secure, device_key) = responder.accept(stream, authorize).await?;
    Ok(SessionTransport::Attached { secure, device_key })
}

/// Serves a completed attach session: an FXMUX1 mux when its first frame asks for one, and
/// otherwise one proxied HTTP/1.1 connection.
pub async fn serve_secure_gateway<S, G, F, Fut>(
    secure: SecureStream<S>,
    connect_gateway: F,
) -> Result<(), AttachError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    G: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = std::io::Result<G>> + Send + 'static,
{
    serve_gateway(secure, None, connect_gateway).await
}

/// [`serve_secure_gateway`] for a caller that knows who attached: such a session may also open or
/// resume a mux that outlives it (FXMUX2, D9). WebRTC sessions do not offer it (D17).
pub async fn serve_resumable_gateway<S, G, F, Fut>(
    secure: SecureStream<S>,
    owner: ResumeOwner,
    connect_gateway: F,
) -> Result<(), AttachError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    G: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = std::io::Result<G>> + Send + 'static,
{
    serve_gateway(
        secure,
        Some((ResumeHost::process(), owner)),
        connect_gateway,
    )
    .await
}

pub async fn serve_gateway<S, G, F, Fut>(
    mut secure: SecureStream<S>,
    resume: Option<(Arc<ResumeHost>, ResumeOwner)>,
    connect_gateway: F,
) -> Result<(), AttachError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    G: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = std::io::Result<G>> + Send + 'static,
{
    let first = match secure.recv_frame().await {
        Ok(frame) => frame,
        Err(AttachError::StreamClosed) => return Ok(()),
        Err(error) => return Err(error),
    };
    if first.as_slice() == crate::relay_mux::RELAY_MUX_HELLO {
        secure
            .send_frame(crate::relay_mux::RELAY_MUX_HELLO_OK)
            .await?;
        return crate::relay_mux::serve_mux(
            secure,
            connect_gateway,
            crate::relay_mux::RELAY_MUX_IDLE_TIMEOUT,
        )
        .await;
    }
    if first.starts_with(crate::relay_mux::RELAY_MUX_RESUME_HELLO) {
        if let Some((host, owner)) = resume {
            return crate::relay_mux::serve_resumable_session(
                secure,
                &first,
                &host,
                owner,
                connect_gateway,
            )
            .await;
        }
    }
    let mut gateway = connect_gateway()
        .await
        .map_err(|_| AttachError::StreamClosed)?;
    gateway
        .write_all(&first)
        .await
        .map_err(|_| AttachError::StreamClosed)?;
    proxy_secure_to_gateway(secure, gateway).await
}

/// Carries a completed attach session to the local gateway: frames arriving from the
/// peer are written to `gateway`, and bytes read from `gateway` are sent back as frames.
/// Nothing is interpreted on the way through, so the gateway only ever sees plaintext.
pub async fn proxy_secure_to_gateway<S, T>(
    secure: SecureStream<S>,
    gateway: T,
) -> Result<(), AttachError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut stream_rx, mut stream_tx) = tokio::io::split(secure.inner);
    let (mut gateway_rx, mut gateway_tx) = tokio::io::split(gateway);
    let transport = std::sync::Arc::new(std::sync::Mutex::new(secure.transport));

    const SCRATCH_RETAIN_BYTES: usize = 64 * 1024;
    let t_rx = transport.clone();
    // The peer closing its tunnel between frames is the normal end of a session (every
    // relay request or attach ends that way). It used to surface as ATTACH_STREAM_CLOSED and
    // was logged as a failed data channel once per session (2026-10-28: 927 warnings, one per
    // distinct session).
    let to_gateway = async move {
        let mut plaintext = Vec::with_capacity(16 * 1024);
        while let Some(frame) = ferryx_attach_core::crypto::read_frame_or_end(
            &mut stream_rx,
            ferryx_attach_core::crypto::MAX_ATTACH_FRAME + 16,
        )
        .await
        .inspect_err(|error| tracing::debug!(%error, "e2e splice: peer read failed"))?
        {
            let needed = frame.len().max(1);
            if plaintext.len() < needed {
                plaintext.resize(needed, 0);
            }
            let read = {
                let mut t = t_rx.lock().unwrap();
                t.read_message(&frame, &mut plaintext[..needed])
                    .map_err(|e| AttachError::DecryptFailed(e.to_string()))?
            };
            gateway_tx
                .write_all(&plaintext[..read])
                .await
                .map_err(|error| {
                    tracing::debug!(%error, "e2e splice: gateway write failed");
                    AttachError::StreamClosed
                })?;
            if plaintext.capacity() > SCRATCH_RETAIN_BYTES {
                plaintext.clear();
                plaintext.shrink_to(SCRATCH_RETAIN_BYTES);
            }
        }
        Ok::<(), AttachError>(())
    };

    let t_tx = transport;
    let from_gateway = async move {
        let mut buffer = vec![0u8; 16 * 1024];
        let mut cipher = vec![0u8; 16 * 1024 + 16];
        loop {
            let n = gateway_rx.read(&mut buffer).await.map_err(|error| {
                tracing::debug!(%error, "e2e splice: gateway read failed");
                AttachError::StreamClosed
            })?;
            if n == 0 {
                break;
            }
            let plaintext = &buffer[..n];
            let needed = plaintext.len() + 16;
            if cipher.len() < needed {
                cipher.resize(needed, 0);
            }
            let written = {
                let mut t = t_tx.lock().unwrap();
                t.write_message(plaintext, &mut cipher[..needed])
                    .map_err(|e| AttachError::DecryptFailed(e.to_string()))?
            };
            ferryx_attach_core::crypto::write_frame(&mut stream_tx, &cipher[..written])
                .await
                .inspect_err(|error| tracing::debug!(%error, "e2e splice: peer write failed"))?;
            if cipher.capacity() > SCRATCH_RETAIN_BYTES {
                cipher.clear();
                cipher.shrink_to(SCRATCH_RETAIN_BYTES);
            }
        }
        Ok::<(), AttachError>(())
    };

    tokio::select! {
        res1 = to_gateway => res1,
        res2 = from_gateway => res2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    use ferryx_attach_core::crypto::AttachInitiator;
    use std::time::Duration;

    fn attach_identity() -> AttachIdentity {
        let secret = x25519_dalek::StaticSecret::random_from_rng(rand::rngs::OsRng);
        AttachIdentity {
            public_key: STANDARD.encode(x25519_dalek::PublicKey::from(&secret).as_bytes()),
            private_key: STANDARD.encode(secret.to_bytes()),
        }
    }

    #[tokio::test]
    async fn a_legacy_session_stays_plain() {
        let (client, server) = tokio::io::duplex(4096);
        let transport = establish_session(server, false, None, "machine-1", "s1", "1", |_| true)
            .await
            .expect("plain session");
        assert!(!transport.is_attached());
        drop(client);
    }

    #[tokio::test]
    async fn an_opaque_session_only_carries_decrypted_bytes() {
        let machine = attach_identity();
        let device_secret = x25519_dalek::StaticSecret::random_from_rng(rand::rngs::OsRng);
        let device_public =
            STANDARD.encode(x25519_dalek::PublicKey::from(&device_secret).as_bytes());
        let device_private = device_secret.to_bytes();

        let (client, server) = tokio::io::duplex(64 * 1024);
        let responder_task = tokio::spawn({
            let machine = machine.clone();
            async move {
                establish_session(server, true, Some(&machine), "machine-1", "s1", "2", {
                    let expected = STANDARD.decode(&device_public).expect("device key");
                    move |key: &[u8; 32]| key.as_slice() == expected.as_slice()
                })
                .await
            }
        });

        let initiator =
            AttachInitiator::new(&device_private, &machine.public_key, "machine-1", "s1", "2")
                .expect("initiator");
        let (mut secure, _) = initiator.connect(client).await.expect("handshake");
        secure
            .send_frame(b"GET / HTTP/1.1\r\n")
            .await
            .expect("send");

        let transport = responder_task.await.expect("join").expect("opaque session");
        assert!(transport.is_attached());
        let SessionTransport::Attached {
            secure: mut secure_server,
            ..
        } = transport
        else {
            panic!("expected an attached transport");
        };
        let received = secure_server.recv_frame().await.expect("recv");
        assert_eq!(received, b"GET / HTTP/1.1\r\n");
    }

    #[tokio::test]
    async fn an_opaque_session_refuses_an_unknown_device() {
        let machine = attach_identity();
        let stranger_secret = x25519_dalek::StaticSecret::random_from_rng(rand::rngs::OsRng);
        let stranger_private = stranger_secret.to_bytes();

        let (client, server) = tokio::io::duplex(64 * 1024);
        let responder_task = tokio::spawn({
            let machine = machine.clone();
            async move {
                establish_session(server, true, Some(&machine), "machine-1", "s1", "2", |_| {
                    false
                })
                .await
            }
        });

        let initiator = AttachInitiator::new(
            &stranger_private,
            &machine.public_key,
            "machine-1",
            "s1",
            "2",
        )
        .expect("initiator");
        let outcome = initiator.connect(client).await;
        let responder = responder_task.await.expect("join");
        assert!(
            outcome.is_err() || responder.is_err(),
            "an unknown device must not attach"
        );
    }

    #[tokio::test]
    async fn a_proxied_session_moves_plaintext_both_ways() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let machine = attach_identity();
        let device_secret = x25519_dalek::StaticSecret::random_from_rng(rand::rngs::OsRng);
        let device_private = device_secret.to_bytes();

        let (client, server) = tokio::io::duplex(64 * 1024);
        let responder_task = tokio::spawn({
            let machine = machine.clone();
            async move {
                establish_session(server, true, Some(&machine), "machine-1", "s1", "2", |_| {
                    true
                })
                .await
            }
        });
        let initiator =
            AttachInitiator::new(&device_private, &machine.public_key, "machine-1", "s1", "2")
                .expect("initiator");
        let (mut secure_client, _) = initiator.connect(client).await.expect("handshake");

        let transport = responder_task.await.expect("join").expect("session");
        let SessionTransport::Attached {
            secure: secure_server,
            ..
        } = transport
        else {
            panic!("expected an attached transport");
        };
        let (mut gateway_peer, gateway_local) = tokio::io::duplex(64 * 1024);
        let proxy =
            tokio::spawn(
                async move { proxy_secure_to_gateway(secure_server, gateway_local).await },
            );

        secure_client
            .send_frame(b"GET / HTTP/1.1\r\n")
            .await
            .expect("client frame");
        let mut from_peer = Vec::new();
        let mut buffer = [0u8; 64];
        while from_peer.len() < 16 {
            let read = tokio::time::timeout(Duration::from_secs(5), gateway_peer.read(&mut buffer))
                .await
                .expect("gateway read timed out")
                .expect("gateway read");
            assert!(read > 0, "gateway closed early");
            from_peer.extend_from_slice(&buffer[..read]);
        }
        assert_eq!(&from_peer[..16], b"GET / HTTP/1.1\r\n");

        gateway_peer
            .write_all(b"HTTP/1.1 200 OK\r\n")
            .await
            .expect("gateway write");
        let reply = tokio::time::timeout(Duration::from_secs(5), secure_client.recv_frame())
            .await
            .expect("client read timed out")
            .expect("client read");
        assert_eq!(reply, b"HTTP/1.1 200 OK\r\n");

        proxy.abort();
    }

    #[tokio::test]
    async fn a_peer_that_closes_between_frames_ends_the_session_cleanly() {
        use tokio::io::AsyncReadExt;

        let machine = attach_identity();
        let device_secret = x25519_dalek::StaticSecret::random_from_rng(rand::rngs::OsRng);
        let device_private = device_secret.to_bytes();
        let (client, server) = tokio::io::duplex(64 * 1024);
        let responder_task = tokio::spawn({
            let machine = machine.clone();
            async move {
                establish_session(server, true, Some(&machine), "machine-1", "s1", "2", |_| {
                    true
                })
                .await
            }
        });
        let initiator =
            AttachInitiator::new(&device_private, &machine.public_key, "machine-1", "s1", "2")
                .expect("initiator");
        let (mut secure_client, _) = initiator.connect(client).await.expect("handshake");
        let SessionTransport::Attached {
            secure: secure_server,
            ..
        } = responder_task.await.expect("join").expect("session")
        else {
            panic!("expected an attached transport");
        };
        // The gateway stays open, as a loopback gateway does after a response.
        let (mut gateway_peer, gateway_local) = tokio::io::duplex(64 * 1024);
        let proxy =
            tokio::spawn(
                async move { proxy_secure_to_gateway(secure_server, gateway_local).await },
            );

        secure_client
            .send_frame(b"GET / HTTP/1.1\r\n")
            .await
            .expect("client frame");
        let mut buffer = [0u8; 16];
        tokio::time::timeout(Duration::from_secs(5), gateway_peer.read_exact(&mut buffer))
            .await
            .expect("gateway read timed out")
            .expect("gateway read");
        // The client finishes and closes its tunnel at a frame boundary.
        drop(secure_client);

        let ended = tokio::time::timeout(Duration::from_secs(5), proxy)
            .await
            .expect("proxy did not end")
            .expect("join");
        assert_eq!(ended, Ok(()), "a finished session is not a failure");
    }

    #[tokio::test]
    async fn a_peer_that_closes_inside_a_frame_is_still_a_failure() {
        use tokio::io::AsyncWriteExt;

        let (mut client, mut server) = tokio::io::duplex(64);
        client
            .write_all(&[0, 0, 0, 9, 1, 2])
            .await
            .expect("partial frame");
        drop(client);
        assert_eq!(
            ferryx_attach_core::crypto::read_frame_or_end(&mut server, 64).await,
            Err(AttachError::StreamClosed)
        );
        let (client, mut server) = tokio::io::duplex(64);
        drop(client);
        assert_eq!(
            ferryx_attach_core::crypto::read_frame_or_end(&mut server, 64).await,
            Ok(None)
        );
    }

    #[tokio::test]
    async fn an_opaque_session_without_an_attach_key_fails() {
        let (client, server) = tokio::io::duplex(4096);
        let outcome = establish_session(server, true, None, "machine-1", "s1", "2", |_| true).await;
        assert!(outcome.is_err());
        drop(client);
    }

    #[tokio::test]
    async fn attached_session_exposes_device_key() {
        let machine = attach_identity();
        let device_secret = x25519_dalek::StaticSecret::random_from_rng(rand::rngs::OsRng);
        let device_public = *x25519_dalek::PublicKey::from(&device_secret).as_bytes();
        let (client, server) = tokio::io::duplex(64 * 1024);
        let responder = tokio::spawn({
            let machine = machine.clone();
            async move {
                establish_session(server, true, Some(&machine), "machine-1", "s1", "2", |_| {
                    true
                })
                .await
            }
        });
        let initiator = AttachInitiator::new(
            &device_secret.to_bytes(),
            &machine.public_key,
            "machine-1",
            "s1",
            "2",
        )
        .expect("initiator");
        let (_client_secure, _) = initiator.connect(client).await.expect("handshake");
        let SessionTransport::Attached { device_key, .. } =
            responder.await.expect("join").expect("session")
        else {
            panic!("expected an attached transport");
        };
        assert_eq!(
            device_key, device_public,
            "the initiator's static key names the device"
        );
    }

    #[tokio::test]
    async fn attach_peer_registry_deregisters_on_drop() {
        let registry = Arc::new(AttachPeerRegistry::default());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gateway = listener.local_addr().unwrap();
        let accepted = tokio::spawn(async move { listener.accept().await });
        let stream = connect_registered_gateway(gateway, [7; 32], &registry)
            .await
            .expect("gateway connection");
        let (_socket, peer) = accepted.await.expect("join").expect("accept");
        // The address the gateway reports for its peer is the registered one.
        assert_eq!(registry.device_key(peer, gateway), Some([7; 32]));
        assert_eq!(registry.relayed_device_key(peer, gateway), None);
        let other_gateway: SocketAddr = "127.0.0.1:9".parse().unwrap();
        assert_eq!(registry.device_key(peer, other_gateway), None);

        drop(stream);
        assert_eq!(
            registry.device_key(peer, gateway),
            None,
            "closing deregisters"
        );

        // A registration that outlives its registry is dropped harmlessly.
        let late = registry.register(peer, gateway, [8; 32]);
        drop(registry);
        drop(late);
    }

    #[tokio::test]
    async fn only_a_relay_session_has_a_relayed_device_key() {
        let registry = Arc::new(AttachPeerRegistry::default());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gateway = listener.local_addr().unwrap();
        let stream = connect_relayed_gateway(gateway, [9; 32], &registry)
            .await
            .expect("gateway connection");
        let peer = stream.inner.local_addr().unwrap();
        assert_eq!(registry.device_key(peer, gateway), Some([9; 32]));
        assert_eq!(registry.relayed_device_key(peer, gateway), Some([9; 32]));
        drop(stream);
        assert_eq!(registry.relayed_device_key(peer, gateway), None);
    }

    /// Every FXMUX1 channel opens its own gateway connection, and each stays registered with the
    /// session's device key until that channel's connection closes (D1.12).
    #[tokio::test]
    async fn mux_streams_each_registered_until_close() {
        use crate::relay_mux::RelayMuxClient;

        let registry = Arc::new(AttachPeerRegistry::default());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gateway = listener.local_addr().unwrap();
        let (peers_tx, mut peers_rx) = tokio::sync::mpsc::unbounded_channel();
        // The gateway reports each connection's peer and echoes until the peer half-closes.
        tokio::spawn(async move {
            while let Ok((mut socket, peer)) = listener.accept().await {
                let _ = peers_tx.send(peer);
                tokio::spawn(async move {
                    let mut buffer = [0u8; 1024];
                    while let Ok(read @ 1..) = socket.read(&mut buffer).await {
                        if socket.write_all(&buffer[..read]).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });

        let machine = attach_identity();
        let device_secret = x25519_dalek::StaticSecret::random_from_rng(rand::rngs::OsRng);
        let expected_key = *x25519_dalek::PublicKey::from(&device_secret).as_bytes();
        let (client, server) = tokio::io::duplex(256 * 1024);
        tokio::spawn({
            let machine = machine.clone();
            let registry = Arc::clone(&registry);
            async move {
                let SessionTransport::Attached { secure, device_key } =
                    establish_session(server, true, Some(&machine), "machine-1", "s1", "2", |_| {
                        true
                    })
                    .await
                    .expect("session")
                else {
                    panic!("expected an attached transport");
                };
                serve_secure_gateway(secure, move || {
                    let registry = Arc::clone(&registry);
                    async move { connect_registered_gateway(gateway, device_key, &registry).await }
                })
                .await
            }
        });
        let initiator = AttachInitiator::new(
            &device_secret.to_bytes(),
            &machine.public_key,
            "machine-1",
            "s1",
            "2",
        )
        .expect("initiator");
        let (client_secure, _) = initiator.connect(client).await.expect("handshake");
        let mux = RelayMuxClient::handshake(
            client_secure,
            Duration::from_secs(30),
            Duration::from_secs(90),
        )
        .await
        .expect("mux handshake");
        let mut registered = registry.subscribe_len();

        // One channel at a time, so each gateway peer reported belongs to the channel just opened.
        let mut streams = Vec::new();
        let mut peers = Vec::new();
        for payload in [b"one", b"two"] {
            let mut stream = mux.open_stream().expect("channel");
            stream.write_all(payload).await.expect("write");
            let mut echo = [0u8; 3];
            tokio::time::timeout(Duration::from_secs(5), stream.read_exact(&mut echo))
                .await
                .expect("echo in time")
                .expect("echo");
            assert_eq!(&echo, payload);
            peers.push(peers_rx.recv().await.expect("gateway peer"));
            streams.push(stream);
        }
        for peer in &peers {
            assert_eq!(registry.device_key(*peer, gateway), Some(expected_key));
        }

        // Closing one channel ends only that channel's registration.
        streams[0].shutdown().await.expect("close first");
        tokio::time::timeout(Duration::from_secs(5), registered.wait_for(|len| *len == 1))
            .await
            .expect("first channel deregistered in time")
            .expect("registry alive");
        assert_eq!(registry.device_key(peers[0], gateway), None);
        assert_eq!(registry.device_key(peers[1], gateway), Some(expected_key));

        streams[1].shutdown().await.expect("close second");
        tokio::time::timeout(Duration::from_secs(5), registered.wait_for(|len| *len == 0))
            .await
            .expect("second channel deregistered in time")
            .expect("registry alive");
        mux.mark_dead();
    }
}
