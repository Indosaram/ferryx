//! Loopback attach sessions for tests of the mux transport and of its callers.

use crate::relay_mux::RelayMuxClient;
use crate::session_transport::{establish_session, serve_secure_gateway, SessionTransport};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use ferryx_attach_core::crypto::{AttachInitiator, SecureStream};
use ferryx_attach_core::identity::AttachIdentity;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub fn random_attach_identity() -> AttachIdentity {
    let secret = x25519_dalek::StaticSecret::random_from_rng(rand::rngs::OsRng);
    AttachIdentity {
        public_key: STANDARD.encode(x25519_dalek::PublicKey::from(&secret).as_bytes()),
        private_key: STANDARD.encode(secret.to_bytes()),
    }
}

pub async fn make_mux_pair() -> (Arc<RelayMuxClient>, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                while let Ok(n) = s.read(&mut buf).await {
                    if n == 0 || s.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            });
        }
    });

    let machine = random_attach_identity();
    let dev_secret = x25519_dalek::StaticSecret::random_from_rng(rand::rngs::OsRng);
    let dev_priv = dev_secret.to_bytes();
    let (client_io, server_io) = tokio::io::duplex(256 * 1024);

    let server_task = tokio::spawn({
        let machine = machine.clone();
        async move {
            let SessionTransport::Attached { secure, .. } =
                establish_session(server_io, true, Some(&machine), "m1", "s1", "1", |_| true)
                    .await
                    .unwrap()
            else {
                panic!("expected attached")
            };
            let _ = serve_secure_gateway(secure, move || async move {
                tokio::net::TcpStream::connect(addr).await
            })
            .await;
        }
    });

    let initiator = AttachInitiator::new(&dev_priv, &machine.public_key, "m1", "s1", "1").unwrap();
    let (client_secure, _) = initiator.connect(client_io).await.unwrap();
    let mux = RelayMuxClient::handshake(
        client_secure,
        Duration::from_secs(30),
        Duration::from_secs(90),
    )
    .await
    .unwrap();
    (mux, server_task)
}

/// A mux whose host is `delay` away: everything it sends after the handshake arrives that late.
/// It opens no gateway, so only pings are answered.
pub async fn make_delayed_mux(delay: Duration) -> Arc<RelayMuxClient> {
    let machine = random_attach_identity();
    let dev_secret = x25519_dalek::StaticSecret::random_from_rng(rand::rngs::OsRng);
    let dev_priv = dev_secret.to_bytes();
    let (client_io, client_side) = tokio::io::duplex(256 * 1024);
    let (host_side, server_io) = tokio::io::duplex(256 * 1024);
    let (mut from_client, mut to_client) = tokio::io::split(client_side);
    let (mut from_host, mut to_host) = tokio::io::split(host_side);
    let lag_ms = Arc::new(AtomicU64::new(0));
    let (chunks_tx, mut chunks) =
        tokio::sync::mpsc::unbounded_channel::<(tokio::time::Instant, Vec<u8>)>();
    tokio::spawn(async move { tokio::io::copy(&mut from_client, &mut to_host).await });
    tokio::spawn({
        let lag_ms = Arc::clone(&lag_ms);
        async move {
            let mut buf = vec![0u8; 16 * 1024];
            while let Ok(n @ 1..) = from_host.read(&mut buf).await {
                let lag = Duration::from_millis(lag_ms.load(Ordering::SeqCst));
                if chunks_tx
                    .send((tokio::time::Instant::now() + lag, buf[..n].to_vec()))
                    .is_err()
                {
                    break;
                }
            }
        }
    });
    tokio::spawn(async move {
        while let Some((due, chunk)) = chunks.recv().await {
            tokio::time::sleep_until(due).await;
            if to_client.write_all(&chunk).await.is_err() {
                break;
            }
        }
    });
    tokio::spawn({
        let machine = machine.clone();
        async move {
            let SessionTransport::Attached { secure, .. } =
                establish_session(server_io, true, Some(&machine), "m1", "s1", "1", |_| true)
                    .await
                    .unwrap()
            else {
                panic!("expected attached")
            };
            let _ = serve_secure_gateway(secure, || async {
                Err::<tokio::io::DuplexStream, _>(std::io::Error::other("no gateway"))
            })
            .await;
        }
    });

    let initiator = AttachInitiator::new(&dev_priv, &machine.public_key, "m1", "s1", "1").unwrap();
    let (client_secure, _) = initiator.connect(client_io).await.unwrap();
    let mux = RelayMuxClient::handshake(
        client_secure,
        Duration::from_secs(30),
        Duration::from_secs(90),
    )
    .await
    .unwrap();
    lag_ms.store(delay.as_millis() as u64, Ordering::SeqCst);
    mux
}

pub async fn encrypted_pair() -> (
    SecureStream<tokio::io::DuplexStream>,
    SecureStream<tokio::io::DuplexStream>,
) {
    let machine = random_attach_identity();
    let device_secret = x25519_dalek::StaticSecret::random_from_rng(rand::rngs::OsRng);
    let device_private = device_secret.to_bytes();
    let (client_io, server_io) = tokio::io::duplex(256 * 1024);

    let server_task = tokio::spawn({
        let machine = machine.clone();
        async move {
            match establish_session(server_io, true, Some(&machine), "m1", "s1", "1", |_| true)
                .await
                .expect("responder")
            {
                SessionTransport::Attached { secure, .. } => secure,
                SessionTransport::Plain(_) => panic!("expected encrypted transport"),
            }
        }
    });

    let initiator =
        AttachInitiator::new(&device_private, &machine.public_key, "m1", "s1", "1").unwrap();
    let (client_secure, _) = initiator.connect(client_io).await.expect("initiator");
    let server_secure = server_task.await.expect("server join");
    (client_secure, server_secure)
}
