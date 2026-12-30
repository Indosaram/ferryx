//! The host half of the credential tunnel: one byte stream to a box, multiplexed.
//!
//! The peer is `resources/cloud-host/proxy-tunnel.py`, which documents the frame layout. It runs
//! the command, and opens a stream here for each connection to a bound host. The box is not
//! trusted, so a target is checked again on this side, the number of streams is capped, and a peer
//! that sends more than its window ends the session.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, Semaphore};
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

use super::credential_proxy::CredentialProxy;

pub const BOX_SCRIPT: &str =
    include_str!("../../../src-tauri/resources/cloud-host/proxy-tunnel.py");
/// Where `cloud proxy` leaves its settings on the box, for other shells there to source.
pub const BOX_ENV_FILE: &str = "~/.ferryx-cloud/proxy-env";

const MAGIC: &[u8] = b"\nFXTUNNEL1\n";
const READY: u8 = 1;
const OPEN: u8 = 2;
const OPENED: u8 = 3;
const REFUSED: u8 = 4;
const DATA: u8 = 5;
const CLOSE: u8 = 6;
const WINDOW: u8 = 7;
const RUN: u8 = 8;
const EXIT: u8 = 9;
const SIGNAL: u8 = 10;
const PING: u8 = 11;

const STDOUT: u32 = 1;
const STDERR: u32 = 2;
const WINDOW_BYTES: usize = 2 * 1024 * 1024;
const CHUNK: usize = 64 * 1024;
const MAX_FRAME: usize = 256 * 1024;
const READ_BUF_CAPACITY: usize = 256 * 1024;
const WRITE_BATCH_LIMIT: usize = 256 * 1024;
const MAX_STREAMS: usize = 512;
/// How much login noise may come before the script's first bytes.
const MAX_PREAMBLE: usize = 64 * 1024;
const READY_TIMEOUT: Duration = Duration::from_secs(60);
const PING_EVERY: Duration = Duration::from_secs(20);
const SILENCE: Duration = Duration::from_secs(90);
/// From the first signal to SIGKILL, and from SIGKILL to giving up on the box's answer.
const KILL_GRACE: Duration = Duration::from_secs(5);
/// Blaxel's edge drops a WebSocket after 60 s without traffic.
const WEBSOCKET_PING: Duration = Duration::from_secs(25);

const SIGINT: u32 = 2;
const SIGKILL: u32 = 9;
const SIGTERM: u32 = 15;

#[derive(Debug, Clone)]
pub struct RunSpec {
    /// Empty holds the proxy open without a command.
    pub argv: Vec<String>,
    pub cwd: Option<String>,
    pub base_urls: bool,
    pub timeout: Option<Duration>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Exited(i32),
    TimedOut,
    Interrupted,
}

/// The command that reads the script from stdin and becomes it, so nothing is left on the box.
pub fn stdin_loader() -> String {
    let loader = format!(
        "import os,sys\nb=b''\nwhile len(b)<{0}:\n d=os.read(0,{0}-len(b))\n if not d:sys.exit(1)\n b+=d\nexec(compile(b,'ferryx-tunnel','exec'))",
        BOX_SCRIPT.len()
    );
    format!(
        "exec python3 -c {}",
        ferryx_foundation::util::quote_posix(&loader)
    )
}

struct Frame {
    kind: u8,
    stream: u32,
    payload: Vec<u8>,
}

#[derive(Clone)]
struct Link(mpsc::Sender<Vec<u8>>);

impl Link {
    async fn send(&self, kind: u8, stream: u32, payload: &[u8]) -> Result<(), String> {
        let mut frame = Vec::with_capacity(9 + payload.len());
        frame.push(kind);
        frame.extend_from_slice(&stream.to_be_bytes());
        frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        frame.extend_from_slice(payload);
        self.0
            .send(frame)
            .await
            .map_err(|_| "the tunnel to the box closed".to_string())
    }
}

/// This side's view of one stream.
struct Peer {
    inbox: mpsc::UnboundedSender<Vec<u8>>,
    /// Bytes received and not yet consumed. The peer may not exceed its window.
    unread: Arc<AtomicUsize>,
    /// Bytes the box still accepts from us.
    credit: Arc<Semaphore>,
    closed: CancellationToken,
}

type Peers = Arc<Mutex<HashMap<u32, Peer>>>;

fn lock(peers: &Peers) -> std::sync::MutexGuard<'_, HashMap<u32, Peer>> {
    peers
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The receiving end handed to a stream's task.
struct Inbox {
    stream: u32,
    data: mpsc::UnboundedReceiver<Vec<u8>>,
    unread: Arc<AtomicUsize>,
    credit: Arc<Semaphore>,
    closed: CancellationToken,
    link: Link,
}

impl Inbox {
    fn register(peers: &Peers, stream: u32, link: &Link) -> Self {
        let (inbox, data) = mpsc::unbounded_channel();
        let unread = Arc::new(AtomicUsize::new(0));
        let credit = Arc::new(Semaphore::new(WINDOW_BYTES));
        let closed = CancellationToken::new();
        lock(peers).insert(
            stream,
            Peer {
                inbox,
                unread: unread.clone(),
                credit: credit.clone(),
                closed: closed.clone(),
            },
        );
        Self {
            stream,
            data,
            unread,
            credit,
            closed,
            link: link.clone(),
        }
    }

    /// Copy everything the box sends into `sink`, giving credit back as it is written.
    async fn copy_to<W: AsyncWrite + Unpin>(&mut self, sink: &mut W) -> Result<(), String> {
        let ack_threshold = WINDOW_BYTES / 4;
        let mut unacked: usize = 0;
        while let Some(data) = self.data.recv().await {
            // A closed local reader does not stop the command; its output is dropped.
            let mut written = sink.write_all(&data).await.is_ok();
            self.unread.fetch_sub(data.len(), Ordering::AcqRel);
            unacked += data.len();

            while written && unacked < ack_threshold {
                match self.data.try_recv() {
                    Ok(more) => {
                        written = sink.write_all(&more).await.is_ok();
                        self.unread.fetch_sub(more.len(), Ordering::AcqRel);
                        unacked += more.len();
                    }
                    Err(_) => break,
                }
            }

            if written {
                written = sink.flush().await.is_ok();
            }
            if unacked > 0 {
                let size = (unacked as u32).to_be_bytes();
                unacked = 0;
                self.link.send(WINDOW, self.stream, &size).await?;
            }
            if !written && self.stream > STDERR {
                return Ok(());
            }
        }
        Ok(())
    }
}

/// One connection from the box to a bound host.
async fn serve_stream(
    peers: Peers,
    mut inbox: Inbox,
    proxy: Arc<CredentialProxy>,
    host: String,
    port: u16,
) {
    let (stream, link) = (inbox.stream, inbox.link.clone());
    let (credit, closed) = (inbox.credit.clone(), inbox.closed.clone());
    if link.send(OPENED, stream, &[]).await.is_ok() {
        let (near, far) = tokio::io::duplex(2 * CHUNK);
        let (mut from_proxy, mut to_proxy) = tokio::io::split(near);
        let upload = async {
            let _ = inbox.copy_to(&mut to_proxy).await;
            let _ = to_proxy.shutdown().await;
            std::future::pending::<()>().await
        };
        let serve = async {
            if let Err(error) = proxy.serve(&host, port, far).await {
                tracing::debug!(host, error, "a credential proxy connection ended");
            }
            std::future::pending::<()>().await
        };
        let download = async {
            let mut buffer = vec![0u8; CHUNK];
            while let Ok(size) = from_proxy.read(&mut buffer).await {
                if size == 0 {
                    return;
                }
                let mut rest = &buffer[..size];
                while !rest.is_empty() {
                    // Wait for any credit, then use what there is instead of holding a part back.
                    let Ok(permit) = credit.acquire().await else {
                        return;
                    };
                    permit.forget();
                    let (part, left) = rest.split_at(1 + credit.forget_permits(rest.len() - 1));
                    if link.send(DATA, stream, part).await.is_err() {
                        return;
                    }
                    rest = left;
                }
            }
        };
        tokio::select! {
            _ = closed.cancelled() => {}
            _ = upload => {}
            _ = serve => {}
            _ = download => {}
        }
        let _ = link.send(CLOSE, stream, &[]).await;
    }
    lock(&peers).remove(&stream);
}

async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Frame, String> {
    let gone = |_| "the box closed the tunnel".to_string();
    let mut header = [0u8; 9];
    reader.read_exact(&mut header).await.map_err(gone)?;
    let kind = header[0];
    let stream = u32::from_be_bytes([header[1], header[2], header[3], header[4]]);
    let size = u32::from_be_bytes([header[5], header[6], header[7], header[8]]) as usize;
    if size > MAX_FRAME {
        return Err("the box sent an oversized frame".into());
    }
    let mut payload = vec![0u8; size];
    reader
        .read_exact(&mut payload)
        .await
        .map_err(|_| "the box closed the tunnel")?;
    Ok(Frame {
        kind,
        stream,
        payload,
    })
}

/// Skip a login banner up to the script's first bytes.
async fn await_ready<R: AsyncRead + Unpin>(reader: &mut R) -> Result<(), String> {
    let mut seen = Vec::new();
    while !seen.ends_with(MAGIC) {
        if seen.len() > MAX_PREAMBLE {
            return Err("the box printed too much before the tunnel started".into());
        }
        let byte = reader.read_u8().await;
        seen.push(byte.map_err(|_| "the tunnel closed before it was ready")?);
    }
    match read_frame(reader).await?.kind {
        READY => Ok(()),
        _ => Err("the box did not announce the tunnel".into()),
    }
}

fn run_message(proxy: &CredentialProxy, spec: &RunSpec) -> Vec<u8> {
    let mut env = serde_json::Map::new();
    let mut base_urls = serde_json::Map::new();
    let mut bindings = Vec::new();
    for credential in &proxy.credentials {
        let placeholder = credential.placeholder.as_str();
        env.insert(credential.spec.env.clone(), placeholder.into());
        for (pattern, _) in &credential.spec.rules {
            bindings.push(serde_json::json!([pattern.host, pattern.port]));
        }
        if let (true, Some((name, target))) = (spec.base_urls, &credential.spec.base_url) {
            base_urls.insert(name.clone(), target.as_str().into());
        }
    }
    serde_json::json!({
        "argv": spec.argv,
        "cwd": spec.cwd,
        "env": env,
        "bindings": bindings,
        "baseUrls": base_urls,
        "ca": proxy.ca_pem(),
        "envFile": BOX_ENV_FILE,
    })
    .to_string()
    .into_bytes()
}

/// Run one command over an established channel until it exits, times out or is interrupted.
///
/// `ready` is called once the proxy settings are on the box, only when there is no command.
#[allow(clippy::too_many_arguments)]
pub async fn run<R, W, O, E>(
    reader: R,
    mut writer: W,
    proxy: Arc<CredentialProxy>,
    spec: RunSpec,
    mut stdout: O,
    mut stderr: E,
    ready: impl FnOnce(),
    interrupt: impl std::future::Future<Output = ()>,
) -> Result<Outcome, String>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
    O: AsyncWrite + Unpin + Send + 'static,
    E: AsyncWrite + Unpin + Send + 'static,
{
    let mut reader = BufReader::with_capacity(READ_BUF_CAPACITY, reader);
    tokio::time::timeout(READY_TIMEOUT, await_ready(&mut reader))
        .await
        .map_err(|_| "the box did not start the tunnel in time".to_string())??;

    // Every task ends with this function, whichever way it returns.
    let mut tasks = tokio::task::JoinSet::new();
    let (frames, mut outgoing) = mpsc::channel::<Vec<u8>>(64);
    tasks.spawn(ferryx_foundation::task::boxed(async move {
        let mut batch = Vec::with_capacity(WRITE_BATCH_LIMIT);
        while let Some(frame) = outgoing.recv().await {
            batch.clear();
            batch.extend_from_slice(&frame);
            while batch.len() < WRITE_BATCH_LIMIT {
                match outgoing.try_recv() {
                    Ok(more) => batch.extend_from_slice(&more),
                    Err(_) => break,
                }
            }
            if writer.write_all(&batch).await.is_err() || writer.flush().await.is_err() {
                return;
            }
        }
    }));
    let (incoming, mut received) = mpsc::channel(16);
    tasks.spawn(ferryx_foundation::task::boxed(async move {
        loop {
            let frame = read_frame(&mut reader).await;
            let failed = frame.is_err();
            if incoming.send(frame).await.is_err() || failed {
                return;
            }
        }
    }));
    let link = Link(frames);
    let pinger = link.clone();
    tasks.spawn(ferryx_foundation::task::boxed(async move {
        loop {
            tokio::time::sleep(PING_EVERY).await;
            if pinger.send(PING, 0, &[]).await.is_err() {
                return;
            }
        }
    }));

    let peers = Peers::default();
    let mut out = Inbox::register(&peers, STDOUT, &link);
    let mut err = Inbox::register(&peers, STDERR, &link);
    let output = ferryx_foundation::task::spawn(async move {
        let _ = tokio::join!(out.copy_to(&mut stdout), err.copy_to(&mut stderr));
    });
    let _output_guard = AbortOnDrop(output.abort_handle());
    link.send(RUN, 0, &run_message(&proxy, &spec)).await?;

    let mut ready = Some(ready);
    let mut stopping: Option<Outcome> = None;
    let mut killed = false;
    let deadline = tokio::time::sleep(spec.timeout.unwrap_or(Duration::from_secs(u32::MAX.into())));
    tokio::pin!(deadline, interrupt);
    let mut silence = Box::pin(tokio::time::sleep(SILENCE));
    let mut grace = Box::pin(tokio::time::sleep(Duration::ZERO));
    loop {
        let frame = tokio::select! {
            frame = received.recv() => match frame {
                Some(Ok(frame)) => frame,
                Some(Err(error)) => return stopping.ok_or(error),
                None => return stopping.ok_or("the box closed the tunnel".to_string()),
            },
            () = &mut deadline, if stopping.is_none() => {
                stopping = Some(Outcome::TimedOut);
                grace.as_mut().reset(tokio::time::Instant::now() + KILL_GRACE);
                link.send(SIGNAL, 0, &SIGTERM.to_be_bytes()).await?;
                continue;
            }
            () = &mut interrupt, if stopping.is_none() => {
                stopping = Some(Outcome::Interrupted);
                if spec.argv.is_empty() {
                    return Ok(Outcome::Interrupted);
                }
                grace.as_mut().reset(tokio::time::Instant::now() + KILL_GRACE);
                link.send(SIGNAL, 0, &SIGINT.to_be_bytes()).await?;
                continue;
            }
            () = &mut grace, if stopping.is_some() => {
                if killed {
                    return stopping.ok_or_else(String::new);
                }
                killed = true;
                grace.as_mut().reset(tokio::time::Instant::now() + KILL_GRACE);
                link.send(SIGNAL, 0, &SIGKILL.to_be_bytes()).await?;
                continue;
            }
            () = &mut silence => return Err("the box stopped answering".into()),
        };
        silence
            .as_mut()
            .reset(tokio::time::Instant::now() + SILENCE);
        match frame.kind {
            OPEN => {
                #[derive(serde::Deserialize)]
                struct Open {
                    host: String,
                    port: u16,
                }
                let open: Open = serde_json::from_slice(&frame.payload)
                    .map_err(|_| "the box sent an invalid open request")?;
                let full = lock(&peers).len() >= MAX_STREAMS;
                if full || !proxy.binds(&open.host, open.port) {
                    let link = link.clone();
                    tasks.spawn(ferryx_foundation::task::boxed(async move {
                        let detail = if full {
                            "too many open connections".to_string()
                        } else {
                            format!("{}:{} is not bound to a credential", open.host, open.port)
                        };
                        let _ = link.send(REFUSED, frame.stream, detail.as_bytes()).await;
                    }));
                    continue;
                }
                if lock(&peers).contains_key(&frame.stream) {
                    return Err("the box reused a stream".into());
                }
                let inbox = Inbox::register(&peers, frame.stream, &link);
                let host = open.host.to_ascii_lowercase();
                tasks.spawn(ferryx_foundation::task::boxed(serve_stream(
                    peers.clone(),
                    inbox,
                    proxy.clone(),
                    host,
                    open.port,
                )));
            }
            DATA => {
                // Data for a stream that just ended is dropped.
                if let Some(peer) = lock(&peers).get(&frame.stream) {
                    let unread = peer.unread.fetch_add(frame.payload.len(), Ordering::AcqRel);
                    if unread + frame.payload.len() > WINDOW_BYTES {
                        return Err("the box sent more than its window".into());
                    }
                    let _ = peer.inbox.send(frame.payload);
                }
            }
            WINDOW => {
                let size: [u8; 4] = frame
                    .payload
                    .try_into()
                    .map_err(|_| "the box sent an invalid window")?;
                let size = u32::from_be_bytes(size) as usize;
                if let Some(peer) = lock(&peers).get(&frame.stream) {
                    if peer.credit.available_permits() + size > WINDOW_BYTES {
                        return Err("the box returned more credit than it was given".into());
                    }
                    peer.credit.add_permits(size);
                }
            }
            CLOSE => {
                if let Some(peer) = lock(&peers).get(&frame.stream) {
                    peer.closed.cancel();
                }
            }
            OPENED => {
                if let Some(ready) = ready.take() {
                    ready();
                }
            }
            EXIT => {
                {
                    let mut peers = lock(&peers);
                    peers.remove(&STDOUT);
                    peers.remove(&STDERR);
                }
                let _ = output.await;
                let (code, detail) = frame
                    .payload
                    .split_first_chunk::<4>()
                    .ok_or("the box sent an invalid exit")?;
                if !detail.is_empty() {
                    eprintln!("{}", String::from_utf8_lossy(detail));
                }
                return Ok(stopping.unwrap_or(Outcome::Exited(u32::from_be_bytes(*code) as i32)));
            }
            _ => {}
        }
    }
}

struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Present a WebSocket of binary messages as one byte stream, kept alive with pings.
pub fn websocket_stream<S>(socket: tokio_tungstenite::WebSocketStream<S>) -> tokio::io::DuplexStream
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (near, far) = tokio::io::duplex(4 * CHUNK);
    let (mut from_tunnel, mut to_tunnel) = tokio::io::split(far);
    let (mut sink, mut source) = socket.split();
    ferryx_foundation::task::spawn(async move {
        let send = async {
            let mut buffer = vec![0u8; CHUNK];
            let mut ping = tokio::time::interval(WEBSOCKET_PING);
            loop {
                let message = tokio::select! {
                    size = from_tunnel.read(&mut buffer) => match size {
                        Ok(size) if size > 0 => Message::Binary(buffer[..size].to_vec().into()),
                        _ => break,
                    },
                    _ = ping.tick() => Message::Ping(Vec::new().into()),
                };
                if sink.send(message).await.is_err() {
                    return;
                }
            }
            let _ = sink.close().await;
        };
        let receive = async {
            while let Some(Ok(message)) = source.next().await {
                match message {
                    Message::Binary(data) => {
                        if to_tunnel.write_all(&data).await.is_err() {
                            return;
                        }
                    }
                    Message::Close(_) => return,
                    _ => {}
                }
            }
        };
        tokio::select! {
            () = send => {}
            () = receive => {}
        }
    });
    near
}

#[cfg(all(test, unix))]
mod tests;
