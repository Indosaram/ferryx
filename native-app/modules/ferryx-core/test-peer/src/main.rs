//! A throwaway machine for the device checks: the real Noise IK responder, the daemon's WebRTC
//! driver, and an impostor that does not hold the pinned key. It keeps no account and no state.
//!
//!   ferryx-core-test-peer keygen <file>    writes a new identity, prints its public key
//!   ferryx-core-test-peer serve <identity file> <direct addr> <impostor addr> <ICE IP> <sample command>
//!
//! Inside a tunnel a stream starts either with `ECHO\n` (every later byte comes back; `ECHO 30\n`
//! stops reading for 30 s after 5 MiB), with `SINK <bytes per second> <length>\n` (the bytes are read
//! no faster than that and their SHA-256 in hex comes back as one line), or with an HTTP request:
//! `/api/v1/direct/webrtc/offer`, `/report` (the body is printed), `/sample` (runs the sample command
//! with the body as its argument and returns the output), or `/api/v1/victim/start` and `.../kill`
//! (a second peer on ports 18972 and 18973, which is then killed with SIGKILL).
//!
//! With FERRYX_PEER_UPSTREAM=<addr>, the daemon's own code serves every session to the gateway
//! there, so a stand-in such as src/features/testing/gateway.mjs answers.

use std::collections::HashSet;
use std::future::Future;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::Mutex;

use ferryx_attach_core::{
    generate_attach_identity, parse_attach_identity, serialize_attach_identity, AttachIdentity,
    AttachResponder, WebSocketByteStream,
};
use ferryx_mobile_ffi::attach_bridge::secure_byte_stream;
use ferryx_remote_core::session_transport::serve_secure_gateway;
use ferryx_remote_direct::webrtc_direct::{random_ice_creds, start_driver, DirectRtc, IceSocket};
use futures_util::{SinkExt, StreamExt};
use sha2::{Digest, Sha256};
use str0m::{change::SdpOffer, Candidate, Rtc};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio_tungstenite::tungstenite::Message;

const MACHINE_ID: &str = "test-peer";
const EPOCH: &str = "1";

struct Peer {
    identity: AttachIdentity,
    ice_ip: IpAddr,
    sample_command: String,
    started: Instant,
    identity_file: String,
    victim: Mutex<Option<Child>>,
    upstream: Option<String>,
}

impl Peer {
    fn log(&self, line: impl std::fmt::Display) {
        println!("{:10.3} {line}", self.started.elapsed().as_secs_f64());
    }
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["keygen", file] => {
            let identity = generate_attach_identity();
            std::fs::write(
                file,
                serialize_attach_identity(&identity).expect("serialize"),
            )
            .expect("write identity");
            println!("{}", identity.public_key);
        }
        ["serve", file, direct, impostor, ice_ip, sample_command] => {
            let peer = Arc::new(Peer {
                identity: parse_attach_identity(&std::fs::read(file).expect("identity"))
                    .expect("identity"),
                ice_ip: ice_ip.parse().expect("ICE IP"),
                sample_command: sample_command.to_string(),
                started: Instant::now(),
                identity_file: file.to_string(),
                victim: Mutex::new(None),
                upstream: std::env::var("FERRYX_PEER_UPSTREAM").ok(),
            });
            let machine = TcpListener::bind(direct).await.expect("bind direct");
            let forger = TcpListener::bind(impostor).await.expect("bind impostor");
            peer.log(format_args!(
                "READY direct={} impostor={}",
                machine.local_addr().expect("address"),
                forger.local_addr().expect("address")
            ));
            loop {
                tokio::select! {
                    accepted = machine.accept() => {
                        if let Ok((tcp, _)) = accepted {
                            tokio::spawn(serve_direct(Arc::clone(&peer), tcp));
                        }
                    }
                    accepted = forger.accept() => {
                        if let Ok((tcp, _)) = accepted {
                            tokio::spawn(serve_impostor(Arc::clone(&peer), tcp));
                        }
                    }
                }
            }
        }
        _ => {
            eprintln!("usage: keygen <file> | serve <identity> <direct> <impostor> <ICE IP> <sample command>");
            std::process::exit(2);
        }
    }
}

async fn serve_direct(peer: Arc<Peer>, tcp: TcpStream) {
    let Ok(socket) = tokio_tungstenite::accept_async(tcp).await else {
        return;
    };
    attach(peer, WebSocketByteStream::new(socket), "direct".to_string()).await;
}

/// Answers the first message with a forged second one and records everything the phone sends.
async fn serve_impostor(peer: Arc<Peer>, tcp: TcpStream) {
    let Ok(mut socket) = tokio_tungstenite::accept_async(tcp).await else {
        return;
    };
    let forged = [&96u32.to_be_bytes()[..], &[7u8; 96]].concat();
    let mut lengths = Vec::new();
    while let Some(Ok(message)) = socket.next().await {
        let Message::Binary(bytes) = message else {
            continue;
        };
        lengths.push(bytes.len());
        if lengths.len() == 1 {
            let _ = socket.send(Message::Binary(forged.clone().into())).await;
        }
    }
    peer.log(format_args!(
        "IMPOSTOR closed, messages from the phone: {lengths:?} bytes"
    ));
}

/// Boxed, so that `offer` -> `attach` -> `serve` -> `answer` -> `offer` has a nameable Send future.
fn attach<S>(
    peer: Arc<Peer>,
    carrier: S,
    session: String,
) -> Pin<Box<dyn Future<Output = ()> + Send>>
where
    S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    Box::pin(async move {
        let responder =
            AttachResponder::new(&peer.identity, MACHINE_ID, &session, EPOCH).expect("responder");
        match responder.accept(carrier, |_| true).await {
            Ok((secure, _)) => match peer.upstream.clone() {
                Some(upstream) => {
                    let gateway = move || TcpStream::connect(upstream.clone());
                    if let Err(error) = serve_secure_gateway(secure, gateway).await {
                        peer.log(format_args!("GATEWAY session ended: {error}"));
                    }
                }
                None => serve(peer, secure_byte_stream(secure)).await,
            },
            Err(error) => peer.log(format_args!(
                "REFUSED handshake, application bytes 0: {error}"
            )),
        }
    })
}

async fn serve<S: AsyncRead + AsyncWrite + Unpin>(peer: Arc<Peer>, mut stream: S) {
    let mut pending = Vec::new();
    let mut chunk = vec![0u8; 64 * 1024];
    while !((pending.starts_with(b"ECHO") || pending.starts_with(b"SINK"))
        && pending.contains(&b'\n'))
    {
        if let Some((request, body)) = take_request(&mut pending) {
            let answer = answer(&peer, &request, body).await;
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                answer.len()
            );
            if stream.write_all(head.as_bytes()).await.is_err()
                || stream.write_all(&answer).await.is_err()
            {
                return;
            }
            continue;
        }
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(count) => pending.extend_from_slice(&chunk[..count]),
        }
    }
    let mut hash = Sha256::new();
    let mut echoed = 0usize;
    let line = pending
        .iter()
        .position(|byte| *byte == b'\n')
        .unwrap_or_default();
    let mut first = pending.split_off(line + 1);
    if pending.starts_with(b"SINK") {
        let words = String::from_utf8_lossy(&pending[4..line]).into_owned();
        let mut words = words
            .split_whitespace()
            .filter_map(|word| word.parse::<usize>().ok());
        if let (Some(rate), Some(length)) = (words.next(), words.next()) {
            sink(&peer, &mut stream, first, rate, length).await;
        }
        return;
    }
    let mut pause: Option<u64> = std::str::from_utf8(&pending[4..line])
        .ok()
        .and_then(|seconds| seconds.trim().parse().ok());
    loop {
        if !first.is_empty() {
            hash.update(&first);
            echoed += first.len();
            if stream.write_all(&first).await.is_err() {
                break;
            }
        }
        if echoed >= 5 * 1024 * 1024 {
            if let Some(seconds) = pause.take() {
                // The stall itself is what is under test.
                peer.log(format_args!(
                    "PAUSE not reading for {seconds} s at {echoed} bytes"
                ));
                tokio::time::sleep(Duration::from_secs(seconds)).await;
                peer.log("PAUSE reading again");
            }
        }
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(count) => first = chunk[..count].to_vec(),
        }
    }
    let digest: String = hash
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    peer.log(format_args!("ECHO closed, {echoed} bytes, sha256 {digest}"));
}

/// A slow reader: the throttle is what is under test, and it is here rather than in the network.
async fn sink<S: AsyncRead + AsyncWrite + Unpin>(
    peer: &Peer,
    stream: &mut S,
    first: Vec<u8>,
    rate: usize,
    length: usize,
) {
    let started = tokio::time::Instant::now();
    let mut hash = Sha256::new();
    hash.update(&first);
    let mut taken = first.len();
    let mut chunk = vec![0u8; 64 * 1024];
    while taken < length {
        tokio::time::sleep_until(started + Duration::from_secs_f64(taken as f64 / rate as f64))
            .await;
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(count) => {
                hash.update(&chunk[..count]);
                taken += count;
            }
        }
    }
    let digest: String = hash
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let seconds = started.elapsed().as_secs_f64();
    peer.log(format_args!(
        "SINK {taken} of {length} bytes in {seconds:.1} s, sha256 {digest}"
    ));
    if stream
        .write_all(format!("{digest}\n").as_bytes())
        .await
        .is_ok()
    {
        // Until the phone closes, so that the answer is not lost to a reset.
        while matches!(stream.read(&mut chunk).await, Ok(count) if count > 0) {}
    }
}

/// Starts a second peer and returns once it listens.
async fn start_victim(peer: &Peer) {
    let mut child = Command::new(std::env::current_exe().expect("own path"))
        .args([
            "serve",
            &peer.identity_file,
            "127.0.0.1:18972",
            "127.0.0.1:18973",
        ])
        .args([&peer.ice_ip.to_string(), "true"])
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("victim");
    let mut lines = BufReader::new(child.stdout.take().expect("piped")).lines();
    while let Some(line) = lines.next_line().await.expect("victim output") {
        if line.contains("READY") {
            break;
        }
    }
    // Drained, so that the victim never blocks on its own log.
    tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
    *peer.victim.lock().await = Some(child);
}

/// The request line and body of the first complete HTTP request in `pending`, removed from it.
fn take_request(pending: &mut Vec<u8>) -> Option<(String, Vec<u8>)> {
    let end = pending
        .windows(4)
        .position(|window| window == b"\r\n\r\n")?;
    let head = String::from_utf8_lossy(&pending[..end]).into_owned();
    let length = head
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.trim().parse().ok())
        .unwrap_or(0);
    let total = end + 4 + length;
    if pending.len() < total {
        return None;
    }
    let body = pending[end + 4..total].to_vec();
    pending.drain(..total);
    Some((head.lines().next().unwrap_or_default().to_string(), body))
}

async fn answer(peer: &Arc<Peer>, request: &str, body: Vec<u8>) -> Vec<u8> {
    match request.split(' ').nth(1) {
        Some("/api/v1/direct/webrtc/offer") => offer(peer, &body).await,
        Some("/report") => {
            peer.log(format_args!("REPORT {}", String::from_utf8_lossy(&body)));
            b"{}".to_vec()
        }
        Some("/api/v1/victim/start") => {
            start_victim(peer).await;
            b"{}".to_vec()
        }
        Some("/api/v1/victim/kill") => {
            if let Some(mut child) = peer.victim.lock().await.take() {
                child.kill().await.expect("kill the victim");
                peer.log("VICTIM killed");
                return br#"{"killed":true}"#.to_vec();
            }
            b"{}".to_vec()
        }
        Some("/sample") => {
            let tag = String::from_utf8_lossy(&body).into_owned();
            let output = tokio::process::Command::new("bash")
                .args(["-c", &peer.sample_command, "sample", &tag])
                .output()
                .await
                .expect("sample command");
            let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
            peer.log(format_args!("SAMPLE {tag}: {}", text.replace('\n', " | ")));
            serde_json::json!({ "sample": text })
                .to_string()
                .into_bytes()
        }
        _ => b"{}".to_vec(),
    }
}

/// Answers a WebRTC offer with one host candidate, as the gateway does, and attaches on the channel.
async fn offer(peer: &Arc<Peer>, body: &[u8]) -> Vec<u8> {
    let request: serde_json::Value = serde_json::from_slice(body).expect("offer");
    let offer = SdpOffer::from_sdp_string(request["sdp"].as_str().expect("sdp")).expect("sdp");
    let socket = UdpSocket::bind((peer.ice_ip, 0)).await.expect("ICE socket");
    let local = socket.local_addr().expect("ICE address");
    let mut rtc = DirectRtc::build(
        Rtc::builder().set_local_ice_credentials(random_ice_creds()),
        Instant::now(),
    );
    rtc.add_local_candidate(Candidate::host(local, "udp").expect("candidate"));
    let answer = rtc.sdp_api().accept_offer(offer).expect("offer");
    let session = format!("fxw1|{}", uuid::Uuid::new_v4());
    peer.log(format_args!("WEBRTC offer answered on {local}"));
    let sockets = vec![IceSocket {
        socket: Arc::new(socket),
        local,
    }];
    let (peer, id) = (Arc::clone(peer), session.clone());
    tokio::spawn(async move {
        let mut driver = tokio::task::JoinSet::new();
        match start_driver(&mut driver, rtc, sockets, HashSet::new()).await {
            Ok(stream) => attach(peer, stream, id).await,
            Err(_) => peer.log("WEBRTC the channel never opened"),
        }
        let _ = driver.join_next().await;
    });
    serde_json::json!({ "sdp": answer.to_sdp_string(), "sessionId": session })
        .to_string()
        .into_bytes()
}
