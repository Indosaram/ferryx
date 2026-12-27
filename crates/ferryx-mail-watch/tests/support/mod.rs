//! Fake mail servers behind a fake network, a fake relay and the engine under test.
// Each test target uses only part of this.
#![allow(dead_code)]

use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use ferryx_mail_seal::{public_key, seal, Credentials, PinnedKey, Protocol};
use ferryx_mail_watch::engine::{Clock, Engine, Reject, Settings, Upload};
use ferryx_mail_watch::keys::{Key, KeyRing, KeyWrapper, LocalKeyWrapper};
use ferryx_mail_watch::net::{BoxStream, Net};
use ferryx_mail_watch::relay::{Checkin, Deletion, Relay, RelayError, SignalOutcome, SyncAnswer};
use ferryx_mail_watch::store::Store;
use futures_util::future::BoxFuture;
use futures_util::FutureExt as _;
use parking_lot::Mutex;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use zeroize::Zeroizing;

pub const USERNAME: &str = "fixture-user@example.com";
pub const PASSWORD: &str = "fixture-password-value";
/// Far longer than any wait in the watcher; paused time skips it.
const PATIENCE: Duration = Duration::from_secs(7 * 24 * 3600);
/// The largest body the relay's watcher routes accept.
const RELAY_BODY_LIMIT: usize = 64 * 1024;

pub fn imap(host: &str) -> Credentials {
    credentials(Protocol::Imap, host, 993)
}

pub fn pop3(host: &str) -> Credentials {
    credentials(Protocol::Pop3, host, 995)
}

fn credentials(protocol: Protocol, host: &str, port: u16) -> Credentials {
    Credentials {
        protocol,
        host: host.into(),
        port,
        username: USERNAME.into(),
        password: PASSWORD.into(),
    }
}

#[derive(Clone, Copy)]
struct Content {
    validity: u32,
    next: u32,
    messages: u32,
}

struct State {
    password: String,
    idle: bool,
    refuse: bool,
    in_use: bool,
    /// How many of the next passwords are answered with no verdict: BYE, then a disconnect.
    cut_logins: usize,
    logins: usize,
    connections: usize,
    commands: Vec<String>,
}

pub struct Server {
    state: Mutex<State>,
    mailbox: watch::Sender<Content>,
    drop: watch::Sender<u64>,
    connected: mpsc::UnboundedSender<Instant>,
    checked: mpsc::UnboundedSender<Instant>,
    idling: mpsc::UnboundedSender<Instant>,
}

pub struct ServerHandle {
    server: Arc<Server>,
    connected: tokio::sync::Mutex<mpsc::UnboundedReceiver<Instant>>,
    checked: tokio::sync::Mutex<mpsc::UnboundedReceiver<Instant>>,
    idling: tokio::sync::Mutex<mpsc::UnboundedReceiver<Instant>>,
}

impl Server {
    /// Counts the password just received; true when it gets no answer.
    fn cut_login(&self) -> bool {
        let mut state = self.state.lock();
        state.logins += 1;
        let cut = state.cut_logins > 0;
        state.cut_logins = state.cut_logins.saturating_sub(1);
        cut
    }
}

async fn next<T>(receiver: &mut mpsc::UnboundedReceiver<T>) -> T {
    tokio::time::timeout(PATIENCE, receiver.recv())
        .await
        .expect("the expected event never happened")
        .expect("the sender is gone")
}

/// The oldest event not read yet.
async fn unread(receiver: &tokio::sync::Mutex<mpsc::UnboundedReceiver<Instant>>) -> Instant {
    next(&mut *receiver.lock().await).await
}

impl ServerHandle {
    fn new() -> Self {
        let (connected_tx, connected) = mpsc::unbounded_channel();
        let (checked_tx, checked) = mpsc::unbounded_channel();
        let (idling_tx, idling) = mpsc::unbounded_channel();
        let server = Arc::new(Server {
            state: Mutex::new(State {
                password: PASSWORD.into(),
                idle: true,
                refuse: false,
                in_use: false,
                cut_logins: 0,
                logins: 0,
                connections: 0,
                commands: Vec::new(),
            }),
            mailbox: watch::Sender::new(Content {
                validity: 1,
                next: 10,
                messages: 1,
            }),
            drop: watch::Sender::new(0),
            connected: connected_tx,
            checked: checked_tx,
            idling: idling_tx,
        });
        Self {
            server,
            connected: connected.into(),
            checked: checked.into(),
            idling: idling.into(),
        }
    }

    pub fn deliver(&self) {
        self.server.mailbox.send_modify(|m| {
            m.next += 1;
            m.messages += 1;
        });
    }

    pub fn renumber(&self) {
        self.server.mailbox.send_modify(|m| m.validity += 1);
    }

    pub fn set_idle(&self, idle: bool) {
        self.server.state.lock().idle = idle;
    }

    pub fn set_password(&self, password: &str) {
        self.server.state.lock().password = password.into();
    }

    pub fn refuse(&self, refuse: bool) {
        self.server.state.lock().refuse = refuse;
    }

    pub fn set_in_use(&self, in_use: bool) {
        self.server.state.lock().in_use = in_use;
    }

    pub fn cut_logins(&self, count: usize) {
        self.server.state.lock().cut_logins = count;
    }

    pub fn drop_connections(&self) {
        self.server.drop.send_modify(|n| *n += 1);
    }

    pub fn logins(&self) -> usize {
        self.server.state.lock().logins
    }

    pub fn connections(&self) -> usize {
        self.server.state.lock().connections
    }

    pub fn commands(&self) -> Vec<String> {
        self.server.state.lock().commands.clone()
    }

    pub async fn connected(&self) -> Instant {
        unread(&self.connected).await
    }

    /// Forgets the connections already made.
    pub async fn forget_connections(&self) {
        let mut connected = self.connected.lock().await;
        while connected.try_recv().is_ok() {}
    }

    /// When the next successful look at the mailbox happened.
    pub async fn checked(&self) -> Instant {
        unread(&self.checked).await
    }

    pub async fn wait_idle(&self) {
        unread(&self.idling).await;
    }
}

async fn serve(server: Arc<Server>, port: u16, stream: tokio::io::DuplexStream) {
    let mut dropped = server.drop.subscribe();
    let session = async {
        if port == 993 || port == 143 {
            serve_imap(&server, stream).await
        } else {
            serve_pop3(&server, stream).await
        }
    };
    tokio::select! {
        _ = session => {}
        _ = dropped.changed() => {}
    }
}

type Reader = BufReader<tokio::io::DuplexStream>;

async fn read_line(reader: &mut Reader) -> io::Result<String> {
    let mut line = String::new();
    if reader.read_line(&mut line).await? == 0 {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(line.trim_end().to_string())
}

async fn write(reader: &mut Reader, text: &str) -> io::Result<()> {
    reader.get_mut().write_all(text.as_bytes()).await
}

async fn literal(reader: &mut Reader, announced: &str) -> io::Result<String> {
    let length: usize = announced
        .rsplit('{')
        .next()
        .and_then(|n| n.trim_end_matches('}').parse().ok())
        .ok_or(io::ErrorKind::InvalidData)?;
    write(reader, "+ go\r\n").await?;
    let mut bytes = vec![0; length];
    reader.read_exact(&mut bytes).await?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

async fn serve_imap(server: &Server, stream: tokio::io::DuplexStream) -> io::Result<()> {
    let mut reader = BufReader::new(stream);
    if server.state.lock().refuse {
        return write(&mut reader, "* BYE too many connections\r\n").await;
    }
    write(&mut reader, "* OK ready\r\n").await?;
    let mut mailbox = server.mailbox.subscribe();
    loop {
        let line = read_line(&mut reader).await?;
        let mut words = line.split(' ');
        let tag = words.next().unwrap_or_default().to_string();
        let command = words.next().unwrap_or_default().to_string();
        server.state.lock().commands.push(command.clone());
        match command.as_str() {
            "LOGIN" => {
                literal(&mut reader, &line).await?;
                let rest = read_line(&mut reader).await?;
                let password = literal(&mut reader, &rest).await?;
                read_line(&mut reader).await?;
                if server.cut_login() {
                    return write(&mut reader, "* BYE closing\r\n").await;
                }
                let accepted = server.state.lock().password == password;
                if !accepted {
                    write(
                        &mut reader,
                        &format!("{tag} NO [AUTHENTICATIONFAILED] no\r\n"),
                    )
                    .await?;
                    continue;
                }
            }
            "CAPABILITY" => {
                let idle = if server.state.lock().idle {
                    " IDLE"
                } else {
                    ""
                };
                write(&mut reader, &format!("* CAPABILITY IMAP4rev1{idle}\r\n")).await?;
            }
            "EXAMINE" => {
                let now = *mailbox.borrow_and_update();
                write(
                    &mut reader,
                    &format!(
                        "* {} EXISTS\r\n* OK [UIDVALIDITY {}] ok\r\n* OK [UIDNEXT {}] ok\r\n",
                        now.messages, now.validity, now.next
                    ),
                )
                .await?;
                let _ = server.checked.send(Instant::now());
            }
            "IDLE" => {
                write(&mut reader, "+ idling\r\n").await?;
                let _ = server.idling.send(Instant::now());
                loop {
                    tokio::select! {
                        data = async { reader.fill_buf().await.map(|_| ()) } => { data?; break; }
                        changed = mailbox.changed() => {
                            changed.map_err(|_| io::ErrorKind::BrokenPipe)?;
                            let messages = mailbox.borrow_and_update().messages;
                            write(&mut reader, &format!("* {messages} EXISTS\r\n")).await?;
                        }
                    }
                }
                read_line(&mut reader).await?;
            }
            _ => {}
        }
        write(&mut reader, &format!("{tag} OK done\r\n")).await?;
    }
}

async fn serve_pop3(server: &Server, stream: tokio::io::DuplexStream) -> io::Result<()> {
    let mut reader = BufReader::new(stream);
    if server.state.lock().refuse {
        return Ok(());
    }
    write(&mut reader, "+OK ready\r\n").await?;
    loop {
        let line = read_line(&mut reader).await?;
        let (command, argument) = line.split_once(' ').unwrap_or((&line, ""));
        server.state.lock().commands.push(command.to_string());
        if command == "PASS" && server.cut_login() {
            return Ok(());
        }
        let reply = match command {
            "PASS" => {
                let state = server.state.lock();
                if state.in_use {
                    "-ERR [IN-USE] maildrop locked\r\n".to_string()
                } else if state.password == argument {
                    "+OK\r\n".to_string()
                } else {
                    "-ERR [AUTH] no\r\n".to_string()
                }
            }
            "UIDL" => {
                let now = *server.mailbox.borrow();
                let mut reply = "+OK\r\n".to_string();
                for n in 1..=now.messages {
                    reply.push_str(&format!("{n} uid-{}-{n}\r\n", now.validity));
                }
                reply.push_str(".\r\n");
                let _ = server.checked.send(Instant::now());
                reply
            }
            _ => "+OK\r\n".to_string(),
        };
        write(&mut reader, &reply).await?;
    }
}

pub struct FakeNet {
    server: Arc<Server>,
    addresses: Mutex<HashMap<String, Vec<IpAddr>>>,
    aliases: Mutex<HashMap<String, String>>,
    exchanges: Mutex<HashMap<String, String>>,
    connected: Mutex<Vec<SocketAddr>>,
}

impl FakeNet {
    pub fn answer(&self, host: &str, addresses: &[&str]) {
        let parsed = addresses.iter().map(|a| a.parse().unwrap()).collect();
        self.addresses.lock().insert(host.into(), parsed);
    }

    pub fn alias(&self, host: &str, target: &str) {
        self.aliases.lock().insert(host.into(), target.into());
    }

    pub fn mail_exchange(&self, domain: &str, exchange: &str) {
        self.exchanges.lock().insert(domain.into(), exchange.into());
    }

    pub fn connected_addresses(&self) -> Vec<SocketAddr> {
        self.connected.lock().clone()
    }
}

impl Net for FakeNet {
    fn resolve<'a>(&'a self, host: &'a str) -> BoxFuture<'a, io::Result<Vec<IpAddr>>> {
        let found = self
            .addresses
            .lock()
            .get(host)
            .cloned()
            .unwrap_or_else(|| vec!["93.184.216.34".parse().unwrap()]);
        async move { Ok(found) }.boxed()
    }

    fn cnames<'a>(&'a self, host: &'a str) -> BoxFuture<'a, io::Result<Vec<String>>> {
        let found = self.aliases.lock().get(host).cloned();
        async move { Ok(found.into_iter().collect()) }.boxed()
    }

    fn mx<'a>(&'a self, domain: &'a str) -> BoxFuture<'a, io::Result<Vec<String>>> {
        let found = self.exchanges.lock().get(domain).cloned();
        async move { Ok(found.into_iter().collect()) }.boxed()
    }

    fn connect(&self, address: SocketAddr) -> BoxFuture<'_, io::Result<BoxStream>> {
        self.connected.lock().push(address);
        self.server.state.lock().connections += 1;
        let _ = self.server.connected.send(Instant::now());
        let (client, server_side) = tokio::io::duplex(64 * 1024);
        tokio::spawn(serve(self.server.clone(), address.port(), server_side));
        async move { Ok(Box::new(client) as BoxStream) }.boxed()
    }

    fn tls<'a>(
        &'a self,
        stream: BoxStream,
        _host: &'a str,
    ) -> BoxFuture<'a, io::Result<BoxStream>> {
        async move { Ok(stream) }.boxed()
    }
}

struct RelayState {
    answer: SignalOutcome,
    deletions: Vec<Deletion>,
    checkins: VecDeque<Vec<Checkin>>,
    lose_acks: bool,
}

pub struct FakeRelay {
    state: Mutex<RelayState>,
    signals: mpsc::UnboundedSender<String>,
    reports: mpsc::UnboundedSender<(String, String)>,
}

impl FakeRelay {
    pub fn answer_signals(&self, outcome: SignalOutcome) {
        self.state.lock().answer = outcome;
    }

    pub fn delete(&self, deletion: Deletion) {
        self.state.lock().deletions.push(deletion);
    }

    pub fn pending(&self) -> usize {
        self.state.lock().deletions.len()
    }

    pub fn lose_acks(&self, lose: bool) {
        self.state.lock().lose_acks = lose;
    }

    /// Answered once, by the next heartbeat.
    pub fn set_checkins(&self, checkins: Vec<Checkin>) {
        self.state.lock().checkins.push_back(checkins);
    }
}

impl Relay for FakeRelay {
    fn sync<'a>(&'a self, acked: &'a [String]) -> BoxFuture<'a, Result<SyncAnswer, RelayError>> {
        let body = serde_json::json!({ "ackedDeletions": acked }).to_string();
        if body.len() > RELAY_BODY_LIMIT {
            return async { Err(RelayError) }.boxed();
        }
        let mut state = self.state.lock();
        if !state.lose_acks {
            state.deletions.retain(|d| !acked.contains(&d.deletion_id));
        }
        let answer = SyncAnswer {
            deletions: state.deletions.clone(),
            checkins: state.checkins.pop_front().unwrap_or_default(),
        };
        async move { Ok(answer) }.boxed()
    }

    fn signal<'a>(&'a self, mailbox_handle: &'a str) -> BoxFuture<'a, SignalOutcome> {
        let _ = self.signals.send(mailbox_handle.to_string());
        let answer = self.state.lock().answer;
        async move { answer }.boxed()
    }

    fn report<'a>(
        &'a self,
        mailbox_handle: &'a str,
        state: &'a str,
    ) -> BoxFuture<'a, Result<(), RelayError>> {
        let _ = self
            .reports
            .send((mailbox_handle.to_string(), state.to_string()));
        async move { Ok(()) }.boxed()
    }
}

/// Tells that the held call started, and waits to be released.
type Hold = (mpsc::UnboundedSender<()>, std::sync::mpsc::Receiver<()>);

/// The managed key service, which a test can make fail or hang.
pub struct FakeKeyService {
    key: LocalKeyWrapper,
    failing: AtomicBool,
    held: Mutex<Option<Hold>>,
}

impl FakeKeyService {
    pub fn fail(&self, failing: bool) {
        self.failing.store(failing, Ordering::SeqCst);
    }

    /// Holds the next wrap: the receiver tells that it started, the sender lets it finish.
    pub fn hold(&self) -> (mpsc::UnboundedReceiver<()>, std::sync::mpsc::Sender<()>) {
        let (started_tx, started) = mpsc::unbounded_channel();
        let (release, released) = std::sync::mpsc::channel();
        *self.held.lock() = Some((started_tx, released));
        (started, release)
    }
}

impl KeyWrapper for FakeKeyService {
    fn wrap(&self, data_key: &[u8; 32]) -> io::Result<Vec<u8>> {
        let held = self.held.lock().take();
        if let Some((started, released)) = held {
            let _ = started.send(());
            // Bounded, so that a deadlock fails the test instead of hanging it.
            released
                .recv_timeout(Duration::from_secs(30))
                .map_err(io::Error::other)?;
        }
        if self.failing.load(Ordering::SeqCst) {
            return Err(io::Error::other("the key service is down"));
        }
        self.key.wrap(data_key)
    }

    fn unwrap(&self, wrapped: &[u8]) -> io::Result<Key> {
        self.key.unwrap(wrapped)
    }
}

pub struct Harness {
    dir: tempfile::TempDir,
    pub server: ServerHandle,
    pub net: Arc<FakeNet>,
    pub relay: Arc<FakeRelay>,
    pub key_service: Arc<FakeKeyService>,
    pub engine: Arc<Engine>,
    clock: Clock,
    signals: mpsc::UnboundedReceiver<String>,
    reports: mpsc::UnboundedReceiver<(String, String)>,
    running: tokio::task::JoinHandle<()>,
    max_mailboxes: u64,
}

const PRIVATE_KEYS: [(&str, [u8; 32]); 2] = [("k1", [3; 32]), ("k2", [4; 32])];

fn engine(
    dir: &Path,
    net: Arc<FakeNet>,
    relay: Arc<FakeRelay>,
    key_service: Arc<FakeKeyService>,
    clock: Clock,
    max_mailboxes: u64,
) -> Arc<Engine> {
    let mut keys = KeyRing::default();
    for (id, key) in PRIVATE_KEYS {
        keys.insert(id, key);
    }
    let data = dir.join("data");
    std::fs::create_dir_all(&data).unwrap();
    Engine::new(
        Arc::new(Store::open(&data).unwrap()),
        net,
        relay,
        keys,
        key_service,
        clock,
        Settings {
            max_mailboxes,
            disable_file: Some(dir.join("disabled")),
        },
    )
}

impl Harness {
    pub async fn new() -> Self {
        Self::with_capacity(100).await
    }

    pub async fn with_capacity(max_mailboxes: u64) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let server = ServerHandle::new();
        let net = Arc::new(FakeNet {
            server: server.server.clone(),
            addresses: Mutex::default(),
            aliases: Mutex::default(),
            exchanges: Mutex::default(),
            connected: Mutex::default(),
        });
        let (signals_tx, signals) = mpsc::unbounded_channel();
        let (reports_tx, reports) = mpsc::unbounded_channel();
        let relay = Arc::new(FakeRelay {
            state: Mutex::new(RelayState {
                answer: SignalOutcome::Accepted,
                deletions: Vec::new(),
                checkins: VecDeque::new(),
                lose_acks: false,
            }),
            signals: signals_tx,
            reports: reports_tx,
        });
        let key_service = Arc::new(FakeKeyService {
            key: LocalKeyWrapper(Zeroizing::new([9; 32])),
            failing: AtomicBool::new(false),
            held: Mutex::default(),
        });
        let start = Instant::now();
        let clock: Clock = Arc::new(move || 1_000_000 + start.elapsed().as_secs());
        let engine = engine(
            dir.path(),
            net.clone(),
            relay.clone(),
            key_service.clone(),
            clock.clone(),
            max_mailboxes,
        );
        engine.start().await.unwrap();
        let running = tokio::spawn(engine.clone().run());
        Self {
            dir,
            server,
            net,
            relay,
            key_service,
            engine,
            clock,
            signals,
            reports,
            running,
            max_mailboxes,
        }
    }

    pub async fn restart(&mut self) {
        self.halt();
        self.engine = engine(
            self.dir.path(),
            self.net.clone(),
            self.relay.clone(),
            self.key_service.clone(),
            self.clock.clone(),
            self.max_mailboxes,
        );
        self.engine.start().await.unwrap();
        self.running = tokio::spawn(self.engine.clone().run());
    }

    /// Stops the watcher without restarting it.
    pub fn halt(&self) {
        self.running.abort();
        self.engine.stop();
    }

    pub fn data_dir(&self) -> PathBuf {
        self.dir.path().join("data")
    }

    pub fn has_record(&self, handle: &str) -> bool {
        Store::open(&self.data_dir())
            .unwrap()
            .load(handle)
            .unwrap()
            .is_some()
    }

    pub fn switch(&self, on: bool) {
        let file = self.dir.path().join("disabled");
        if on {
            std::fs::remove_file(file).unwrap();
        } else {
            std::fs::write(file, b"").unwrap();
        }
    }

    pub fn upload(
        &self,
        handle: &str,
        credentials: Credentials,
        version: u64,
        key_id: &str,
    ) -> Upload {
        self.upload_from(
            "device-1",
            "198.51.100.7",
            handle,
            credentials,
            version,
            key_id,
        )
    }

    /// An upload of a given phone and client address.
    pub fn upload_from(
        &self,
        device_id: &str,
        client_ip: &str,
        handle: &str,
        credentials: Credentials,
        version: u64,
        key_id: &str,
    ) -> Upload {
        let private = PRIVATE_KEYS
            .iter()
            .find(|(id, _)| *id == key_id)
            .map_or([8; 32], |(_, key)| *key);
        let key = PinnedKey {
            key_id: key_id.into(),
            public_key: public_key(&private),
        };
        Upload {
            device_id: device_id.into(),
            mailbox_handle: handle.into(),
            client_ip: client_ip.into(),
            envelope: seal(&key, device_id, handle, version, &credentials).unwrap(),
        }
    }

    pub async fn register(
        &self,
        handle: &str,
        credentials: Credentials,
        version: u64,
    ) -> Result<(), Reject> {
        self.engine
            .register(self.upload(handle, credentials, version, "k1"))
            .await
    }

    pub async fn signal(&mut self) -> String {
        next(&mut self.signals).await
    }

    /// The next signal, or `None` after `wait` without one.
    pub async fn signal_within(&mut self, wait: Duration) -> Option<String> {
        tokio::time::timeout(wait, self.signals.recv())
            .await
            .ok()
            .flatten()
    }

    pub async fn quiet(&mut self, wait: Duration) -> bool {
        tokio::time::timeout(wait, self.signals.recv())
            .await
            .is_err()
    }

    pub async fn report(&mut self) -> (String, String) {
        next(&mut self.reports).await
    }

    /// The mailbox of the next report of `state`.
    pub async fn report_until(&mut self, state: &str) -> String {
        loop {
            let (handle, reported) = self.report().await;
            if reported == state {
                return handle;
            }
        }
    }
}
