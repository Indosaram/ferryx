//! A computer behind a relay: it holds the control channel that a daemon holds, answers the relay's
//! question about a device token, and ends the phone's sealed sessions with the real responder.
//! It takes WebRTC offers with the daemon's own driver and serves the channel as the daemon does.

use std::collections::HashSet;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use base64::{engine::general_purpose::STANDARD, Engine};
use ferryx_attach_core::{
    parse_attach_identity, AttachIdentity, AttachResponder, WebSocketByteStream,
};
use ferryx_mobile_ffi::attach_bridge::secure_byte_stream;
use ferryx_remote_core::session_transport::serve_secure_gateway;
use ferryx_remote_direct::webrtc_direct::{random_ice_creds, start_driver, DirectRtc, IceSocket};
use futures_util::StreamExt;
use serde_json::{json, Value};
use str0m::{change::SdpOffer, Candidate, Rtc};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::task::JoinSet;
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};

const MACHINE_ID: &str = "test-peer";
const EPOCH: &str = "1";
/// The only device token this computer takes.
const DEVICE: &str = "Bearer device";

pub struct Machine {
    identity: AttachIdentity,
    relay: String,
    ice_ip: IpAddr,
    /// The file of the phone keys it knows; without one it takes every phone.
    bound: Option<String>,
    /// The drivers of the channels; dropping them is a computer that went away without a word.
    channels: Mutex<JoinSet<()>>,
}

impl Machine {
    fn admits(&self, key: &[u8; 32]) -> bool {
        let Some(bound) = &self.bound else {
            return true;
        };
        let keys = std::fs::read_to_string(bound).expect("bound keys");
        keys.lines().any(|line| line == STANDARD.encode(key))
    }
}

/// Serves until the relay ends the control channel.
pub async fn run(identity: &str, relay: &str, token: &str, ice_ip: &str, bound: Option<String>) {
    tracing_subscriber::fmt::init();
    let machine = Arc::new(Machine {
        identity: parse_attach_identity(&std::fs::read(identity).expect("identity"))
            .expect("identity"),
        relay: relay.replacen("http", "ws", 1),
        ice_ip: ice_ip.parse().expect("ICE address"),
        bound,
        channels: Mutex::default(),
    });
    let mut request = format!("{}/tunnel/control", machine.relay)
        .into_client_request()
        .expect("relay");
    let headers = request.headers_mut();
    headers.insert(
        "authorization",
        format!("Bearer {token}").parse().expect("token"),
    );
    headers.insert(
        "x-ferryx-machine-id",
        MACHINE_ID.parse().expect("machine id"),
    );
    let (mut control, _) = tokio_tungstenite::connect_async(request)
        .await
        .expect("control channel");
    println!("JOINED");
    while let Some(Ok(message)) = control.next().await {
        let Message::Text(text) = message else {
            continue;
        };
        let notice: Value = serde_json::from_str(&text).unwrap_or_default();
        let Some(session) = notice["session_id"].as_str() else {
            continue;
        };
        let opaque = notice["opaque"] == true;
        tokio::spawn(session_of(Arc::clone(&machine), session.to_owned(), opaque));
    }
    println!("LEFT");
}

/// Serves phones that come straight to `address`, if their key is in the file `bound`.
pub async fn listen(identity: &str, address: &str, bound: &str) {
    let machine = Arc::new(Machine {
        identity: parse_attach_identity(&std::fs::read(identity).expect("identity"))
            .expect("identity"),
        relay: String::new(),
        ice_ip: Ipv4Addr::LOCALHOST.into(),
        bound: Some(bound.to_owned()),
        channels: Mutex::default(),
    });
    let listener = TcpListener::bind(address).await.expect("address");
    println!("READY {}", listener.local_addr().expect("address"));
    loop {
        let (tcp, _) = listener.accept().await.expect("accept");
        tokio::spawn(direct_session(Arc::clone(&machine), tcp));
    }
}

async fn direct_session(machine: Arc<Machine>, tcp: TcpStream) {
    let Ok(socket) = tokio_tungstenite::accept_async(tcp).await else {
        return;
    };
    let responder =
        AttachResponder::new(&machine.identity, MACHINE_ID, "direct", EPOCH).expect("responder");
    match responder
        .accept(WebSocketByteStream::new(socket), |key| machine.admits(key))
        .await
    {
        Ok((secure, _)) => serve(Arc::clone(&machine), secure_byte_stream(secure), "direct").await,
        Err(error) => println!("REFUSED {error}"),
    }
}

async fn session_of(machine: Arc<Machine>, session: String, opaque: bool) {
    let url = format!("{}/tunnel/data/{session}", machine.relay);
    let Ok((socket, _)) = tokio_tungstenite::connect_async(url).await else {
        return;
    };
    let stream = WebSocketByteStream::new(socket);
    if !opaque {
        return serve(machine, stream, "relay").await;
    }
    let responder =
        AttachResponder::new(&machine.identity, MACHINE_ID, &session, EPOCH).expect("responder");
    match responder.accept(stream, |key| machine.admits(key)).await {
        Ok((secure, _)) => serve(Arc::clone(&machine), secure_byte_stream(secure), "relay").await,
        Err(error) => println!("REFUSED {error}"),
    }
}

async fn serve<S: AsyncRead + AsyncWrite + Unpin>(
    machine: Arc<Machine>,
    mut stream: S,
    route: &str,
) {
    let mut pending = Vec::new();
    while let Some((head, body)) = next_request(&mut stream, &mut pending).await {
        let path = head.split(' ').nth(1).unwrap_or_default();
        let admitted = head.lines().any(|line| {
            line.split_once(':').is_some_and(|(name, value)| {
                name.eq_ignore_ascii_case("authorization") && value.trim() == DEVICE
            })
        });
        // Like the gateway, it checks the token everywhere but where a phone gets one.
        let admitted = admitted || path == "/api/v1/pair/exchange";
        let answer = match path {
            _ if !admitted => None,
            "/api/v1/pair/exchange" => {
                println!("PAIR EXCHANGE {route}");
                Some(json!({ "token": "device" }).to_string().into_bytes())
            }
            "/api/v1/capabilities" => Some(
                json!({ "directWebRtcV1": true, "stunServers": [] })
                    .to_string()
                    .into_bytes(),
            ),
            "/api/v1/direct/webrtc/offer" => Some(offer(&machine, &body).await),
            "/lose-channels" => {
                *machine.channels.lock().unwrap() = JoinSet::new();
                Some(b"{}".to_vec())
            }
            "/report" => {
                println!("REPORT {route} {}", String::from_utf8_lossy(&body));
                Some(b"{}".to_vec())
            }
            _ => Some(b"{}".to_vec()),
        };
        let status = if admitted {
            "200 OK"
        } else {
            "401 Unauthorized"
        };
        let answer = answer.unwrap_or_default();
        let head = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            answer.len()
        );
        let answer = [head.as_bytes(), &answer].concat();
        // A WebSocket keeps what was written until it is flushed.
        if stream.write_all(&answer).await.is_err() || stream.flush().await.is_err() {
            return;
        }
    }
}

/// The next request, as its head and its body.
async fn next_request<S: AsyncRead + Unpin>(
    stream: &mut S,
    pending: &mut Vec<u8>,
) -> Option<(String, Vec<u8>)> {
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        if let Some(end) = pending.windows(4).position(|window| window == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&pending[..end]).into_owned();
            let length: usize = head
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .and_then(|(_, value)| value.trim().parse().ok())
                .unwrap_or(0);
            let total = end + 4 + length;
            while pending.len() < total {
                match stream.read(&mut chunk).await {
                    Ok(0) | Err(_) => return None,
                    Ok(count) => pending.extend_from_slice(&chunk[..count]),
                }
            }
            let body = pending[end + 4..total].to_vec();
            pending.drain(..total);
            return Some((head, body));
        }
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return None,
            Ok(count) => pending.extend_from_slice(&chunk[..count]),
        }
    }
}

/// Answers a WebRTC offer with one host candidate, as the gateway does.
async fn offer(machine: &Arc<Machine>, body: &[u8]) -> Vec<u8> {
    let request: Value = serde_json::from_slice(body).expect("offer");
    let offer = SdpOffer::from_sdp_string(request["sdp"].as_str().expect("sdp")).expect("sdp");
    let socket = UdpSocket::bind((machine.ice_ip, 0))
        .await
        .expect("ICE socket");
    let local = socket.local_addr().expect("ICE address");
    let mut rtc = DirectRtc::build(
        Rtc::builder().set_local_ice_credentials(random_ice_creds()),
        Instant::now(),
    );
    rtc.add_local_candidate(Candidate::host(local, "udp").expect("candidate"));
    let answer = rtc.sdp_api().accept_offer(offer).expect("offer");
    let session = format!("fxw1|{}", uuid::Uuid::new_v4());
    let sockets = vec![IceSocket {
        socket: Arc::new(socket),
        local,
    }];
    let opened = start_driver(
        &mut machine.channels.lock().unwrap(),
        rtc,
        sockets,
        HashSet::new(),
    );
    tokio::spawn(channel(Arc::clone(machine), opened, session.clone()));
    json!({ "sdp": answer.to_sdp_string(), "sessionId": session })
        .to_string()
        .into_bytes()
}

/// Boxed, so that `offer` -> `channel` -> `serve` -> `offer` has a nameable Send future.
fn channel<S>(
    machine: Arc<Machine>,
    opened: tokio::sync::oneshot::Receiver<S>,
    session: String,
) -> Pin<Box<dyn Future<Output = ()> + Send>>
where
    S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    Box::pin(async move {
        let Ok(stream) = opened.await else {
            return println!("the channel never opened");
        };
        let responder = AttachResponder::new(&machine.identity, MACHINE_ID, &session, EPOCH)
            .expect("responder");
        let secure = match responder.accept(stream, |key| machine.admits(key)).await {
            Ok((secure, _)) => secure,
            Err(error) => return println!("REFUSED {error}"),
        };
        let gateway = move || {
            let (near, far) = tokio::io::duplex(64 * 1024);
            tokio::spawn(serve(Arc::clone(&machine), far, "webrtc"));
            async move { Ok::<_, std::io::Error>(near) }
        };
        let ended = serve_secure_gateway(secure, gateway).await;
        println!("the channel ended: {ended:?}");
    })
}
