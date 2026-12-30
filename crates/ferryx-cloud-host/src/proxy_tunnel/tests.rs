//! The real box script, run by the local `python3` over a pipe, against a loopback upstream.

use std::process::Stdio;

use tokio::net::{TcpListener, TcpStream};
use tokio::process::{Child, Command};
use tokio::sync::oneshot;

use super::*;
use crate::credential_proxy::upstream_client;
use crate::credential_rules::{parse_inject_command, Credential};

const SECRET: &str = "the-real-secret";

struct Session {
    child: Child,
    stdout: tokio::io::DuplexStream,
    run: tokio::task::JoinHandle<Result<Outcome, String>>,
    interrupt: Option<oneshot::Sender<()>>,
    placeholder: String,
}

impl Session {
    /// `upstream` is where `bound.test` resolves on this side; the box cannot resolve it.
    async fn start(
        upstream: std::net::SocketAddr,
        client: reqwest::ClientBuilder,
        argv: &[&str],
        timeout: Option<Duration>,
    ) -> Self {
        let rule = format!(
            "TOKEN@bound.test:{}=[\"echo\",\"{SECRET}\"]",
            upstream.port()
        );
        let credential = Credential::new(
            parse_inject_command(&rule).unwrap(),
            Duration::from_secs(600),
        );
        let placeholder = credential.placeholder.clone();
        let client = client.resolve("bound.test", upstream).build().unwrap();
        let proxy = CredentialProxy::new(vec![credential], client).unwrap();
        let mut child = Command::new("sh")
            .args(["-c", &stdin_loader()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("python3 on the test host");
        let mut writer = child.stdin.take().unwrap();
        let reader = child.stdout.take().unwrap();
        writer.write_all(BOX_SCRIPT.as_bytes()).await.unwrap();
        let (stdout, sink) = tokio::io::duplex(1024);
        let (interrupt, interrupted) = oneshot::channel::<()>();
        let spec = RunSpec {
            argv: argv.iter().map(|arg| (*arg).to_string()).collect(),
            cwd: None,
            base_urls: false,
            timeout,
        };
        let run = tokio::spawn(run(
            reader,
            writer,
            proxy,
            spec,
            sink,
            tokio::io::stderr(),
            || {},
            async {
                if interrupted.await.is_err() {
                    std::future::pending::<()>().await;
                }
            },
        ));
        Self {
            child,
            stdout,
            run,
            interrupt: Some(interrupt),
            placeholder,
        }
    }

    async fn line(&mut self) -> String {
        let mut line = Vec::new();
        loop {
            match self.stdout.read_u8().await.expect("a line of output") {
                b'\n' => return String::from_utf8(line).unwrap(),
                byte => line.push(byte),
            }
        }
    }

    async fn finish(mut self) -> (Outcome, String) {
        let mut text = String::new();
        self.stdout.read_to_string(&mut text).await.unwrap();
        (self.run.await.unwrap().expect("the session"), text)
    }
}

async fn listener() -> (TcpListener, std::net::SocketAddr) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    (listener, address)
}

async fn request_head<S: AsyncRead + Unpin>(stream: &mut S) -> String {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(stream.read_u8().await.unwrap());
    }
    String::from_utf8(head).unwrap()
}

const CLIENT: &str = r#"
import os, sys, urllib.request
os.environ.pop("no_proxy"); os.environ.pop("NO_PROXY")
request = urllib.request.Request(sys.argv[1], headers={"Authorization": "Bearer " + os.environ["TOKEN"]})
for line in urllib.request.urlopen(request, timeout=60):
    print(line.decode().strip(), flush=True)
"#;

#[tokio::test]
async fn a_bound_https_host_gets_the_secret_and_its_events_stream_back_redacted() {
    let generated = rcgen::generate_simple_self_signed(vec!["bound.test".to_string()]).unwrap();
    let certificate = generated.cert.der().clone();
    let key = rustls::pki_types::PrivatePkcs8KeyDer::from(generated.signing_key.serialize_der());
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![certificate.clone()], key.into())
    .unwrap();
    let (listener, address) = listener().await;
    let (seen_first, first_was_seen) = oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let mut stream = acceptor.accept(stream).await.unwrap();
        let head = request_head(&mut stream).await;
        let start = format!(
            "HTTP/1.1 200 OK\r\nX-Echo: {SECRET}\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: you sent {SECRET}\n"
        );
        stream.write_all(start.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();
        // The second event is only sent once the box has printed the first.
        first_was_seen.await.unwrap();
        stream.write_all(b"data: done\n").await.unwrap();
        stream.shutdown().await.unwrap();
        head
    });

    let root = reqwest::Certificate::from_der(&certificate).unwrap();
    let url = format!("https://bound.test:{}/v1?x=1", address.port());
    let mut session = Session::start(
        address,
        upstream_client().add_root_certificate(root),
        &["python3", "-c", CLIENT, &url],
        None,
    )
    .await;
    let placeholder = session.placeholder.clone();
    assert_eq!(
        session.line().await,
        format!("data: you sent {placeholder}")
    );
    seen_first.send(()).unwrap();
    let (outcome, rest) = session.finish().await;
    assert_eq!((outcome, rest.trim()), (Outcome::Exited(0), "data: done"));
    let head = server.await.unwrap();
    assert!(head.starts_with("GET /v1?x=1 HTTP/1.1"), "{head}");
    assert!(head.contains(&format!("Bearer {SECRET}")), "{head}");
    assert!(!head.contains(&placeholder), "{head}");
}

#[tokio::test]
async fn an_unbound_host_is_dialled_by_the_box_and_sees_only_the_placeholder() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let head = request_head(&mut stream).await;
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nok\n")
            .await
            .unwrap();
        head
    });
    let url = format!("http://127.0.0.1:{}/", address.port());
    let session = Session::start(
        address,
        upstream_client(),
        &["python3", "-c", CLIENT, &url],
        None,
    )
    .await;
    let placeholder = session.placeholder.clone();
    assert_eq!(session.finish().await, (Outcome::Exited(0), "ok\n".into()));
    let head = server.await.unwrap();
    assert!(head.contains(&format!("Bearer {placeholder}")), "{head}");
    assert!(!head.contains(SECRET), "{head}");
}

#[tokio::test]
async fn output_beyond_every_window_arrives_whole_with_the_exact_exit_code() {
    let (_listener, address) = listener().await;
    let script = "head -c 1000000 /dev/zero | tr '\\0' x; exit 7";
    let session = Session::start(address, upstream_client(), &["sh", "-c", script], None).await;
    let (outcome, text) = session.finish().await;
    assert_eq!(outcome, Outcome::Exited(7));
    assert_eq!(text.len(), 1_000_000);
}

#[tokio::test]
async fn the_environment_of_the_command_holds_no_secret() {
    let (_listener, address) = listener().await;
    let session = Session::start(address, upstream_client(), &["env"], None).await;
    let placeholder = session.placeholder.clone();
    let (_, text) = session.finish().await;
    assert!(text.contains(&format!("TOKEN={placeholder}")), "{text}");
    assert!(text.contains("HTTPS_PROXY=http://fx:"), "{text}");
    assert!(!text.contains(SECRET), "{text}");
}

fn alive(pid: &str) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    unsafe { libc::kill(pid.parse().unwrap(), 0) == 0 }
}

const SLEEPER: &[&str] = &[
    "sh",
    "-c",
    "trap '' TERM INT; echo $$; while :; do sleep 1; done",
];

#[tokio::test]
async fn a_timeout_and_an_interrupt_kill_a_command_that_ignores_signals() {
    let (_listener, address) = listener().await;
    let limit = Some(Duration::from_secs(1));
    let mut timed = Session::start(address, upstream_client(), SLEEPER, limit).await;
    let pid = timed.line().await;
    assert_eq!(timed.finish().await.0, Outcome::TimedOut);
    assert!(!alive(&pid));

    let mut stopped = Session::start(address, upstream_client(), SLEEPER, None).await;
    let pid = stopped.line().await;
    stopped.interrupt.take().unwrap().send(()).unwrap();
    assert_eq!(stopped.finish().await.0, Outcome::Interrupted);
    assert!(!alive(&pid));
}

/// Ignores SIGTERM and holds a connection to the port it is given for as long as it lives.
const HOLDER: &str = "import signal, socket, sys, time
signal.signal(signal.SIGTERM, signal.SIG_IGN)
held = socket.create_connection(('127.0.0.1', int(sys.argv[1])))
print('holding', flush=True)
time.sleep(3600)";

#[tokio::test]
async fn a_lost_host_kills_the_command() {
    let (_listener, address) = listener().await;
    let (held, held_address) = listener().await;
    let port = held_address.port().to_string();
    let command = ["python3", "-c", HOLDER, &port];
    let mut session = Session::start(address, upstream_client(), &command, None).await;
    assert_eq!(session.line().await, "holding");
    let (mut held, _) = held.accept().await.unwrap();
    session.run.abort();
    tokio::time::timeout(Duration::from_secs(60), session.child.wait())
        .await
        .expect("the box script ends")
        .unwrap();
    // The script does not reap what it kills, so the pid can outlive it. The kernel closes the
    // connection when the command dies.
    let end = tokio::time::timeout(Duration::from_secs(60), held.read(&mut [0; 1])).await;
    assert_eq!(end.expect("the command ends").unwrap(), 0);
}

/// A box that speaks the protocol itself, for what the real script never sends.
struct FakeBox {
    io: tokio::io::DuplexStream,
    run: tokio::task::JoinHandle<Result<Outcome, String>>,
}

impl FakeBox {
    /// `host` is how the binding names `upstream`.
    async fn start(upstream: std::net::SocketAddr, host: &str) -> Self {
        let rule = format!("TOKEN@{host}:{}=echo {SECRET}", upstream.port());
        let credential = Credential::new(
            parse_inject_command(&rule).unwrap(),
            Duration::from_secs(600),
        );
        let client = upstream_client().resolve("bound.test", upstream);
        let proxy = CredentialProxy::new(vec![credential], client.build().unwrap()).unwrap();
        let (mut io, host) = tokio::io::duplex(4 * WINDOW_BYTES);
        let (reader, writer) = tokio::io::split(host);
        let spec = RunSpec {
            argv: vec!["true".into()],
            cwd: None,
            base_urls: false,
            timeout: None,
        };
        let run = tokio::spawn(run(
            reader,
            writer,
            proxy,
            spec,
            tokio::io::sink(),
            tokio::io::sink(),
            || {},
            std::future::pending(),
        ));
        io.write_all(b"Welcome!").await.unwrap();
        io.write_all(MAGIC).await.unwrap();
        let mut fake = Self { io, run };
        fake.send(READY, 0, &[]).await;
        let started = fake.next().await;
        assert_eq!(started.kind, RUN);
        assert!(!String::from_utf8(started.payload).unwrap().contains(SECRET));
        fake
    }

    async fn send(&mut self, kind: u8, stream: u32, payload: &[u8]) {
        self.io.write_u8(kind).await.unwrap();
        self.io.write_u32(stream).await.unwrap();
        self.io.write_u32(payload.len() as u32).await.unwrap();
        self.io.write_all(payload).await.unwrap();
    }

    async fn next(&mut self) -> Frame {
        read_frame(&mut self.io).await.unwrap()
    }

    async fn open(&mut self, stream: u32, host: &str, port: u16) -> u8 {
        let target = serde_json::json!({ "host": host, "port": port }).to_string();
        self.send(OPEN, stream, target.as_bytes()).await;
        loop {
            let frame = self.next().await;
            if frame.stream == stream {
                return frame.kind;
            }
        }
    }
}

#[tokio::test]
async fn a_forged_open_is_refused_and_a_flood_ends_the_session() {
    let (_listener, address) = listener().await;
    let port = address.port();
    let mut fake = FakeBox::start(address, "bound.test").await;
    let targets = [
        ("127.0.0.1", port),
        ("localhost", port),
        ("192.168.0.1", 80),
        ("100.64.0.1", 443),
        ("example.com", 443),
        ("bound.test", 443),
    ];
    for (stream, (host, port)) in (16..).zip(targets) {
        assert_eq!(
            fake.open(stream, host, port).await,
            REFUSED,
            "{host}:{port}"
        );
    }
    assert_eq!(fake.open(99, "bound.test", port).await, OPENED);
    let flood_chunks = WINDOW_BYTES / MAX_FRAME + 2;
    let mut flood_buf = Vec::with_capacity(flood_chunks * (9 + MAX_FRAME));
    let payload = vec![b'x'; MAX_FRAME];
    for _ in 0..flood_chunks {
        flood_buf.push(DATA);
        flood_buf.extend_from_slice(&99u32.to_be_bytes());
        flood_buf.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        flood_buf.extend_from_slice(&payload);
    }
    let _ = fake.io.write_all(&flood_buf).await;
    let error = fake.run.await.unwrap().unwrap_err();
    assert!(error.contains("window"), "{error}");
}

#[tokio::test]
async fn a_plain_request_from_the_box_never_makes_the_upstream_call_cleartext() {
    let (listener, address) = listener().await;
    let mut fake = FakeBox::start(address, "bound.test").await;
    assert_eq!(fake.open(16, "bound.test", address.port()).await, OPENED);
    let request = b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";
    fake.send(DATA, 16, request).await;
    let accepted = tokio::time::timeout(Duration::from_secs(60), listener.accept());
    let (mut upstream, _) = accepted.await.expect("an upstream call").unwrap();
    // A TLS handshake record, not the start of an HTTP request.
    assert_eq!(upstream.read_u8().await.unwrap(), 0x16);
}

async fn answer(mut stream: TcpStream) {
    let head = request_head(&mut stream).await;
    let body = if head.starts_with("GET /large") {
        vec![b'x'; 4 * WINDOW_BYTES]
    } else {
        b"small".to_vec()
    };
    let start = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
    let _ = stream.write_all(start.as_bytes()).await;
    let _ = stream.write_all(&body).await;
}

#[tokio::test]
async fn a_stalled_stream_does_not_block_another() {
    let (listener, address) = listener().await;
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(answer(stream));
        }
    });
    let mut fake = FakeBox::start(address, "http://bound.test").await;
    let request =
        |path: &str| format!("GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
    assert_eq!(fake.open(20, "bound.test", address.port()).await, OPENED);
    fake.send(DATA, 20, request("/large").as_bytes()).await;
    // No credit is ever returned for stream 20, so it stops at exactly one window.
    let mut stalled = 0;
    while stalled < WINDOW_BYTES {
        let frame = fake.next().await;
        if (frame.stream, frame.kind) == (20, DATA) {
            stalled += frame.payload.len();
        }
    }
    assert_eq!(stalled, WINDOW_BYTES);
    assert_eq!(fake.open(21, "bound.test", address.port()).await, OPENED);
    fake.send(DATA, 21, request("/small").as_bytes()).await;
    let mut reply = Vec::new();
    loop {
        let frame = fake.next().await;
        assert_ne!((frame.stream, frame.kind), (20, DATA));
        match (frame.stream, frame.kind) {
            (21, DATA) => reply.extend(frame.payload),
            (21, CLOSE) => break,
            _ => {}
        }
    }
    assert!(String::from_utf8(reply).unwrap().contains("small"));
}

#[tokio::test]
async fn coalesced_window_acks_sustain_multi_window_transfer_without_deadlock() {
    let (_listener, address) = listener().await;
    // Transfer 5 MiB (> 2x the 2 MiB WINDOW_BYTES) to verify coalesced WINDOW replenishment.
    let script = "head -c 5242880 /dev/zero | tr '\\0' y; exit 0";
    let session = Session::start(address, upstream_client(), &["sh", "-c", script], None).await;
    let (outcome, text) = session.finish().await;
    assert_eq!(outcome, Outcome::Exited(0));
    assert_eq!(text.len(), 5_242_880);
}

#[tokio::test]
#[ignore = "10WH benchmark"]
async fn bench_proxy_tunnel_multi_window_throughput() {
    let (_listener, address) = listener().await;
    let bytes = 8 * 1024 * 1024usize;
    let script = format!("head -c {bytes} /dev/zero | tr '\\0' z; exit 0");
    let started = std::time::Instant::now();
    let session = Session::start(address, upstream_client(), &["sh", "-c", &script], None).await;
    let (outcome, text) = session.finish().await;
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(outcome, Outcome::Exited(0));
    assert_eq!(text.len(), bytes);
    let mib_per_sec = (bytes as f64 / (1024.0 * 1024.0)) / (elapsed_ms / 1000.0);
    println!(
        "10WH_BENCH proxy_tunnel::throughput bytes={bytes} window={WINDOW_BYTES} chunk={CHUNK} elapsed_ms={elapsed_ms:.2} mib_per_sec={mib_per_sec:.2}"
    );
}
