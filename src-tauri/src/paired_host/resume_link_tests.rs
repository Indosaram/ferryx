use super::*;
use crate::paired_host::home_route;
use crate::paired_host::relay_mux::{
    self, DirectPromotionAction, MuxKey, MuxLane, OpenChannelOutcome,
};
use crate::remote::attach_crypto::AttachInitiator;
use crate::remote::attach_identity::AttachIdentity;
use crate::remote::protocol::HomeRelay;
use crate::remote::relay_mux::{RelayMuxStream, ResumeDenial, ResumeHost};
use crate::remote::resume_pipe::{EndReason, ResumeOwner, ResumeRegistry};
use crate::remote::session_transport::{
    establish_session, serve_gateway, serve_secure_gateway, SessionTransport,
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream, ReadHalf, WriteHalf};
use tokio::sync::watch;
use tokio::task::AbortHandle;

/// One-way delay of a session over the relay and over any other route.
const RELAY_DELAY: Duration = Duration::from_millis(30);
const OTHER_DELAY: Duration = Duration::from_millis(150);

fn random_attach_identity() -> AttachIdentity {
    let secret = x25519_dalek::StaticSecret::random_from_rng(rand::rngs::OsRng);
    AttachIdentity {
        public_key: STANDARD.encode(x25519_dalek::PublicKey::from(&secret).as_bytes()),
        private_key: STANDARD.encode(secret.to_bytes()),
    }
}

/// The network under one session; `gate` closed holds every byte without closing anything.
struct Wire {
    gate: watch::Sender<bool>,
    pumps: [AbortHandle; 2],
}

async fn pump(
    mut from: ReadHalf<DuplexStream>,
    mut to: WriteHalf<DuplexStream>,
    delay: Duration,
    mut gate: watch::Receiver<bool>,
) {
    let mut buf = vec![0u8; 16 * 1024];
    while let Ok(n @ 1..) = from.read(&mut buf).await {
        tokio::time::sleep(delay).await;
        if gate.wait_for(|open| *open).await.is_err() || to.write_all(&buf[..n]).await.is_err() {
            break;
        }
    }
}

/// A host and the routes to it.
struct FakeHost {
    machine: AttachIdentity,
    resume: Mutex<Arc<ResumeHost>>,
    /// Serves FXMUX1 only, as a daemon without FXMUX2 does.
    old: AtomicBool,
    first_path: Mutex<AttachPath>,
    relay_down: AtomicBool,
    other_down: AtomicBool,
    offline: AtomicBool,
    hang_next: AtomicBool,
    wires: Mutex<Vec<Wire>>,
    /// Everything the gateway was sent.
    received: Arc<Mutex<Vec<u8>>>,
    established: AtomicUsize,
    dials: Mutex<Vec<(Routes, Instant)>>,
    refusals: Mutex<Vec<ResumeReply>>,
}

fn resume_host() -> Arc<ResumeHost> {
    Arc::new(ResumeHost {
        streams: ResumeRegistry::default(),
        enabled: true,
    })
}

impl FakeHost {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            machine: random_attach_identity(),
            resume: Mutex::new(resume_host()),
            old: AtomicBool::new(false),
            first_path: Mutex::new(AttachPath::Relay),
            relay_down: AtomicBool::new(false),
            other_down: AtomicBool::new(false),
            offline: AtomicBool::new(false),
            hang_next: AtomicBool::new(false),
            wires: Mutex::new(Vec::new()),
            received: Arc::default(),
            established: AtomicUsize::new(0),
            dials: Mutex::new(Vec::new()),
            refusals: Mutex::new(Vec::new()),
        })
    }

    fn set_down(&self, down: bool) {
        self.relay_down.store(down, Ordering::SeqCst);
        self.other_down.store(down, Ordering::SeqCst);
    }

    /// Drops every connection there is.
    fn cut(&self) {
        for wire in self.wires.lock().unwrap().drain(..) {
            for pump in wire.pumps {
                pump.abort();
            }
        }
    }

    fn hold(&self, open: bool) {
        for wire in self.wires.lock().unwrap().iter() {
            wire.gate.send_replace(open);
        }
    }

    fn relay_dials(&self) -> Vec<Instant> {
        self.dials
            .lock()
            .unwrap()
            .iter()
            .filter(|(routes, _)| *routes == Routes::Relay)
            .map(|(_, at)| *at)
            .collect()
    }

    fn dial_count(&self) -> usize {
        self.dials.lock().unwrap().len()
    }

    async fn session(
        &self,
        routes: Routes,
    ) -> Result<(SecureStream<DuplexStream>, DialedVia), ClientError> {
        let relay_up = !self.relay_down.load(Ordering::SeqCst);
        let other_up = !self.other_down.load(Ordering::SeqCst);
        let path = match routes {
            Routes::All if relay_up => *self.first_path.lock().unwrap(),
            Routes::Relay if relay_up => AttachPath::Relay,
            Routes::All | Routes::NonRelay if other_up => AttachPath::Lan,
            _ => return Err(ClientError::local("HOST_UNAVAILABLE")),
        };
        let delay = if path == AttachPath::Relay {
            RELAY_DELAY
        } else {
            OTHER_DELAY
        };
        let (client, near) = tokio::io::duplex(256 * 1024);
        let (far, server) = tokio::io::duplex(256 * 1024);
        let (from_client, to_client) = tokio::io::split(near);
        let (from_server, to_server) = tokio::io::split(far);
        let (gate, open) = watch::channel(true);
        let pumps = [
            tokio::spawn(pump(from_client, to_server, delay, open.clone())).abort_handle(),
            tokio::spawn(pump(from_server, to_client, delay, open)).abort_handle(),
        ];
        self.wires.lock().unwrap().push(Wire { gate, pumps });

        let machine = self.machine.clone();
        let resume = Arc::clone(&self.resume.lock().unwrap());
        let old = self.old.load(Ordering::SeqCst);
        let received = Arc::clone(&self.received);
        tokio::spawn(async move {
            let attached =
                establish_session(server, true, Some(&machine), "m1", "s1", "1", |_| true).await;
            let Ok(SessionTransport::Attached { secure, .. }) = attached else {
                return;
            };
            let gateway = move || {
                let (gateway, mut far) = tokio::io::duplex(64 * 1024);
                let received = Arc::clone(&received);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 16 * 1024];
                    while let Ok(n @ 1..) = far.read(&mut buf).await {
                        received.lock().unwrap().extend_from_slice(&buf[..n]);
                        if far.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                    }
                });
                async move { Ok::<_, std::io::Error>(gateway) }
            };
            let served = if old {
                serve_secure_gateway(secure, gateway).await
            } else {
                let owner = ResumeOwner {
                    device_key: [1; 32],
                    enrollment_epoch: "1".to_owned(),
                };
                serve_gateway(secure, Some((resume, owner)), gateway).await
            };
            if let Err(error) = served {
                tracing::debug!(%error, "test session ended");
            }
        });
        let secret = x25519_dalek::StaticSecret::random_from_rng(rand::rngs::OsRng);
        let initiator = AttachInitiator::new(
            &secret.to_bytes(),
            &self.machine.public_key,
            "m1",
            "s1",
            "1",
        )
        .expect("initiator");
        let (secure, _) = initiator
            .connect(client)
            .await
            .map_err(|_| ClientError::local("HOST_UNAVAILABLE"))?;
        Ok((secure, path.into()))
    }
}

impl Redial for FakeHost {
    type Stream = DuplexStream;

    async fn establish(
        &self,
        _deadline: Instant,
    ) -> Result<(SecureStream<DuplexStream>, DialedVia), ClientError> {
        self.established.fetch_add(1, Ordering::SeqCst);
        self.session(Routes::All).await
    }

    async fn dial(
        &self,
        routes: Routes,
        _deadline: Instant,
    ) -> Result<(SecureStream<DuplexStream>, DialedVia), ClientError> {
        self.dials.lock().unwrap().push((routes, Instant::now()));
        if self.hang_next.swap(false, Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        self.session(routes).await
    }

    fn machine_offline(&self) -> bool {
        self.offline.load(Ordering::SeqCst)
    }

    fn direct_lost(&self) {}

    fn attached(&self, _path: AttachPath) {}

    fn refused(&self, reply: ResumeReply) {
        self.refusals.lock().unwrap().push(reply);
    }
}

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(20)
}

async fn mux_over(host: &Arc<FakeHost>) -> Arc<RelayMuxClient> {
    let (secure, via) = host.establish(deadline()).await.expect("session");
    open(
        secure,
        via,
        Arc::clone(host),
        "resume-link-test".to_owned(),
    )
    .await
    .expect("resumable mux")
}

async fn echo(stream: &mut RelayMuxStream, bytes: &[u8]) {
    stream.write_all(bytes).await.expect("write");
    let mut back = vec![0u8; bytes.len()];
    tokio::time::timeout(Duration::from_secs(20), stream.read_exact(&mut back))
        .await
        .expect("echo in time")
        .expect("echo");
    assert_eq!(back, bytes);
}

async fn open_channel(
    key: &MuxKey,
    host: &Arc<FakeHost>,
) -> Result<OpenChannelOutcome, ClientError> {
    relay_mux::open_channel_with(key.clone(), || {
        relay_mux::dial_mux(key, Arc::clone(host), true, deadline())
    })
    .await
}

/// A mux with one channel that has carried a round trip.
async fn working_channel(host: &Arc<FakeHost>) -> (Arc<RelayMuxClient>, RelayMuxStream) {
    let mux = mux_over(host).await;
    let mut stream = mux.open_stream().expect("channel");
    echo(&mut stream, b"one").await;
    (mux, stream)
}

#[tokio::test(start_paused = true)]
async fn a_dropped_session_is_replaced_and_the_channel_continues_on_the_relay() {
    let host = FakeHost::new();
    let (mux, mut stream) = working_channel(&host).await;

    host.cut();
    echo(&mut stream, b"two").await;

    assert!(mux.is_live());
    assert_eq!(mux.attached_via(), Some(AttachPath::Relay.into()));
    assert_eq!(host.relay_dials().len(), 1);
    assert_eq!(
        host.dial_count(),
        1,
        "a relay that answers within a second is not raced against a slower route"
    );
}

#[tokio::test(start_paused = true)]
async fn a_refused_resume_ends_the_old_channels() {
    let host = FakeHost::new();
    let (mux, mut stream) = working_channel(&host).await;
    *host.resume.lock().unwrap() = resume_host();

    host.cut();
    let mut rest = Vec::new();
    tokio::time::timeout(Duration::from_secs(20), stream.read_to_end(&mut rest))
        .await
        .expect("channel ends in time")
        .expect("channel end");

    assert!(rest.is_empty());
    assert!(!mux.is_live());
    assert_eq!(
        *host.refusals.lock().unwrap(),
        [ResumeReply::Denied(ResumeDenial::Unknown)]
    );
}

#[tokio::test(start_paused = true)]
async fn quiet_and_busy_sessions_are_not_replaced() {
    let host = FakeHost::new();
    let (mux, mut stream) = working_channel(&host).await;

    echo(&mut stream, b"k").await;
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert_eq!(host.dial_count(), 0, "an idle session stays");

    // 1 Mbit/s for a minute.
    let chunk = vec![7u8; 12_500];
    for _ in 0..600 {
        echo(&mut stream, &chunk).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(host.dial_count(), 0, "a busy session stays");
    assert!(mux.is_live());
}

#[tokio::test(start_paused = true)]
async fn a_stalled_session_that_recovers_keeps_the_mux_while_every_dial_fails() {
    let host = FakeHost::new();
    let (mux, mut stream) = working_channel(&host).await;

    host.set_down(true);
    host.hold(false);
    stream.write_all(b"two").await.expect("write");
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert!(host.dial_count() > 0, "the stall was noticed");
    host.hold(true);
    let mut back = [0u8; 3];
    stream.read_exact(&mut back).await.expect("echo");
    tokio::time::sleep(Duration::from_secs(30)).await;

    echo(&mut stream, b"three").await;
    assert!(mux.is_live(), "the outage ended with the old session");
}

#[tokio::test(start_paused = true)]
async fn a_black_hole_with_a_hanging_dial_still_resumes_before_the_stream_expires() {
    let host = FakeHost::new();
    let (mux, mut stream) = working_channel(&host).await;

    host.other_down.store(true, Ordering::SeqCst);
    host.hang_next.store(true, Ordering::SeqCst);
    host.hold(false);
    echo(&mut stream, b"two").await;

    assert!(mux.is_live());
    assert!(host.relay_dials().len() >= 2, "the hanging dial was left");
}

#[tokio::test(start_paused = true)]
async fn input_typed_into_a_stream_that_expires_is_never_delivered() {
    let host = FakeHost::new();
    let (mux, mut stream) = working_channel(&host).await;

    host.set_down(true);
    host.cut();
    stream.write_all(b"lost").await.expect("write");
    tokio::time::sleep(Duration::from_secs(24)).await;
    assert!(mux.is_live());
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(!mux.is_live(), "25 s without a session ends the mux");

    host.set_down(false);
    tokio::time::sleep(Duration::from_secs(30)).await;
    assert_eq!(host.received.lock().unwrap().as_slice(), b"one");
}

#[tokio::test(start_paused = true)]
async fn an_offline_answer_spaces_the_dials_without_stopping_them() {
    let host = FakeHost::new();
    let (_mux, _stream) = working_channel(&host).await;

    host.set_down(true);
    host.offline.store(true, Ordering::SeqCst);
    host.cut();
    tokio::time::sleep(Duration::from_secs(10)).await;

    let dials = host.relay_dials();
    assert!(dials.len() >= 4, "dials went on: {}", dials.len());
    for (answers, pair) in dials.windows(2).enumerate() {
        let spacing = if answers < 2 { 500 } else { 2000 };
        assert!(pair[1] - pair[0] >= Duration::from_millis(spacing));
    }
}

#[tokio::test(start_paused = true)]
async fn a_stream_that_left_the_relay_moves_back_when_the_relay_is_faster() {
    let host = FakeHost::new();
    let (mux, mut stream) = working_channel(&host).await;

    host.relay_down.store(true, Ordering::SeqCst);
    host.cut();
    echo(&mut stream, b"two").await;
    assert_eq!(mux.attached_via(), Some(AttachPath::Lan.into()));

    host.relay_down.store(false, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_secs(45)).await;

    assert_eq!(mux.attached_via(), Some(AttachPath::Relay.into()));
    echo(&mut stream, b"three").await;
}

#[tokio::test(start_paused = true)]
async fn a_host_without_resume_costs_one_more_session_once_in_ten_minutes() {
    let host = FakeHost::new();
    host.old.store(true, Ordering::SeqCst);
    let key = MuxKey {
        host_id: "resume-link-old-host".to_owned(),
        generation: 1,
    };
    assert_eq!(sessions_for_a_plain_mux(&key, &host).await, 2);
    assert_eq!(sessions_for_a_plain_mux(&key, &host).await, 3);
    tokio::time::sleep(Duration::from_secs(601)).await;
    assert_eq!(sessions_for_a_plain_mux(&key, &host).await, 5);
}

#[tokio::test(start_paused = true)]
async fn a_host_at_its_stream_limit_is_asked_again() {
    let host = FakeHost::new();
    let mut held = Vec::new();
    for _ in 0..32 {
        held.push(mux_over(&host).await);
    }
    let key = MuxKey {
        host_id: "resume-link-full-host".to_owned(),
        generation: 1,
    };
    let before = host.established.load(Ordering::SeqCst);
    assert_eq!(sessions_for_a_plain_mux(&key, &host).await, before + 2);
    assert_eq!(sessions_for_a_plain_mux(&key, &host).await, before + 4);
}

/// Dials a mux that must come out as FXMUX1 and counts the sessions the host has served so far.
async fn sessions_for_a_plain_mux(key: &MuxKey, host: &Arc<FakeHost>) -> usize {
    let (mux, _) = relay_mux::dial_mux(key, Arc::clone(host), true, deadline())
        .await
        .expect("plain mux");
    assert!(mux.resume_state().is_none());
    host.established.load(Ordering::SeqCst)
}

#[tokio::test(start_paused = true)]
async fn a_channel_opened_while_detached_waits_and_eviction_aborts_the_stream() {
    let host = FakeHost::new();
    let key = MuxKey {
        host_id: "resume-link-detached-open".to_owned(),
        generation: 1,
    };
    let Ok(OpenChannelOutcome::Stream { mut stream, .. }) = open_channel(&key, &host).await else {
        panic!("expected a channel");
    };
    echo(&mut stream, b"one").await;
    let mut state = stream.resume_state().expect("resumable");

    host.set_down(true);
    host.cut();
    state
        .wait_for(|state| matches!(state, ResumeState::Interrupted { .. }))
        .await
        .expect("detached");
    assert!(
        tokio::time::timeout(Duration::from_secs(1), open_channel(&key, &host))
            .await
            .is_err(),
        "the open waits for the mux"
    );
    host.set_down(false);
    let Ok(OpenChannelOutcome::Stream { reused: true, .. }) = open_channel(&key, &host).await
    else {
        panic!("expected a channel on the resumed mux");
    };

    host.set_down(true);
    host.cut();
    state
        .wait_for(|state| matches!(state, ResumeState::Interrupted { .. }))
        .await
        .expect("detached");
    relay_mux::evict_generation(&key.host_id, key.generation);
    assert_eq!(*state.borrow(), ResumeState::Ended(EndReason::Aborted));
}

#[tokio::test(start_paused = true)]
async fn eviction_reaches_a_mux_that_a_promotion_replaced() {
    let host = FakeHost::new();
    *host.first_path.lock().unwrap() = AttachPath::SshForward;
    let key = MuxKey {
        host_id: "resume-link-replaced".to_owned(),
        generation: 1,
    };
    let Ok(OpenChannelOutcome::Stream { stream, .. }) = open_channel(&key, &host).await else {
        panic!("expected a channel");
    };
    let state = stream.resume_state().expect("resumable");
    let DirectPromotionAction::Dial(permit) =
        relay_mux::begin_or_wait_direct_promotion(MuxLane::Interactive, &key)
    else {
        panic!("expected to promote");
    };
    let faster = mux_over(&host).await;
    assert_eq!(
        permit.finish(Some((faster, AttachPath::Direct))),
        Some(AttachPath::Direct)
    );
    assert_eq!(*state.borrow(), ResumeState::Live);

    relay_mux::evict_host(&key.host_id);

    assert_eq!(*state.borrow(), ResumeState::Ended(EndReason::Aborted));
}

#[tokio::test(start_paused = true)]
async fn a_moved_home_takes_new_channels_while_the_old_mux_keeps_its_own() {
    let host = FakeHost::new();
    let directory = tempfile::tempdir().unwrap();
    let key = MuxKey {
        host_id: "https://resume-moved.example/host/m1".to_owned(),
        generation: 1,
    };
    home_route::open(directory.path(), &key.host_id);
    let Ok(OpenChannelOutcome::Stream { mut stream, .. }) = open_channel(&key, &host).await else {
        panic!("expected a channel");
    };
    let state = stream.resume_state().expect("resumable");
    let home = HomeRelay {
        home_origin: "https://node-1.resume-moved.example".to_owned(),
        route_epoch: 1,
    };
    home_route::learn(&key.host_id, Some(home)).await;

    let Ok(OpenChannelOutcome::Stream { reused, .. }) = open_channel(&key, &host).await else {
        panic!("expected a channel");
    };
    assert!(!reused, "a tunnel to the former home takes no new channels");
    host.cut();
    echo(&mut stream, b"still here").await;

    relay_mux::evict_host(&key.host_id);
    assert_eq!(*state.borrow(), ResumeState::Ended(EndReason::Aborted));
}

async fn open_on(lane: MuxLane, key: &MuxKey, host: &Arc<FakeHost>) -> (RelayMuxStream, bool) {
    let (dial_key, dial_host) = (key.clone(), Arc::clone(host));
    let opened = relay_mux::open_lane_channel_with(lane, key.clone(), move || async move {
        relay_mux::dial_mux(&dial_key, dial_host, true, deadline()).await
    })
    .await;
    let Ok(OpenChannelOutcome::Stream { stream, reused, .. }) = opened else {
        panic!("expected a channel");
    };
    (stream, reused)
}

#[tokio::test(start_paused = true)]
async fn transfers_get_a_mux_of_their_own_that_closes_when_idle_and_is_evicted_too() {
    let host = FakeHost::new();
    let key = MuxKey {
        host_id: "resume-link-lanes".to_owned(),
        generation: 1,
    };
    let (mut terminal, _) = open_on(MuxLane::Interactive, &key, &host).await;
    let (transfer, reused) = open_on(MuxLane::Bulk, &key, &host).await;
    assert!(!reused, "the first transfer dials its own mux");
    assert_eq!(host.established.load(Ordering::SeqCst), 2);

    tokio::time::sleep(Duration::from_secs(120)).await;
    let (second, reused) = open_on(MuxLane::Bulk, &key, &host).await;
    assert!(reused, "a mux with a channel stays");
    let mut bulk_state = transfer.resume_state().expect("resumable");
    drop(transfer);
    drop(second);
    tokio::time::sleep(Duration::from_secs(50)).await;
    assert!(matches!(*bulk_state.borrow(), ResumeState::Live));
    tokio::time::timeout(
        Duration::from_secs(30),
        bulk_state.wait_for(|state| matches!(state, ResumeState::Ended(_))),
    )
    .await
    .expect("idle bulk mux closes in time")
    .expect("idle bulk mux closes");

    echo(&mut terminal, b"still here").await;
    let (transfer, reused) = open_on(MuxLane::Bulk, &key, &host).await;
    assert!(!reused, "the next transfer dials again");

    relay_mux::evict_generation(&key.host_id, key.generation);
    for stream in [&terminal, &transfer] {
        let state = stream.resume_state().expect("resumable");
        assert_eq!(*state.borrow(), ResumeState::Ended(EndReason::Aborted));
    }
}
