use std::{
    collections::VecDeque,
    net::SocketAddr,
    path::PathBuf,
    time::{Duration, Instant},
};

use ferryx_rd_proto::{
    decode_relay_frame_ref, encode_relay_frame, relay_token, PacketHeader, PacketType,
    RelayControl, WireCodec, RELAY_CHANNEL_TCP, RELAY_CHANNEL_UDP,
};
use futures_util::{stream::SplitSink, SinkExt, StreamExt};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, UdpSocket},
    sync::mpsc,
};
use tokio_tungstenite::{connect_async, tungstenite::Message, MaybeTlsStream, WebSocketStream};

type RelaySocket = WebSocketStream<MaybeTlsStream<TcpStream>>;
const WRITE_BATCH: usize = 64;
const CONTROL_QUEUE_DEPTH: usize = 64;

struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn spawn_client_writer(
    mut sink: SplitSink<RelaySocket, Message>,
    mut control_rx: mpsc::Receiver<Message>,
    mut tcp_uplink_rx: mpsc::UnboundedReceiver<Vec<u8>>,
    mut udp_uplink_rx: mpsc::UnboundedReceiver<Vec<u8>>,
    mut mic_rx: mpsc::UnboundedReceiver<(Instant, Vec<u8>)>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let nil = [0_u8; 16];
        let mut mic_uplink = MicUplinkQueue::default();
        loop {
            let first = tokio::select! {
                biased;
                msg = control_rx.recv() => match msg {
                    Some(msg) => msg,
                    None => break,
                },
                payload = tcp_uplink_rx.recv() => match payload {
                    Some(payload) => match encode_relay_frame(&nil, RELAY_CHANNEL_TCP, &payload) {
                        Ok(frame) => Message::Binary(frame.into()),
                        Err(_) => break,
                    },
                    None => break,
                },
                payload = udp_uplink_rx.recv() => match payload {
                    Some(payload) => match encode_relay_frame(&nil, RELAY_CHANNEL_UDP, &payload) {
                        Ok(frame) => Message::Binary(frame.into()),
                        Err(_) => break,
                    },
                    None => break,
                },
                mic = mic_rx.recv() => match mic {
                    Some((queued_at, datagram)) => {
                        mic_uplink.push(queued_at, datagram);
                        while let Ok((ts, frame)) = mic_rx.try_recv() {
                            mic_uplink.push(ts, frame);
                        }
                        let Some(payload) = mic_uplink.pop_fresh(Instant::now()) else {
                            continue;
                        };
                        match encode_relay_frame(&nil, RELAY_CHANNEL_UDP, &payload) {
                            Ok(frame) => Message::Binary(frame.into()),
                            Err(_) => break,
                        }
                    }
                    None => break,
                },
            };
            if sink.feed(first).await.is_err() {
                break;
            }
            for _ in 1..WRITE_BATCH {
                while let Ok((ts, frame)) = mic_rx.try_recv() {
                    mic_uplink.push(ts, frame);
                }
                let next = if let Ok(msg) = control_rx.try_recv() {
                    msg
                } else if let Ok(payload) = tcp_uplink_rx.try_recv() {
                    match encode_relay_frame(&nil, RELAY_CHANNEL_TCP, &payload) {
                        Ok(frame) => Message::Binary(frame.into()),
                        Err(_) => return,
                    }
                } else if let Ok(payload) = udp_uplink_rx.try_recv() {
                    match encode_relay_frame(&nil, RELAY_CHANNEL_UDP, &payload) {
                        Ok(frame) => Message::Binary(frame.into()),
                        Err(_) => return,
                    }
                } else if let Some(payload) = mic_uplink.pop_fresh(Instant::now()) {
                    match encode_relay_frame(&nil, RELAY_CHANNEL_UDP, &payload) {
                        Ok(frame) => Message::Binary(frame.into()),
                        Err(_) => return,
                    }
                } else {
                    break;
                };
                if sink.feed(next).await.is_err() {
                    return;
                }
            }
            if sink.flush().await.is_err() {
                break;
            }
        }
    })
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
    let (control_tx, control_rx) = mpsc::channel::<Message>(CONTROL_QUEUE_DEPTH);
    let (tcp_uplink, tcp_uplink_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let (udp_uplink, udp_uplink_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let (mic_tx, mic_rx) = mpsc::unbounded_channel::<(Instant, Vec<u8>)>();
    let mut udp_peer: Option<SocketAddr> = None;
    let (sink, mut stream) = socket.split();
    let mut writer = AbortOnDrop(spawn_client_writer(
        sink,
        control_rx,
        tcp_uplink_rx,
        udp_uplink_rx,
        mic_rx,
    ));
    tokio::spawn(async move {
        let accepted = tokio::time::timeout(Duration::from_secs(10), tcp_listener.accept()).await;
        let Ok(Ok((stream_tcp, _))) = accepted else {
            return;
        };
        let (mut read_half, mut write_half) = stream_tcp.into_split();
        let mut tcp_buf = vec![0_u8; 16 * 1024];
        let mut udp_buf = vec![0_u8; 64 * 1024];
        loop {
            tokio::select! {
                incoming = stream.next() => {
                    match incoming {
                        Some(Ok(Message::Binary(bytes))) => {
                            let Ok(frame) = decode_relay_frame_ref(bytes.as_ref()) else { continue };
                            if frame.channel == RELAY_CHANNEL_TCP {
                                if write_half.write_all(frame.payload).await.is_err() {
                                    break;
                                }
                            } else if frame.channel == RELAY_CHANNEL_UDP {
                                let Some(peer) = udp_peer else { continue };
                                if udp.send_to(frame.payload, peer).await.is_err() {
                                    break;
                                }
                            }
                        }
                        Some(Ok(Message::Ping(payload))) => {
                            if control_tx.try_send(Message::Pong(payload)).is_err() {
                                break;
                            }
                        }
                        Some(Ok(_)) => {}
                        _ => break,
                    }
                }
                _ = &mut writer.0 => break,
                read = read_half.read(&mut tcp_buf) => {
                    match read {
                        Ok(0) | Err(_) => break,
                        Ok(size) => {
                            if tcp_uplink.send(tcp_buf[..size].to_vec()).is_err() {
                                break;
                            }
                        }
                    }
                }
                read = udp.recv_from(&mut udp_buf) => {
                    match read {
                        Err(_) => break,
                        Ok((size, peer)) => {
                            udp_peer = Some(peer);
                            let datagram = udp_buf[..size].to_vec();
                            if is_mic_frame(&datagram) {
                                if mic_tx.send((Instant::now(), datagram)).is_err() {
                                    break;
                                }
                            } else if udp_uplink.send(datagram).is_err() {
                                break;
                            }
                        }
                    }
                }
            }
        }
    });
    Ok(ClientRelayBridge {
        local_tcp,
        local_udp,
    })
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
