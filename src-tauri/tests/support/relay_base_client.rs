//! A client of the base revision (b0ef0fb3a, build 2026.1208.2): its requests, sent byte for byte.
//!
//! It knows one relay, the canonical one, and nothing about home nodes. No current client code
//! writes these requests, so a change of ours cannot change what an old client is taken to send.

use ferryx_lib::remote::attach_identity::generate_attach_identity;
use serde_json::Value;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::protocol::Role;
use tokio_tungstenite::WebSocketStream;

use crate::clients::{Live, MachineKey, Phone};
use crate::suite::{refusal, DIAL};

const PAIR: &str = "\
POST /api/v1/pair/exchange HTTP/1.1
content-type: application/json
x-ferryx-client-build: ferryx/2026.1208.2
accept: */*
host: {host}
content-length: {length}

{\"attachPublicKey\":\"{key}\",\"code\":\"{pin}\",\"deviceName\":\"Ferryx Desktop\",\"pin\":\"{pin}\"}";

const ALLOCATE: &str = "\
POST /api/v1/attach/session?e2e=1 HTTP/1.1
authorization: Bearer {token}
content-type: application/json
x-ferryx-client-build: ferryx/2026.1208.2
accept: */*
host: {host}
content-length: {length}

{\"machineId\":\"{machine}\"}";

const TUNNEL: &str = "\
GET /tunnel/opaque/{session} HTTP/1.1
Host: {host}
Connection: Upgrade
Upgrade: websocket
Sec-WebSocket-Version: 13
Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==

";

/// The requests of a client that lets the relay read its traffic. Relays refuse them now.
const PLAINTEXT: [(&str, &str); 3] = [
    (
        "capabilities",
        "\
GET /host/{machine}/api/v1/capabilities HTTP/1.1
x-ferryx-client-build: ferryx/2026.1208.2
authorization: Bearer {token}
accept: */*
host: {host}

",
    ),
    (
        "socket ticket",
        "\
POST /host/{machine}/api/v1/socket-ticket HTTP/1.1
authorization: Bearer {token}
content-type: application/json
x-ferryx-client-build: ferryx/2026.1208.2
accept: */*
host: {host}
content-length: {length}

{\"target\":\"/api/v1/events\"}",
    ),
    (
        "event socket",
        "\
GET /host/{machine}/api/v1/events?ticket=6b0f4c1e-6c53-4c0e-9a51-0f6f5b1f9d10 HTTP/1.1
Host: {host}
Connection: Upgrade
Upgrade: websocket
Sec-WebSocket-Version: 13
Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==

",
    ),
];

/// Pairs an old client with a PIN at the canonical relay.
pub async fn pair(relay: &str, pin: &str, machine: &MachineKey) -> Result<Phone, String> {
    let key = generate_attach_identity();
    let values = [("key", key.public_key.as_str()), ("pin", pin)];
    let answer = json(relay, PAIR, &values).await?;
    Phone::paired(key, machine, &answer)
}

/// Opens an encrypted session at the canonical relay and reads numbers from `port` through it.
pub async fn open(relay: &str, phone: &Phone, port: u16) -> Result<Live, String> {
    let dial = async {
        let session = json(relay, ALLOCATE, &credentials(phone)).await?;
        let id = session["sessionId"].as_str().ok_or("no session id")?;
        let (status, _, tcp) = send(relay, TUNNEL, &[("session", id)]).await?;
        if status != 101 {
            return Err(format!("{status} instead of the tunnel"));
        }
        let tunnel = WebSocketStream::from_raw_socket(tcp, Role::Client, None).await;
        phone.count(tunnel, id, port).await
    };
    let opened = timeout(DIAL, dial).await;
    opened.unwrap_or_else(|_| Err(format!("no session within {DIAL:?}")))
}

/// What the relay answers to the requests that would travel unencrypted, by the name of each.
pub async fn plaintext(relay: &str, phone: &Phone) -> Vec<(&'static str, String)> {
    let mut answers = Vec::new();
    for (name, request) in PLAINTEXT {
        let answer = match json(relay, request, &credentials(phone)).await {
            Ok(_) => "served".into(),
            Err(refusal) => refusal,
        };
        answers.push((name, answer));
    }
    answers
}

fn credentials(phone: &Phone) -> [(&'static str, &str); 2] {
    [
        ("token", phone.token.as_str()),
        ("machine", phone.machine.machine_id.as_str()),
    ]
}

/// The JSON of a successful answer, or the status and code of a refusal.
async fn json(relay: &str, request: &str, values: &[(&str, &str)]) -> Result<Value, String> {
    let exchange = async {
        let (status, head, mut tcp) = send(relay, request, values).await?;
        let body = body(&head, &mut tcp)
            .await
            .map_err(|error| format!("{status} without its body: {error}"))?;
        let body = serde_json::from_slice(&body).unwrap_or(Value::Null);
        match status {
            200 => Ok(body),
            _ => Err(refusal(status, &body)),
        }
    };
    let answered = timeout(DIAL, exchange).await;
    answered.unwrap_or_else(|_| Err(format!("no answer within {DIAL:?}")))
}

/// Sends a request with its `values` filled in. Returns the status, the head and the connection,
/// from which nothing after the head was read.
async fn send(
    relay: &str,
    request: &str,
    values: &[(&str, &str)],
) -> Result<(u16, String, TcpStream), String> {
    let host = relay.strip_prefix("http://").expect("a loopback relay");
    let filled = values
        .iter()
        .fold(request.to_owned(), |text, (name, value)| {
            text.replace(&format!("{{{name}}}"), value)
        });
    let (head, body) = filled.split_once("\n\n").expect("an empty line");
    let head = head
        .replace("{host}", host)
        .replace("{length}", &body.len().to_string())
        .replace('\n', "\r\n");
    let lost = |error: std::io::Error| format!("the relay is gone: {error}");
    let mut tcp = TcpStream::connect(host).await.map_err(lost)?;
    let bytes = format!("{head}\r\n\r\n{body}");
    tcp.write_all(bytes.as_bytes()).await.map_err(lost)?;
    let mut answer = Vec::new();
    while !answer.ends_with(b"\r\n\r\n") {
        answer.push(tcp.read_u8().await.map_err(lost)?);
    }
    let answer = String::from_utf8_lossy(&answer).into_owned();
    let status = answer.split(' ').nth(1).and_then(|code| code.parse().ok());
    Ok((status.ok_or("the answer has no status")?, answer, tcp))
}

async fn body(head: &str, tcp: &mut TcpStream) -> std::io::Result<Vec<u8>> {
    let header = |name: &str| {
        head.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name).then(|| value.trim())
        })
    };
    let invalid = |_: std::num::ParseIntError| std::io::ErrorKind::InvalidData;
    if header("transfer-encoding") != Some("chunked") {
        let length = header("content-length").unwrap_or("0");
        let mut body = vec![0; length.parse::<usize>().map_err(invalid)?];
        tcp.read_exact(&mut body).await?;
        return Ok(body);
    }
    let mut body = Vec::new();
    loop {
        let mut line = Vec::new();
        while !line.ends_with(b"\r\n") {
            line.push(tcp.read_u8().await?);
        }
        let size = String::from_utf8_lossy(&line);
        let size = usize::from_str_radix(size.trim(), 16).map_err(invalid)?;
        let mut chunk = vec![0; size + 2];
        tcp.read_exact(&mut chunk).await?;
        if size == 0 {
            return Ok(body);
        }
        body.extend_from_slice(&chunk[..size]);
    }
}
