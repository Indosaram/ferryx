use std::{collections::HashMap, convert::Infallible, net::SocketAddr, time::Duration};

use ferryx_rd_proto::{
    decode_relay_frame_ref, encode_relay_frame, relay_host_id_ok, relay_register_token,
    relay_token, RelayControl, RELAY_CHANNEL_TCP, RELAY_CHANNEL_UDP, RELAY_HEARTBEAT_SECS,
};
use futures_util::{stream::SplitSink, SinkExt, StreamExt};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{
        tcp::{OwnedReadHalf, OwnedWriteHalf},
        TcpStream, UdpSocket,
    },
    sync::mpsc,
};
use tokio_tungstenite::{connect_async, tungstenite::Message, MaybeTlsStream, WebSocketStream};
use uuid::Uuid;

/// The relay sends a heartbeat every `RELAY_HEARTBEAT_SECS`; nothing received for
/// two of them means the path is half-open, so the registration is retried.
const READ_DEADLINE: Duration = Duration::from_secs(2 * RELAY_HEARTBEAT_SECS);
/// A registration that held at least this long was healthy: the next retry
/// starts from the shortest backoff again.
const STABLE_REGISTRATION: Duration = Duration::from_secs(RELAY_HEARTBEAT_SECS);
/// Told to the relay (and so to the client) when the local host cannot be reached;
/// the OS error itself stays in this host's log.
const LOCAL_UNREACHABLE: &str = "host could not open its local stream";

#[derive(Clone, Debug)]
pub struct HostRelayConfig {
    pub url: String,
    pub host_id: String,
    pub secret: Vec<u8>,
    pub local_tcp: SocketAddr,
    pub local_udp: SocketAddr,
}

pub fn register_url(base: &str) -> String {
    let trimmed = base.trim().trim_end_matches('/');
    let with_scheme = if let Some(rest) = trimmed.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        trimmed.to_owned()
    };
    if with_scheme.ends_with("/register") {
        with_scheme
    } else {
        format!("{with_scheme}/register")
    }
}

pub fn sanitize_host_id(name: &str) -> String {
    let mut out: String = name
        .bytes()
        .filter(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        .map(|byte| byte as char)
        .collect();
    if out.is_empty() {
        out.push_str("host");
    }
    out.truncate(128);
    out
}

pub fn next_backoff(current: Duration) -> Duration {
    (current.saturating_mul(2))
        .min(Duration::from_secs(30))
        .max(Duration::from_secs(1))
}

pub struct HostRelayHandle {
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for HostRelayHandle {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Owned registration: dropping the handle stops registration, retries and
/// all forwarding tasks on its private runtime.
pub fn spawn_host_relay(config: HostRelayConfig) -> std::io::Result<HostRelayHandle> {
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let thread = std::thread::Builder::new()
        .name("ferryx-rd-host-relay".to_owned())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    tracing::error!(%error, "relay runtime failed");
                    return;
                }
            };
            runtime.block_on(async move {
                tokio::select! {
                    _ = stopped => {},
                    _ = maintain(config) => {},
                }
            });
        })?;
    Ok(HostRelayHandle {
        stop: Some(stop),
        thread: Some(thread),
    })
}

pub async fn maintain(config: HostRelayConfig) {
    if !relay_host_id_ok(&config.host_id) {
        tracing::error!(host_id = %config.host_id, "relay host id is not valid");
        return;
    }
    let mut delay = Duration::from_secs(1);
    loop {
        let started = tokio::time::Instant::now();
        match serve_registration(&config, READ_DEADLINE).await {
            Ok(never) => match never {},
            Err(error) => tracing::warn!(%error, "relay registration ended"),
        }
        if started.elapsed() >= STABLE_REGISTRATION {
            delay = Duration::from_secs(1);
        }
        tokio::time::sleep(delay).await;
        delay = next_backoff(delay);
    }
}

/// Serves one registration until it fails; it never ends successfully.
async fn serve_registration(
    config: &HostRelayConfig,
    read_deadline: Duration,
) -> Result<Infallible, String> {
    let token = relay_register_token(&config.secret, &config.host_id);
    let mut socket = match register(config, token, read_deadline).await? {
        Some(socket) => socket,
        // COMPAT: a relay from before role-separated tokens accepts only the connect token on
        // `/register`. Remove this retry together with the relay's legacy-token arm.
        None => {
            tracing::info!("relay refused the registration token; retrying with the legacy token");
            let legacy = relay_token(&config.secret, &config.host_id);
            register(config, legacy, read_deadline)
                .await?
                .ok_or_else(|| "relay refused the registration as unauthorized".to_owned())?
        }
    };
    // Bounded so a stalled relay socket cannot queue video without limit: UDP
    // media is dropped when full (ordinary datagram loss), TCP frames wait.
    // Replies produced by this loop go straight to the socket, never through
    // the channel this loop drains.
    let (outbound_tx, outbound_rx) = mpsc::channel::<Message>(OUTBOUND_CAPACITY);
    let (reply_tx, reply_rx) = mpsc::channel::<Message>(CONTROL_REPLY_CAPACITY);
    // Forwarding tasks report here when their session ends.
    let (closed_tx, mut closed_rx) = mpsc::unbounded_channel::<SessionEnd>();
    let mut sessions: HashMap<Uuid, SessionLink> = HashMap::new();
    let (sink, mut stream) = socket.split();
    let mut writer = AbortOnDrop(spawn_relay_writer(sink, reply_rx, outbound_rx));
    let mut last_received = tokio::time::Instant::now();
    let idle_period = IDLE_CHECK_INTERVAL.min((read_deadline / 2).max(Duration::from_millis(10)));
    let mut idle_check = tokio::time::interval(idle_period);
    idle_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    idle_check.tick().await;
    loop {
        tokio::select! {
            incoming = stream.next() => {
                last_received = tokio::time::Instant::now();
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        match handle_text(config, &text, &outbound_tx, &closed_tx, &mut sessions)
                            .await
                        {
                            Ok(Some(reply)) => {
                                reply_tx
                                    .send(reply)
                                    .await
                                    .map_err(|_| "relay writer closed".to_owned())?;
                            }
                            Ok(None) => {}
                            Err(error) => tracing::warn!(%error, "relay control failed"),
                        }
                    }
                    Some(Ok(Message::Binary(bytes))) => {
                        if let Err(error) = write_downlink(&bytes, &sessions).await {
                            tracing::debug!(%error, "relay downlink dropped");
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        reply_tx
                            .send(Message::Pong(payload))
                            .await
                            .map_err(|_| "relay writer closed".to_owned())?;
                    }
                    Some(Ok(Message::Pong(_))) => {}
                    Some(Ok(Message::Close(_))) | None => return Err("relay socket closed".to_owned()),
                    Some(Err(error)) => return Err(error.to_string()),
                    Some(Ok(_)) => {}
                }
            }
            closed = closed_rx.recv() => {
                // This loop holds `closed_tx`, so the channel itself never ends here.
                // A session the relay already closed is gone from the map: no echo.
                if let Some(end) = closed {
                    if sessions.remove(&end.session_id).is_some() {
                        let session_id = end.session_id.to_string();
                        tracing::debug!(
                            %session_id,
                            reason = end.reason,
                            "relay session ended"
                        );
                        let message = session_closed(&session_id, end.reason)?;
                        reply_tx
                            .send(message)
                            .await
                            .map_err(|_| "relay writer closed".to_owned())?;
                    }
                }
            }
            writer_result = &mut writer.0 => {
                return match writer_result {
                    Ok(Err(error)) => Err(error),
                    Ok(Ok(())) => Err("relay writer closed".to_owned()),
                    Err(error) => Err(error.to_string()),
                };
            }
            _ = idle_check.tick() => {
                if last_received.elapsed() >= read_deadline {
                    return Err(format!(
                        "relay sent nothing for {} ms",
                        read_deadline.as_millis()
                    ));
                }
            }
        }
    }
}

struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn spawn_relay_writer(
    mut sink: SplitSink<RelaySocket, Message>,
    mut reply_rx: mpsc::Receiver<Message>,
    mut outbound_rx: mpsc::Receiver<Message>,
) -> tokio::task::JoinHandle<Result<(), String>> {
    tokio::spawn(async move {
        loop {
            let first = tokio::select! {
                biased;
                message = reply_rx.recv() => match message {
                    Some(message) => message,
                    None => break,
                },
                message = outbound_rx.recv() => match message {
                    Some(message) => message,
                    None => break,
                },
            };
            sink.feed(first).await.map_err(|error| error.to_string())?;
            let mut fed = 1;
            while fed < OUTBOUND_CAPACITY {
                let next = match reply_rx.try_recv() {
                    Ok(message) => message,
                    Err(_) => match outbound_rx.try_recv() {
                        Ok(message) => message,
                        Err(_) => break,
                    },
                };
                sink.feed(next).await.map_err(|error| error.to_string())?;
                fed += 1;
            }
            sink.flush().await.map_err(|error| error.to_string())?;
        }
        Ok(())
    })
}

enum Downlink {
    Tcp(Vec<u8>),
    Udp(Vec<u8>),
}

struct SessionLink {
    downlink: mpsc::UnboundedSender<Downlink>,
}

struct SessionEnd {
    session_id: Uuid,
    reason: &'static str,
}

const OUTBOUND_CAPACITY: usize = 256;
const CONTROL_REPLY_CAPACITY: usize = 64;
const IDLE_CHECK_INTERVAL: Duration = Duration::from_secs(5);

type RelaySocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Opens a relay socket and registers with `token`. Waits (up to `read_deadline`) for the
/// relay's answer: the registered socket, `None` when the relay refused the token as
/// unauthorized, or an error for anything else.
async fn register(
    config: &HostRelayConfig,
    token: String,
    read_deadline: Duration,
) -> Result<Option<RelaySocket>, String> {
    let url = register_url(&config.url);
    let (mut socket, _) = connect_async(&url)
        .await
        .map_err(|error| error.to_string())?;
    let request = serde_json::to_string(&RelayControl::Register {
        host_id: config.host_id.clone(),
        token,
    })
    .map_err(|error| error.to_string())?;
    socket
        .send(Message::Text(request.into()))
        .await
        .map_err(|error| error.to_string())?;
    let answer = match tokio::time::timeout(read_deadline, first_control(&mut socket)).await {
        Ok(answer) => answer?,
        Err(_) => {
            let waited = read_deadline.as_millis();
            return Err(format!(
                "relay did not answer the registration within {waited} ms"
            ));
        }
    };
    match answer {
        RelayControl::Registered { .. } => Ok(Some(socket)),
        RelayControl::Error { code, .. } if code == "unauthorized" => Ok(None),
        RelayControl::Error { code, message } => {
            Err(format!("relay refused the registration: {code}: {message}"))
        }
        other => Err(format!(
            "unexpected relay answer to registration: {other:?}"
        )),
    }
}

/// The first control message the relay sends, answering pings on the way.
async fn first_control(socket: &mut RelaySocket) -> Result<RelayControl, String> {
    loop {
        match socket.next().await {
            Some(Ok(Message::Text(text))) => {
                return serde_json::from_str(&text).map_err(|error| error.to_string());
            }
            Some(Ok(Message::Ping(payload))) => {
                socket
                    .send(Message::Pong(payload))
                    .await
                    .map_err(|error| error.to_string())?;
            }
            Some(Ok(Message::Close(_))) | None => {
                return Err("relay closed the socket before registering".to_owned());
            }
            Some(Err(error)) => return Err(error.to_string()),
            Some(Ok(_)) => {}
        }
    }
}

fn session_closed(session_id: &str, reason: &str) -> Result<Message, String> {
    let text = serde_json::to_string(&RelayControl::SessionClosed {
        session_id: session_id.to_owned(),
        reason: reason.to_owned(),
    })
    .map_err(|error| error.to_string())?;
    Ok(Message::Text(text.into()))
}

async fn open_local(
    config: &HostRelayConfig,
) -> Result<(OwnedReadHalf, OwnedWriteHalf, UdpSocket), String> {
    let tcp = TcpStream::connect(config.local_tcp)
        .await
        .map_err(|error| error.to_string())?;
    tcp.set_nodelay(true).map_err(|error| error.to_string())?;
    let udp = UdpSocket::bind("127.0.0.1:0")
        .await
        .map_err(|error| error.to_string())?;
    let _ = ferryx_rd_net::configure_udp_buffers(&udp, ferryx_rd_net::LOOPBACK_UDP_BUFFER_BYTES);
    udp.connect(config.local_udp)
        .await
        .map_err(|error| error.to_string())?;
    let (read_half, write_half) = tcp.into_split();
    Ok((read_half, write_half, udp))
}

/// Returns the reply the caller must write to the relay socket itself.
async fn handle_text(
    config: &HostRelayConfig,
    text: &str,
    outbound: &mpsc::Sender<Message>,
    closed: &mpsc::UnboundedSender<SessionEnd>,
    sessions: &mut HashMap<Uuid, SessionLink>,
) -> Result<Option<Message>, String> {
    let control: RelayControl = serde_json::from_str(text).map_err(|error| error.to_string())?;
    match control {
        RelayControl::Incoming { session_id } => {
            let session = Uuid::parse_str(&session_id).map_err(|error| error.to_string())?;
            let (read_half, write_half, udp) = match open_local(config).await {
                Ok(local) => local,
                Err(error) => {
                    tracing::warn!(%session_id, %error, "relay session rejected: local host down");
                    return session_closed(&session_id, LOCAL_UNREACHABLE).map(Some);
                }
            };
            let (downlink, downlink_rx) = mpsc::unbounded_channel();
            sessions.insert(session, SessionLink { downlink });
            let accept = serde_json::to_string(&RelayControl::Accept {
                session_id: session_id.clone(),
            })
            .map_err(|error| error.to_string())?;
            let uplink = outbound.clone();
            let closed = closed.clone();
            tokio::spawn(async move {
                let reason =
                    forward_session(session, read_half, write_half, udp, downlink_rx, uplink).await;
                // Fails only when the registration loop is already gone with its map.
                let _ = closed.send(SessionEnd {
                    session_id: session,
                    reason,
                });
            });
            Ok(Some(Message::Text(accept.into())))
        }
        RelayControl::SessionClosed { session_id, reason } => {
            let Ok(session) = Uuid::parse_str(&session_id) else {
                return Ok(None);
            };
            // Dropping the link ends that session's forwarding task.
            if sessions.remove(&session).is_some() {
                tracing::debug!(%session_id, %reason, "relay closed session");
            }
            Ok(None)
        }
        RelayControl::Error { code, message } => {
            tracing::warn!(%code, %message, "relay reported an error");
            Ok(None)
        }
        RelayControl::Ping => {
            let pong =
                serde_json::to_string(&RelayControl::Pong).map_err(|error| error.to_string())?;
            Ok(Some(Message::Text(pong.into())))
        }
        _ => Ok(None),
    }
}

/// Pumps one relayed session between the relay and the local host sockets and
/// returns why it ended.
async fn forward_session(
    session: Uuid,
    mut read_half: OwnedReadHalf,
    mut write_half: OwnedWriteHalf,
    udp: UdpSocket,
    mut downlink_rx: mpsc::UnboundedReceiver<Downlink>,
    uplink: mpsc::Sender<Message>,
) -> &'static str {
    let mut tcp_buf = vec![0_u8; 16 * 1024];
    let mut udp_buf = vec![0_u8; 64 * 1024];
    loop {
        tokio::select! {
            message = downlink_rx.recv() => {
                match message {
                    Some(Downlink::Tcp(bytes)) => {
                        if write_half.write_all(&bytes).await.is_err() {
                            return "local stream write failed";
                        }
                    }
                    Some(Downlink::Udp(bytes)) => {
                        if udp.send(&bytes).await.is_err() {
                            return "local datagram send failed";
                        }
                    }
                    None => return "relay closed the session",
                }
            }
            read = read_half.read(&mut tcp_buf) => {
                match read {
                    Ok(0) | Err(_) => return "local stream closed",
                    Ok(size) => {
                        if let Ok(frame) = encode_relay_frame(session.as_bytes(), RELAY_CHANNEL_TCP, &tcp_buf[..size]) {
                            if uplink.send(Message::Binary(frame.into())).await.is_err() {
                                return "relay registration ended";
                            }
                        }
                    }
                }
            }
            read = udp.recv(&mut udp_buf) => {
                match read {
                    Ok(size) => {
                        if let Ok(frame) = encode_relay_frame(session.as_bytes(), RELAY_CHANNEL_UDP, &udp_buf[..size]) {
                            match uplink.try_send(Message::Binary(frame.into())) {
                                Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {}
                                Err(mpsc::error::TrySendError::Closed(_)) => {
                                    return "relay registration ended";
                                }
                            }
                        }
                    }
                    Err(_) => return "local datagram receive failed",
                }
            }
        }
    }
}

async fn write_downlink(bytes: &[u8], sessions: &HashMap<Uuid, SessionLink>) -> Result<(), String> {
    let frame = decode_relay_frame_ref(bytes).map_err(|error| error.to_string())?;
    let id = Uuid::from_bytes(frame.session_id);
    let Some(link) = sessions.get(&id) else {
        return Ok(());
    };
    let message = match frame.channel {
        RELAY_CHANNEL_TCP => Downlink::Tcp(frame.payload.to_vec()),
        RELAY_CHANNEL_UDP => Downlink::Udp(frame.payload.to_vec()),
        _ => return Err("bad channel".to_owned()),
    };
    link.downlink
        .send(message)
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn register_url_rewrites_https_and_appends_path() {
        assert_eq!(
            register_url("https://relay.example"),
            "wss://relay.example/register"
        );
        assert_eq!(
            register_url("ws://127.0.0.1:9/register"),
            "ws://127.0.0.1:9/register"
        );
    }

    #[test]
    fn sanitize_host_id_drops_illegal_chars() {
        assert_eq!(sanitize_host_id("My Host!"), "MyHost");
        assert_eq!(sanitize_host_id(""), "host");
        assert!(relay_host_id_ok(&sanitize_host_id(&"a".repeat(200))));
    }

    #[tokio::test]
    async fn dropping_registration_handle_closes_relay_socket() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (registered_tx, registered_rx) = tokio::sync::oneshot::channel();
        let peer = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
            let Message::Text(text) = socket.next().await.unwrap().unwrap() else {
                panic!("expected registration");
            };
            assert!(matches!(
                serde_json::from_str::<RelayControl>(&text).unwrap(),
                RelayControl::Register { .. }
            ));
            registered_tx.send(()).unwrap();
            // Runtime shutdown may end TCP without a WebSocket close frame.
            loop {
                match socket.next().await {
                    None | Some(Err(_)) | Some(Ok(Message::Close(_))) => break,
                    Some(Ok(Message::Text(text))) => assert!(matches!(
                        serde_json::from_str::<RelayControl>(&text).unwrap(),
                        RelayControl::Ping
                    )),
                    other => panic!("unexpected relay frame: {other:?}"),
                }
            }
        });
        let handle = spawn_host_relay(HostRelayConfig {
            url: format!("ws://{address}"),
            host_id: "owned-host".into(),
            secret: b"secret".to_vec(),
            local_tcp: address,
            local_udp: address,
        })
        .unwrap();
        tokio::time::timeout(Duration::from_secs(5), registered_rx)
            .await
            .unwrap()
            .unwrap();
        tokio::task::spawn_blocking(move || drop(handle))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), peer)
            .await
            .unwrap()
            .unwrap();
    }

    #[test]
    fn backoff_caps_at_thirty_seconds() {
        assert_eq!(next_backoff(Duration::from_secs(1)), Duration::from_secs(2));
        assert_eq!(
            next_backoff(Duration::from_secs(20)),
            Duration::from_secs(30)
        );
    }

    #[tokio::test]
    async fn silent_relay_fails_registration_after_read_deadline() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
        let peer = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
            let Message::Text(text) = socket.next().await.unwrap().unwrap() else {
                panic!("expected registration");
            };
            assert_eq!(
                serde_json::from_str::<RelayControl>(&text).unwrap(),
                RelayControl::Register {
                    host_id: "silent-host".into(),
                    token: relay_register_token(b"secret", "silent-host"),
                }
            );
            // Keep the connection open but send nothing: a half-open relay path.
            let _ = done_rx.await;
            drop(socket);
        });
        let config = HostRelayConfig {
            url: format!("ws://{address}"),
            host_id: "silent-host".into(),
            secret: b"secret".to_vec(),
            local_tcp: address,
            local_udp: address,
        };
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            serve_registration(&config, Duration::from_millis(200)),
        )
        .await
        .expect("read deadline must end the registration");
        assert!(result.is_err());
        let _ = done_tx.send(());
        peer.await.unwrap();
    }

    #[tokio::test]
    async fn refused_registration_token_is_retried_once_with_the_legacy_token() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        // An older relay: it refuses the registration token and accepts the connect token.
        let peer = tokio::spawn(async move {
            let mut presented = Vec::new();
            for answer in [
                RelayControl::Error {
                    code: "unauthorized".into(),
                    message: "invalid token".into(),
                },
                RelayControl::Registered {
                    host_id: "old-relay-host".into(),
                },
            ] {
                let (socket, _) = listener.accept().await.unwrap();
                let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
                let Message::Text(text) = socket.next().await.unwrap().unwrap() else {
                    panic!("expected registration");
                };
                let RelayControl::Register { token, .. } =
                    serde_json::from_str::<RelayControl>(&text).unwrap()
                else {
                    panic!("expected registration");
                };
                presented.push(token);
                let answer = serde_json::to_string(&answer).unwrap();
                socket.send(Message::Text(answer.into())).await.unwrap();
                // Closing ends the registration loop, so `serve_registration` returns.
                let _ = socket.close(None).await;
            }
            presented
        });
        let config = HostRelayConfig {
            url: format!("ws://{address}"),
            host_id: "old-relay-host".into(),
            secret: b"secret".to_vec(),
            local_tcp: address,
            local_udp: address,
        };
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            serve_registration(&config, READ_DEADLINE),
        )
        .await
        .expect("the closed relay socket must end the registration");
        let error = result.expect_err("a registration never ends successfully");
        assert!(
            !error.contains("refused"),
            "the legacy token registered and served until the relay closed: {error}"
        );
        let presented = peer.await.unwrap();
        assert_eq!(
            presented,
            [
                relay_register_token(b"secret", "old-relay-host"),
                relay_token(b"secret", "old-relay-host"),
            ]
        );
    }

    #[tokio::test]
    async fn host_relay_writes_tcp_and_udp_payloads_to_local_sockets() {
        use std::net::SocketAddr;

        use ferryx_rd_proto::{relay_token, RelayControl, RELAY_CHANNEL_TCP, RELAY_CHANNEL_UDP};
        use futures_util::{SinkExt, StreamExt};
        use tokio::io::AsyncReadExt;
        use tokio::net::{TcpListener, UdpSocket};
        use tokio_tungstenite::{connect_async, tungstenite::Message as WsMessage};

        let relay_listener = TcpListener::bind("127.0.0.1:0").await.expect("relay bind");
        let relay_addr = relay_listener.local_addr().expect("relay addr");
        let app = ferryx_rd_relay::router(ferryx_rd_relay::RelayConfig::from_secret(
            b"test-secret".to_vec(),
        ))
        .into_make_service_with_connect_info::<SocketAddr>();
        tokio::spawn(async move {
            let _ = axum::serve(relay_listener, app).await;
        });

        let tcp_listener = TcpListener::bind("127.0.0.1:0").await.expect("tcp bind");
        let local_tcp = tcp_listener.local_addr().expect("tcp addr");
        let udp = UdpSocket::bind("127.0.0.1:0").await.expect("udp bind");
        let local_udp = udp.local_addr().expect("udp addr");
        let host_config = HostRelayConfig {
            url: format!("ws://{relay_addr}"),
            host_id: "host-1".to_owned(),
            secret: b"test-secret".to_vec(),
            local_tcp,
            local_udp,
        };
        tokio::spawn(async move {
            let _ = serve_registration(&host_config, READ_DEADLINE).await;
        });

        let token = relay_token(b"test-secret", "host-1");
        let mut client = None;
        for _ in 0..50 {
            let Ok((mut stream, _)) =
                connect_async(format!("ws://{relay_addr}/connect/host-1")).await
            else {
                tokio::time::sleep(Duration::from_millis(20)).await;
                continue;
            };
            if stream
                .send(WsMessage::Text(
                    serde_json::to_string(&RelayControl::Connect {
                        host_id: "host-1".into(),
                        token: token.clone(),
                    })
                    .expect("connect json")
                    .into(),
                ))
                .await
                .is_err()
            {
                continue;
            }
            let accepted = tokio::time::timeout(Duration::from_secs(1), async {
                loop {
                    match stream.next().await {
                        Some(Ok(WsMessage::Text(text))) => {
                            let Ok(control) = serde_json::from_str::<RelayControl>(text.as_str())
                            else {
                                continue;
                            };
                            if matches!(control, RelayControl::Connected) {
                                return true;
                            }
                            if matches!(control, RelayControl::Error { .. }) {
                                return false;
                            }
                        }
                        Some(Ok(WsMessage::Ping(payload))) => {
                            if stream.send(WsMessage::Pong(payload)).await.is_err() {
                                return false;
                            }
                        }
                        _ => return false,
                    }
                }
            })
            .await;
            if matches!(accepted, Ok(true)) {
                client = Some(stream);
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let mut client = client.expect("host did not accept");

        let (mut accepted, _) = tokio::time::timeout(Duration::from_secs(2), tcp_listener.accept())
            .await
            .expect("accept timeout")
            .expect("accept");
        let tcp_payload = b"tcp-via-host-relay";
        let udp_payload = b"udp-via-host-relay";
        let mut tcp_frame = vec![0_u8; 17 + tcp_payload.len()];
        tcp_frame[16] = RELAY_CHANNEL_TCP;
        tcp_frame[17..].copy_from_slice(tcp_payload);
        let mut udp_frame = vec![0_u8; 17 + udp_payload.len()];
        udp_frame[16] = RELAY_CHANNEL_UDP;
        udp_frame[17..].copy_from_slice(udp_payload);
        client
            .send(WsMessage::Binary(tcp_frame.into()))
            .await
            .expect("send tcp");
        client
            .send(WsMessage::Binary(udp_frame.into()))
            .await
            .expect("send udp");

        let mut got_tcp = vec![0_u8; tcp_payload.len()];
        tokio::time::timeout(Duration::from_secs(2), accepted.read_exact(&mut got_tcp))
            .await
            .expect("tcp timeout")
            .expect("tcp read");
        assert_eq!(got_tcp, tcp_payload);
        let mut got_udp = vec![0_u8; udp_payload.len()];
        let (size, _) = tokio::time::timeout(Duration::from_secs(2), udp.recv_from(&mut got_udp))
            .await
            .expect("udp timeout")
            .expect("udp recv");
        assert_eq!(&got_udp[..size], udp_payload);
    }

    #[tokio::test]
    async fn write_downlink_dispatches_by_uuid_key_and_ignores_unknown_session() {
        let session = Uuid::new_v4();
        let unknown = Uuid::new_v4();
        let (downlink, mut downlink_rx) = mpsc::unbounded_channel();
        let mut sessions = HashMap::new();
        sessions.insert(session, SessionLink { downlink });

        let tcp_frame = encode_relay_frame(session.as_bytes(), RELAY_CHANNEL_TCP, b"abc").unwrap();
        let udp_frame = encode_relay_frame(session.as_bytes(), RELAY_CHANNEL_UDP, b"xyz").unwrap();
        let missing_frame =
            encode_relay_frame(unknown.as_bytes(), RELAY_CHANNEL_UDP, b"drop").unwrap();

        write_downlink(&tcp_frame, &sessions).await.unwrap();
        write_downlink(&udp_frame, &sessions).await.unwrap();
        write_downlink(&missing_frame, &sessions).await.unwrap();

        match downlink_rx.try_recv().unwrap() {
            Downlink::Tcp(bytes) => assert_eq!(bytes, b"abc"),
            Downlink::Udp(_) => panic!("expected tcp downlink"),
        }
        match downlink_rx.try_recv().unwrap() {
            Downlink::Udp(bytes) => assert_eq!(bytes, b"xyz"),
            Downlink::Tcp(_) => panic!("expected udp downlink"),
        }
        assert!(downlink_rx.try_recv().is_err());
    }

    #[tokio::test]
    #[ignore = "10WH benchmark"]
    async fn bench_10wh_host_relay_downlink_dispatch() {
        let session = Uuid::new_v4();
        let (downlink, mut downlink_rx) = mpsc::unbounded_channel();
        let mut sessions = HashMap::new();
        sessions.insert(session, SessionLink { downlink });
        let payload = vec![0x11_u8; 1200];
        let frame = encode_relay_frame(session.as_bytes(), RELAY_CHANNEL_UDP, &payload).unwrap();
        let started = std::time::Instant::now();
        for _ in 0..50_000 {
            write_downlink(&frame, &sessions).await.unwrap();
            let _ = downlink_rx.try_recv();
        }
        println!(
            "10WH_BENCH ferryx-rd-host downlink_50k_1200B={:.3}ms",
            started.elapsed().as_secs_f64() * 1000.0
        );
    }
}
