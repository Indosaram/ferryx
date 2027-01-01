//! A computer behind a relay: it holds the control channel that a daemon holds, answers the relay's
//! question about a device token, and ends the phone's sealed sessions with the real responder.
//! WebRTC offers go to the test peer of `modules/ferryx-core`, which has the daemon's driver.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ferryx_attach_core::{
    parse_attach_identity, AttachIdentity, AttachResponder, WebSocketByteStream,
};
use ferryx_mobile_ffi::attach_bridge::{secure_byte_stream, StreamParams};
use ferryx_mobile_ffi::tunnel::Tunnel;
use futures_util::StreamExt;
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};

const MACHINE_ID: &str = "test-peer";
const EPOCH: &str = "1";
/// The only device token this computer takes.
const DEVICE: &str = "Bearer device";

pub struct Machine {
    identity: AttachIdentity,
    dir: PathBuf,
    relay: String,
    peer: String,
}

/// Serves until the relay ends the control channel.
pub async fn run(identity: &str, dir: &str, relay: &str, token: &str, peer: &str) {
    let machine = Arc::new(Machine {
        identity: parse_attach_identity(&std::fs::read(identity).expect("identity"))
            .expect("identity"),
        dir: Path::new(dir).to_owned(),
        relay: relay.replacen("http", "ws", 1),
        peer: peer.to_owned(),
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

async fn session_of(machine: Arc<Machine>, session: String, opaque: bool) {
    let url = format!("{}/tunnel/data/{session}", machine.relay);
    let Ok((socket, _)) = tokio_tungstenite::connect_async(url).await else {
        return;
    };
    let stream = WebSocketByteStream::new(socket);
    if !opaque {
        return serve(&machine, stream).await;
    }
    let responder =
        AttachResponder::new(&machine.identity, MACHINE_ID, &session, EPOCH).expect("responder");
    match responder.accept(stream, |_| true).await {
        Ok((secure, _)) => serve(&machine, secure_byte_stream(secure)).await,
        Err(error) => println!("REFUSED {error}"),
    }
}

async fn serve<S: AsyncRead + AsyncWrite + Unpin>(machine: &Machine, mut stream: S) {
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
            "/api/v1/pair/exchange" => Some(json!({ "token": "device" }).to_string().into_bytes()),
            "/api/v1/capabilities" => Some(
                json!({ "directWebRtcV1": true, "stunServers": [] })
                    .to_string()
                    .into_bytes(),
            ),
            "/api/v1/direct/webrtc/offer" => offer(machine, &head, &body).await,
            "/report" => {
                println!("REPORT {}", String::from_utf8_lossy(&body));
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

/// Hands the offer to the test peer and returns its answer.
async fn offer(machine: &Machine, head: &str, body: &[u8]) -> Option<Vec<u8>> {
    let params = StreamParams {
        machine_id: MACHINE_ID.into(),
        session_id: "direct".into(),
        enrollment_epoch: EPOCH.into(),
        pinned_machine_attach_public_key: machine.identity.public_key.clone(),
        relay_origin: None,
        direct_ws_url: Some(format!("ws://{}", machine.peer)),
    };
    let tunnel = Tunnel::open(&machine.dir, &params, Duration::from_secs(10))
        .await
        .ok()?;
    tunnel
        .write_all([head.as_bytes(), b"\r\n\r\n", body].concat())
        .await
        .ok()?;
    let mut answer = Vec::new();
    loop {
        answer.extend(tunnel.read_next().await.ok()??);
        let Some(end) = answer.windows(4).position(|window| window == b"\r\n\r\n") else {
            continue;
        };
        if serde_json::from_slice::<Value>(&answer[end + 4..]).is_ok() {
            tunnel.shut_down().await;
            return Some(answer.split_off(end + 4));
        }
    }
}
