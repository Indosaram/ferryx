use std::{
    collections::VecDeque,
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use ferryx_rd_proto::{
    decode_relay_frame_ref, encode_relay_frame, relay_token, PacketHeader, PacketType,
    RelayControl, WireCodec, RELAY_CHANNEL_TCP, RELAY_CHANNEL_UDP,
};
use futures_util::{SinkExt, StreamExt};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, UdpSocket},
    sync::{mpsc, watch, Notify},
};
use tokio_tungstenite::{connect_async, tungstenite::Message, MaybeTlsStream, WebSocketStream};

type RelaySocket = WebSocketStream<MaybeTlsStream<TcpStream>>;
const CONTROL_QUEUE_DEPTH: usize = 64;

/// Bounded non-mic UDP uplink queue so congested uplink bursts drop datagrams
/// instead of growing without limit or stalling the WebSocket reader.
const UDP_UPLINK_CAPACITY: usize = 256;
/// Maximum queued frames fed into the WebSocket sink before flushing.
const WS_WRITE_BURST_LIMIT: usize = 64;

/// Returns `true` for transient loopback UDP send backpressure errors
/// (`WouldBlock`, Unix `ENOBUFS`, Windows `WSAENOBUFS`) that should drop one
/// datagram rather than tearing down the remote-desktop session.
fn is_transient_udp_send_error(error: &std::io::Error) -> bool {
    if error.kind() == std::io::ErrorKind::WouldBlock {
        return true;
    }
    #[cfg(unix)]
    {
        if error.raw_os_error() == Some(rustix::io::Errno::NOBUFS.raw_os_error()) {
            return true;
        }
    }
    #[cfg(windows)]
    {
        // WSAENOBUFS
        if error.raw_os_error() == Some(10055) {
            return true;
        }
    }
    false
}

/// Reads the relay auth secret from RELAY_AUTH_SECRET or ~/.maho-relay-secret
/// (the home directory is HOME, or USERPROFILE on Windows where HOME is unset).
pub fn load_auth_secret() -> Option<String> {
    if let Ok(secret) = std::env::var("RELAY_AUTH_SECRET") {
        if !secret.is_empty() {
            return Some(secret);
        }
    }
    let home = std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE").filter(|home| !home.is_empty()))?;
    let file = PathBuf::from(home).join(".maho-relay-secret");
    std::fs::read_to_string(file)
        .ok()
        .map(|content| content.trim().to_owned())
        .filter(|secret| !secret.is_empty())
}

#[derive(Debug)]
pub struct ClientRelayBridge {
    pub local_tcp: SocketAddr,
    pub local_udp: SocketAddr,
}

pub fn connect_url(base: &str, host_id: &str) -> String {
    let trimmed = base.trim().trim_end_matches('/');
    let with_scheme = if let Some(rest) = trimmed.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        trimmed.to_owned()
    };
    let root = with_scheme
        .trim_end_matches("/register")
        .trim_end_matches("/connect");
    format!("{root}/connect/{host_id}")
}

pub async fn start_client_bridge(
    relay_base: &str,
    host_id: &str,
    secret: &[u8],
) -> Result<ClientRelayBridge, String> {
    let tcp_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|error| error.to_string())?;
    let local_tcp = tcp_listener
        .local_addr()
        .map_err(|error| error.to_string())?;
    let udp = UdpSocket::bind("127.0.0.1:0")
        .await
        .map_err(|error| error.to_string())?;
    let _ = ferryx_rd_net::configure_udp_buffers(&udp, ferryx_rd_net::LOOPBACK_UDP_BUFFER_BYTES);
    let local_udp = udp.local_addr().map_err(|error| error.to_string())?;
    let url = connect_url(relay_base, host_id);
    let (mut socket, _) = connect_async(&url)
        .await
        .map_err(|error| error.to_string())?;
    let token = relay_token(secret, host_id);
    let connect = serde_json::to_string(&RelayControl::Connect {
        host_id: host_id.to_owned(),
        token,
    })
    .map_err(|error| error.to_string())?;
    socket
        .send(Message::Text(connect.into()))
        .await
        .map_err(|error| error.to_string())?;
    wait_connected(&mut socket).await?;
    tokio::spawn(async move {
        let accepted = tokio::time::timeout(Duration::from_secs(10), tcp_listener.accept()).await;
        let Ok(Ok((stream, _))) = accepted else {
            return;
        };
        let _ = stream.set_nodelay(true);
        run_client_bridge(socket, stream, udp).await;
    });
    Ok(ClientRelayBridge {
        local_tcp,
        local_udp,
    })
}

async fn run_client_bridge(socket: RelaySocket, stream: TcpStream, udp: UdpSocket) {
    let (mut ws_sink, mut ws_stream) = socket.split();
    let (mut read_half, mut write_half) = stream.into_split();
    let udp = Arc::new(udp);
    let (peer_tx, peer_rx) = watch::channel::<Option<SocketAddr>>(None);
    let (pong_tx, mut pong_rx) = mpsc::channel::<Message>(CONTROL_QUEUE_DEPTH);
    let (tcp_uplink, mut tcp_uplink_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let (udp_uplink, mut udp_uplink_rx) = mpsc::channel::<Vec<u8>>(UDP_UPLINK_CAPACITY);
    let mic_uplink = Arc::new(Mutex::new(MicUplinkQueue::default()));
    let mic_notify = Arc::new(Notify::new());

    // Independent WebSocket reader: congested uplink writes never stall downlink video.
    let udp_down = Arc::clone(&udp);
    let mut reader_task = tokio::spawn(async move {
        while let Some(incoming) = ws_stream.next().await {
            match incoming {
                Ok(Message::Binary(bytes)) => {
                    let Ok(frame) = decode_relay_frame_ref(bytes.as_ref()) else {
                        continue;
                    };
                    if frame.channel == RELAY_CHANNEL_TCP {
                        if write_half.write_all(frame.payload).await.is_err() {
                            break;
                        }
                    } else if frame.channel == RELAY_CHANNEL_UDP {
                        let Some(peer) = *peer_rx.borrow() else {
                            continue;
                        };
                        if let Err(error) = udp_down.send_to(frame.payload, peer).await {
                            if is_transient_udp_send_error(&error) {
                                continue;
                            }
                            break;
                        }
                    }
                }
                Ok(Message::Ping(payload)) => {
                    let _ = pong_tx.try_send(Message::Pong(payload));
                }
                Ok(Message::Close(_)) | Err(_) => break,
                Ok(_) => {}
            }
        }
    });

    // Independent WebSocket writer: feeds queued bursts and flushes without blocking reads.
    let mic_writer = Arc::clone(&mic_uplink);
    let mic_wake = Arc::clone(&mic_notify);
    let mut writer_task = tokio::spawn(async move {
        let nil = [0_u8; 16];
        loop {
            let first = tokio::select! {
                biased;
                pong = pong_rx.recv() => match pong {
                    Some(msg) => msg,
                    None => break,
                },
                payload = tcp_uplink_rx.recv() => match payload {
                    Some(bytes) => {
                        let Ok(frame) = encode_relay_frame(&nil, RELAY_CHANNEL_TCP, &bytes) else {
                            break;
                        };
                        Message::Binary(frame.into())
                    }
                    None => break,
                },
                _ = mic_wake.notified() => {
                    let next_mic = mic_writer
                        .lock()
                        .ok()
                        .and_then(|mut queue| queue.pop_fresh(Instant::now()));
                    let Some(bytes) = next_mic else { continue };
                    let Ok(frame) = encode_relay_frame(&nil, RELAY_CHANNEL_UDP, &bytes) else {
                        break;
                    };
                    Message::Binary(frame.into())
                }
                payload = udp_uplink_rx.recv() => match payload {
                    Some(bytes) => {
                        let Ok(frame) = encode_relay_frame(&nil, RELAY_CHANNEL_UDP, &bytes) else {
                            break;
                        };
                        Message::Binary(frame.into())
                    }
                    None => break,
                },
            };
            if ws_sink.feed(first).await.is_err() {
                break;
            }
            let mut fed = 1usize;
            while fed < WS_WRITE_BURST_LIMIT {
                let next = if let Ok(msg) = pong_rx.try_recv() {
                    Some(msg)
                } else if let Ok(bytes) = tcp_uplink_rx.try_recv() {
                    let Ok(frame) = encode_relay_frame(&nil, RELAY_CHANNEL_TCP, &bytes) else {
                        return;
                    };
                    Some(Message::Binary(frame.into()))
                } else if let Some(bytes) = mic_writer
                    .lock()
                    .ok()
                    .and_then(|mut queue| queue.pop_fresh(Instant::now()))
                {
                    let Ok(frame) = encode_relay_frame(&nil, RELAY_CHANNEL_UDP, &bytes) else {
                        return;
                    };
                    Some(Message::Binary(frame.into()))
                } else if let Ok(bytes) = udp_uplink_rx.try_recv() {
                    let Ok(frame) = encode_relay_frame(&nil, RELAY_CHANNEL_UDP, &bytes) else {
                        return;
                    };
                    Some(Message::Binary(frame.into()))
                } else {
                    None
                };
                let Some(message) = next else {
                    break;
                };
                if ws_sink.feed(message).await.is_err() {
                    return;
                }
                fed += 1;
            }
            if ws_sink.flush().await.is_err() {
                break;
            }
        }
    });

    // Local loopback TCP uplink reader.
    let mut local_tcp_task = tokio::spawn(async move {
        let mut tcp_buf = vec![0_u8; 16 * 1024];
        loop {
            match read_half.read(&mut tcp_buf).await {
                Ok(0) | Err(_) => break,
                Ok(size) => {
                    if tcp_uplink.send(tcp_buf[..size].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });

    // Local loopback UDP uplink reader.
    let udp_up = Arc::clone(&udp);
    let mut local_udp_task = tokio::spawn(async move {
        let mut udp_buf = vec![0_u8; 64 * 1024];
        let mut last_peer: Option<SocketAddr> = None;
        loop {
            match udp_up.recv_from(&mut udp_buf).await {
                Err(_) => break,
                Ok((size, peer)) => {
                    if last_peer != Some(peer) {
                        last_peer = Some(peer);
                        peer_tx.send_replace(Some(peer));
                    }
                    let datagram = udp_buf[..size].to_vec();
                    if is_mic_frame(&datagram) {
                        if let Ok(mut queue) = mic_uplink.lock() {
                            queue.push(Instant::now(), datagram);
                        }
                        mic_notify.notify_one();
                    } else {
                        match udp_uplink.try_send(datagram) {
                            Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {}
                            Err(mpsc::error::TrySendError::Closed(_)) => break,
                        }
                    }
                }
            }
        }
    });

    tokio::select! {
        _ = &mut reader_task => {}
        _ = &mut writer_task => {}
        _ = &mut local_tcp_task => {}
        _ = &mut local_udp_task => {}
    }
    reader_task.abort();
    writer_task.abort();
    local_tcp_task.abort();
    local_udp_task.abort();
}

/// Longest a microphone frame may wait for the relay socket. Older audio would
/// only push every later frame further behind, so it is dropped instead.
const MIC_MAX_AGE: Duration = Duration::from_millis(100);
/// 100 ms of 10 ms microphone frames; a full queue drops its oldest frame.
const MIC_QUEUE_FRAMES: usize = 10;

fn is_mic_frame(datagram: &[u8]) -> bool {
    datagram
        .get(..PacketHeader::SIZE)
        .and_then(|header| PacketHeader::decode(header).ok())
        .is_some_and(|header| header.packet_type == PacketType::MicFrame)
}

/// Client-to-host `MicFrame` datagrams waiting for the relay socket, bounded
/// by count and by age instead of queueing behind a slow relay.
#[derive(Default)]
struct MicUplinkQueue {
    frames: VecDeque<(Instant, Vec<u8>)>,
}

impl MicUplinkQueue {
    fn push(&mut self, now: Instant, datagram: Vec<u8>) {
        if self.frames.len() == MIC_QUEUE_FRAMES {
            self.frames.pop_front();
        }
        self.frames.push_back((now, datagram));
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    /// The oldest frame younger than [`MIC_MAX_AGE`]; staler frames are dropped.
    fn pop_fresh(&mut self, now: Instant) -> Option<Vec<u8>> {
        while let Some((queued_at, datagram)) = self.frames.pop_front() {
            if now.saturating_duration_since(queued_at) <= MIC_MAX_AGE {
                return Some(datagram);
            }
        }
        None
    }
}

async fn wait_connected(
    socket: &mut tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>,
) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err("relay connect timed out".to_owned());
        }
        let message = tokio::time::timeout(remaining, socket.next())
            .await
            .map_err(|_| "relay connect timed out".to_owned())?
            .ok_or_else(|| "relay socket closed".to_owned())?
            .map_err(|error| error.to_string())?;
        match message {
            Message::Text(text) => {
                let control: RelayControl =
                    serde_json::from_str(text.as_str()).map_err(|error| error.to_string())?;
                match control {
                    RelayControl::Connected => return Ok(()),
                    RelayControl::Error { message, .. } => return Err(message),
                    _ => {}
                }
            }
            Message::Ping(payload) => {
                socket
                    .send(Message::Pong(payload))
                    .await
                    .map_err(|error| error.to_string())?;
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connect_url_uses_connect_path() {
        assert_eq!(
            connect_url("https://relay.example", "host-1"),
            "wss://relay.example/connect/host-1"
        );
        assert_eq!(
            connect_url("ws://127.0.0.1:9/register", "host-1"),
            "ws://127.0.0.1:9/connect/host-1"
        );
    }

    fn datagram(packet_type: PacketType, tag: u8) -> Vec<u8> {
        let mut bytes = PacketHeader::new(packet_type, u32::from(tag), 0, 0)
            .encode()
            .unwrap();
        bytes.extend_from_slice(&[tag; 28]);
        bytes
    }

    #[test]
    fn mic_frames_are_told_apart_by_their_clear_header() {
        assert!(is_mic_frame(&datagram(PacketType::MicFrame, 1)));
        assert!(!is_mic_frame(&datagram(PacketType::InputBatch, 1)));
        assert!(!is_mic_frame(&[0x4d, 0x52]));
    }

    #[test]
    fn mic_uplink_drops_stale_frames_instead_of_queueing_them() {
        let start = Instant::now();
        let mut queue = MicUplinkQueue::default();
        for tag in 0..3 {
            queue.push(
                start + Duration::from_millis(u64::from(tag) * 10),
                datagram(PacketType::MicFrame, tag),
            );
        }
        // At 105 ms frame 0 (queued at 0 ms) is 105 ms old; frames 1 and 2 are fresh.
        let now = start + Duration::from_millis(105);
        assert_eq!(
            queue.pop_fresh(now),
            Some(datagram(PacketType::MicFrame, 1))
        );
        assert_eq!(
            queue.pop_fresh(now),
            Some(datagram(PacketType::MicFrame, 2))
        );
        assert_eq!(queue.pop_fresh(now), None);
        assert!(queue.is_empty());
    }

    #[test]
    fn mic_uplink_is_bounded_to_the_newest_frames() {
        let now = Instant::now();
        let mut queue = MicUplinkQueue::default();
        for tag in 0..(MIC_QUEUE_FRAMES as u8 + 5) {
            queue.push(now, datagram(PacketType::MicFrame, tag));
        }
        let mut delivered = Vec::new();
        while let Some(frame) = queue.pop_fresh(now) {
            delivered.push(frame[PacketHeader::SIZE]);
        }
        assert_eq!(
            delivered,
            (5..MIC_QUEUE_FRAMES as u8 + 5).collect::<Vec<_>>()
        );
    }

    #[test]
    fn transient_udp_send_errors_are_classified_for_drop_not_disconnect() {
        assert!(is_transient_udp_send_error(&std::io::Error::from(
            std::io::ErrorKind::WouldBlock
        )));
        #[cfg(unix)]
        {
            let enobufs =
                std::io::Error::from_raw_os_error(rustix::io::Errno::NOBUFS.raw_os_error());
            assert!(is_transient_udp_send_error(&enobufs));
        }
        #[cfg(windows)]
        {
            let wsaenobufs = std::io::Error::from_raw_os_error(10055);
            assert!(is_transient_udp_send_error(&wsaenobufs));
        }
        assert!(!is_transient_udp_send_error(&std::io::Error::from(
            std::io::ErrorKind::BrokenPipe
        )));
        assert!(!is_transient_udp_send_error(&std::io::Error::from(
            std::io::ErrorKind::ConnectionRefused
        )));
    }

    #[tokio::test]
    async fn split_ws_bridge_delivers_downlink_udp_and_tcp_under_uplink_burst() {
        let relay_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay_addr = relay_listener.local_addr().unwrap();

        let relay_task = tokio::spawn(async move {
            let (sock, _) = relay_listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(sock).await.unwrap();
            let Some(Ok(Message::Text(_))) = ws.next().await else {
                panic!("expected Connect control message");
            };
            let connected = serde_json::to_string(&RelayControl::Connected).unwrap();
            ws.send(Message::Text(connected.into())).await.unwrap();

            // Wait for the local client to register its UDP peer via one uplink datagram.
            let Some(Ok(Message::Binary(first_up))) = ws.next().await else {
                panic!("expected initial UDP uplink");
            };
            let first_frame = decode_relay_frame_ref(first_up.as_ref()).unwrap();
            assert_eq!(first_frame.channel, RELAY_CHANNEL_UDP);

            // Push downlink UDP + TCP frames while the client blasts uplink datagrams.
            let nil = [0_u8; 16];
            for seq in 0..32_u8 {
                let udp_frame = encode_relay_frame(&nil, RELAY_CHANNEL_UDP, &[seq; 64]).unwrap();
                ws.send(Message::Binary(udp_frame.into())).await.unwrap();
            }
            let tcp_frame = encode_relay_frame(&nil, RELAY_CHANNEL_TCP, b"ctrl-ok").unwrap();
            ws.send(Message::Binary(tcp_frame.into())).await.unwrap();
            // Keep socket open briefly so client finishes reading.
            tokio::time::sleep(Duration::from_millis(100)).await;
        });

        let bridge = start_client_bridge(&format!("ws://{relay_addr}"), "host-1", b"secret")
            .await
            .unwrap();
        let mut local_tcp = TcpStream::connect(bridge.local_tcp).await.unwrap();
        let local_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        local_udp.connect(bridge.local_udp).await.unwrap();

        // Register UDP peer on bridge.
        local_udp.send(b"hello-peer").await.unwrap();

        // Simultaneously flood uplink UDP datagrams (bad-condition congestion) while
        // receiving downlink UDP frames and TCP control bytes.
        let flood_payload = vec![0xaa_u8; 1200];
        for _ in 0..128 {
            let _ = local_udp.send(&flood_payload).await;
        }

        let mut received_udp = 0usize;
        let mut buf = [0_u8; 256];
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while received_udp < 32 {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let len = tokio::time::timeout(remaining, local_udp.recv(&mut buf))
                .await
                .expect("downlink UDP stalled behind uplink burst")
                .unwrap();
            assert_eq!(len, 64);
            assert_eq!(buf[0], received_udp as u8);
            received_udp += 1;
        }

        let mut tcp_buf = [0_u8; 7];
        tokio::time::timeout(Duration::from_secs(2), local_tcp.read_exact(&mut tcp_buf))
            .await
            .expect("downlink TCP stalled")
            .unwrap();
        assert_eq!(&tcp_buf, b"ctrl-ok");
        relay_task.await.unwrap();
    }

    #[tokio::test]
    #[ignore = "10WH benchmark"]
    async fn bench_10wh_client_relay_split_ws_downlink_under_uplink_burst() {
        const FRAMES: usize = 1000;
        let relay_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay_addr = relay_listener.local_addr().unwrap();

        let relay_task = tokio::spawn(async move {
            let (sock, _) = relay_listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(sock).await.unwrap();
            let _ = ws.next().await;
            let connected = serde_json::to_string(&RelayControl::Connected).unwrap();
            ws.send(Message::Text(connected.into())).await.unwrap();
            // Wait for initial UDP peer registration.
            let _ = ws.next().await;
            let nil = [0_u8; 16];
            let payload = vec![0x55_u8; 1200];
            for _ in 0..FRAMES {
                let frame = encode_relay_frame(&nil, RELAY_CHANNEL_UDP, &payload).unwrap();
                ws.feed(Message::Binary(frame.into())).await.unwrap();
            }
            ws.flush().await.unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
        });

        let bridge = start_client_bridge(&format!("ws://{relay_addr}"), "host-bench", b"secret")
            .await
            .unwrap();
        let _local_tcp = TcpStream::connect(bridge.local_tcp).await.unwrap();
        let local_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        ferryx_rd_net::configure_udp_buffers(&local_udp, ferryx_rd_net::LOOPBACK_UDP_BUFFER_BYTES);
        local_udp.connect(bridge.local_udp).await.unwrap();

        let started = Instant::now();
        local_udp.send(b"reg").await.unwrap();
        let mut received = 0usize;
        let mut buf = [0_u8; 2048];
        while received < FRAMES {
            match tokio::time::timeout(Duration::from_millis(500), local_udp.recv(&mut buf)).await {
                Ok(Ok(len)) => {
                    assert_eq!(len, 1200);
                    received += 1;
                }
                Ok(Err(e)) => panic!("local_udp recv error: {e}"),
                Err(_) => break,
            }
        }
        assert!(
            received >= 128,
            "expected sustained split-WS downlink delivery, got {received}/{FRAMES}"
        );
        let elapsed_us = started.elapsed().as_micros();
        println!(
            "10WH_BENCH ferryx_rd_app::relay_split_ws frames={received}/{FRAMES} elapsed_us={elapsed_us}"
        );
        relay_task.await.unwrap();
    }

    #[tokio::test]
    async fn split_client_bridge_forwards_both_directions_under_uplink_burst() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let relay_task = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let Message::Text(_) = ws.next().await.unwrap().unwrap() else {
                panic!("expected connect control");
            };
            ws.send(Message::Text(
                serde_json::to_string(&RelayControl::Connected)
                    .unwrap()
                    .into(),
            ))
            .await
            .unwrap();
            // Send downlink TCP frame immediately.
            let down = encode_relay_frame(&[1_u8; 16], RELAY_CHANNEL_TCP, b"downlink-ok").unwrap();
            ws.send(Message::Binary(down.into())).await.unwrap();
            // Receive burst of uplink frames from client.
            let mut received = 0_usize;
            while let Some(Ok(msg)) = ws.next().await {
                if let Message::Binary(bytes) = msg {
                    let frame = decode_relay_frame_ref(bytes.as_ref()).unwrap();
                    assert_eq!(frame.session_id, [0_u8; 16]);
                    assert_eq!(frame.channel, RELAY_CHANNEL_TCP);
                    received += frame.payload.len();
                    if received >= 16 * 1024 {
                        break;
                    }
                }
            }
            received
        });

        let bridge = start_client_bridge(&format!("ws://{addr}"), "host-1", b"secret")
            .await
            .unwrap();
        let mut local_tcp = TcpStream::connect(bridge.local_tcp).await.unwrap();
        let mut got = [0_u8; 11];
        tokio::time::timeout(Duration::from_secs(2), local_tcp.read_exact(&mut got))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&got, b"downlink-ok");

        let burst = vec![0x5a_u8; 16 * 1024];
        local_tcp.write_all(&burst).await.unwrap();
        let received = tokio::time::timeout(Duration::from_secs(2), relay_task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(received, burst.len());
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_10wh_client_relay_zero_copy_decode() {
        let payload = vec![0x22_u8; 1200];
        let encoded = encode_relay_frame(&[7_u8; 16], RELAY_CHANNEL_UDP, &payload).unwrap();
        let started = Instant::now();
        let mut checksum = 0_usize;
        for _ in 0..200_000 {
            let frame = decode_relay_frame_ref(&encoded).unwrap();
            checksum = checksum.wrapping_add(frame.payload.len() + usize::from(frame.channel));
        }
        println!(
            "10WH_BENCH ferryx-rd-app decode_ref_200k_1200B={:.3}ms checksum={checksum}",
            started.elapsed().as_secs_f64() * 1000.0
        );
    }
}
