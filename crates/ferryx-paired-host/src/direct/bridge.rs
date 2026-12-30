use super::datagram::{DatagramMux, DirectDatagramPeer, LoopbackPeerRegistry};
use quinn::{Connection, RecvStream, SendStream};
use std::net::SocketAddr;
use std::sync::Arc;
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio::task::{JoinHandle, JoinSet};

pub const MAX_CONCURRENT_BRIDGE_STREAMS: usize = 512;
/// Copy buffer size per direction for TCP <-> QUIC stream forwarding (64 KiB).
pub const BRIDGE_COPY_BUFFER_BYTES: usize = 64 * 1024;
/// How long a closed connection's TCP bridge waits for its streams to reset their peers before
/// aborting the ones still stuck on a local write.
const STREAM_DRAIN_BUDGET: std::time::Duration = std::time::Duration::from_secs(1);

#[derive(Debug, Error)]
pub enum BridgeError {
    #[error("I/O error during bridge operation: {0}")]
    Io(#[from] std::io::Error),
    #[error("QUIC connection error: {0}")]
    Quic(#[from] quinn::ConnectionError),
    #[error("QUIC stream error: {0}")]
    QuicStream(String),
}

pub fn bridge_quic_connection_to_tcp(
    connection: Connection,
    local_gateway_addr: SocketAddr,
) -> JoinHandle<Result<(), BridgeError>> {
    bridge_quic_connection_to_tcp_with_registry(connection, local_gateway_addr, None)
}

/// Like [`bridge_quic_connection_to_tcp`], but each bridged TCP connection's loopback source
/// address is published in `registry` (with `connection` and its datagram mux) for as long as
/// that stream is forwarded, so the local gateway can find the direct peer behind a request.
pub fn bridge_quic_connection_to_tcp_with_registry(
    connection: Connection,
    local_gateway_addr: SocketAddr,
    registry: Option<(Arc<LoopbackPeerRegistry>, Arc<DatagramMux>)>,
) -> JoinHandle<Result<(), BridgeError>> {
    tokio::spawn(async move {
        let mut join_set = JoinSet::new();
        let semaphore = Arc::new(Semaphore::new(MAX_CONCURRENT_BRIDGE_STREAMS));

        loop {
            while let Some(reaped) = join_set.try_join_next() {
                if let Err(e) = reaped {
                    tracing::debug!("Bridge child stream task ended with error: {e}");
                }
            }

            tokio::select! {
                accept_res = connection.accept_bi() => {
                    match accept_res {
                        Ok((send, recv)) => {
                            let permit = match semaphore.clone().try_acquire_owned() {
                                Ok(p) => p,
                                Err(_) => {
                                    tracing::warn!("Max concurrent direct bridge streams reached, dropping stream");
                                    continue;
                                }
                            };
                            let peer = registry.as_ref().map(|(reg, mux)| {
                                (
                                    Arc::clone(reg),
                                    DirectDatagramPeer {
                                        connection: connection.clone(),
                                        mux: Arc::clone(mux),
                                    },
                                )
                            });
                            join_set.spawn(async move {
                                let _permit = permit;
                                if let Err(e) = forward_quic_to_tcp(send, recv, local_gateway_addr, peer).await {
                                    tracing::debug!("Error forwarding QUIC to TCP: {e}");
                                }
                            });
                        }
                        Err(e) => {
                            return Err(BridgeError::Quic(e));
                        }
                    }
                }
                Some(task_res) = join_set.join_next(), if !join_set.is_empty() => {
                    if let Err(e) = task_res {
                        tracing::debug!("Bridge child stream task ended with error: {e}");
                    }
                }
            }
        }
    })
}

pub fn bridge_tcp_listener_to_quic(
    listener: TcpListener,
    connection: Connection,
) -> JoinHandle<Result<(), BridgeError>> {
    tokio::spawn(async move {
        let mut join_set = JoinSet::new();
        let semaphore = Arc::new(Semaphore::new(MAX_CONCURRENT_BRIDGE_STREAMS));

        loop {
            while let Some(reaped) = join_set.try_join_next() {
                if let Err(e) = reaped {
                    tracing::debug!("Bridge child stream task ended with error: {e}");
                }
            }

            tokio::select! {
                _ = connection.closed() => {
                    tracing::debug!("QUIC connection closed, stopping TCP bridge listener");
                    // Each stream sees the loss on its own and resets its TCP peer; dropping the
                    // set first would abort them, and an aborted stream closes with a clean FIN.
                    let drained = async { while join_set.join_next().await.is_some() {} };
                    let _ = tokio::time::timeout(STREAM_DRAIN_BUDGET, drained).await;
                    break;
                }
                accept_res = listener.accept() => {
                    match accept_res {
                        Ok((tcp_stream, _)) => {
                            let permit = match semaphore.clone().try_acquire_owned() {
                                Ok(p) => p,
                                Err(_) => {
                                    tracing::warn!("Max concurrent direct bridge streams reached, dropping TCP connection");
                                    continue;
                                }
                            };
                            let conn = connection.clone();
                            join_set.spawn(async move {
                                let _permit = permit;
                                if let Err(e) = forward_tcp_to_quic(tcp_stream, conn).await {
                                    tracing::debug!("Error forwarding TCP to QUIC: {e}");
                                }
                            });
                        }
                        Err(e) => {
                            return Err(BridgeError::Io(e));
                        }
                    }
                }
                Some(task_res) = join_set.join_next(), if !join_set.is_empty() => {
                    if let Err(e) = task_res {
                        tracing::debug!("Bridge child stream task ended with error: {e}");
                    }
                }
            }
        }

        Ok(())
    })
}

async fn forward_quic_to_tcp(
    mut send_stream: SendStream,
    mut recv_stream: RecvStream,
    local_gateway_addr: SocketAddr,
    peer: Option<(Arc<LoopbackPeerRegistry>, DirectDatagramPeer)>,
) -> Result<(), BridgeError> {
    let tcp_stream = TcpStream::connect(local_gateway_addr).await?;
    // Nagle off like every other gateway leg: keystrokes must not wait on delayed ACKs.
    tcp_stream.set_nodelay(true)?;
    // Registered before any byte is pumped, so the gateway can resolve the peer on its first read.
    let _peer_guard = match peer {
        Some((registry, peer)) => Some(registry.register(tcp_stream.local_addr()?, peer)),
        None => None,
    };
    let (mut tcp_read, mut tcp_write) = tcp_stream.into_split();

    let quic_to_tcp = async {
        let mut buf = vec![0u8; BRIDGE_COPY_BUFFER_BYTES];
        loop {
            match recv_stream.read(&mut buf).await {
                Ok(Some(n)) => {
                    tcp_write.write_all(&buf[..n]).await?;
                }
                Ok(None) => {
                    tcp_write.shutdown().await?;
                    break;
                }
                Err(e) => {
                    return Err(BridgeError::QuicStream(e.to_string()));
                }
            }
        }
        Ok::<(), BridgeError>(())
    };

    let tcp_to_quic = async {
        let mut buf = vec![0u8; BRIDGE_COPY_BUFFER_BYTES];
        loop {
            let n = tcp_read.read(&mut buf).await?;
            if n == 0 {
                let _ = send_stream.finish();
                break;
            }
            send_stream
                .write_all(&buf[..n])
                .await
                .map_err(|e| BridgeError::QuicStream(e.to_string()))?;
        }
        Ok::<(), BridgeError>(())
    };

    tokio::try_join!(quic_to_tcp, tcp_to_quic)?;
    Ok(())
}

/// Carries one local TCP connection over a new QUIC stream. When the QUIC side fails (the direct
/// path died under the stream), the TCP peer gets a reset, not the clean FIN it gets when the far
/// end finishes: a FIN reads as a complete, possibly empty, answer, while a reset is a transport
/// error the local client fails over on.
async fn forward_tcp_to_quic(
    mut tcp_stream: TcpStream,
    connection: Connection,
) -> Result<(), BridgeError> {
    let result = pump_tcp_over_quic(&mut tcp_stream, &connection).await;
    if result.is_err() {
        if let Err(error) = tcp_stream.set_zero_linger() {
            tracing::debug!(%error, "direct bridge could not arm a TCP reset");
        }
    }
    result
}

async fn pump_tcp_over_quic(
    tcp_stream: &mut TcpStream,
    connection: &Connection,
) -> Result<(), BridgeError> {
    let _ = tcp_stream.set_nodelay(true);
    let (mut send_stream, mut recv_stream) = connection
        .open_bi()
        .await
        .map_err(|e| BridgeError::QuicStream(e.to_string()))?;
    let (mut tcp_read, mut tcp_write) = tcp_stream.split();

    let tcp_to_quic = async {
        let mut buf = vec![0u8; BRIDGE_COPY_BUFFER_BYTES];
        loop {
            let n = tcp_read.read(&mut buf).await?;
            if n == 0 {
                let _ = send_stream.finish();
                break;
            }
            send_stream
                .write_all(&buf[..n])
                .await
                .map_err(|e| BridgeError::QuicStream(e.to_string()))?;
        }
        Ok::<(), BridgeError>(())
    };

    let quic_to_tcp = async {
        let mut buf = vec![0u8; BRIDGE_COPY_BUFFER_BYTES];
        loop {
            match recv_stream.read(&mut buf).await {
                Ok(Some(n)) => {
                    tcp_write.write_all(&buf[..n]).await?;
                }
                Ok(None) => {
                    tcp_write.shutdown().await?;
                    break;
                }
                Err(e) => {
                    return Err(BridgeError::QuicStream(e.to_string()));
                }
            }
        }
        Ok::<(), BridgeError>(())
    };

    tokio::try_join!(tcp_to_quic, quic_to_tcp)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bridge_stream_cap_aligns_with_quic_bidi_limit() {
        let quic_cap = super::super::quic::DIRECT_MAX_CONCURRENT_BIDI_STREAMS as usize;
        assert_eq!(quic_cap, 256);
        assert_eq!(MAX_CONCURRENT_BRIDGE_STREAMS, 512);
        assert!(
            MAX_CONCURRENT_BRIDGE_STREAMS >= quic_cap * 2,
            "bridge permits must keep headroom above QUIC bidi stream limit"
        );
        assert_eq!(BRIDGE_COPY_BUFFER_BYTES, 64 * 1024);
    }
}
