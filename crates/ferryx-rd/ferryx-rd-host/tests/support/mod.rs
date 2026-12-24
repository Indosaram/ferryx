//! A synthetic host on every interface, a loopback tunnel to it standing in for an SSH
//! `rd-bridge` or a relay pump, and a real client session connected through that tunnel. A rig
//! can also put the host behind a translator that delays or drops the direct path.
#![allow(dead_code)]

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, Once, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use ferryx_rd_app::{ClientSession, SessionConfig, SessionEvent, SessionRuntime};
use ferryx_rd_host::session::{
    stop_server, DisplayInfo, HostConfig, HostServer, PairingRecord, PairingStore,
    SyntheticHostSpec, DEFAULT_MAX_UDP_PAYLOAD_BYTES,
};
use ferryx_rd_proto::{Capabilities, StreamCodecPreference};

pub const BOUND: Duration = Duration::from_secs(20);
/// The client's verification window (`VERIFY_WINDOW`).
pub const VERIFY_WINDOW: Duration = Duration::from_secs(2);

/// An interface address this process can reach itself on; `None` (reported) when the host
/// firewall leaves no direct path to observe.
pub fn lan() -> Option<Ipv4Addr> {
    let lan = ferryx_rd_host::session::self_deliverable_ipv4_candidates()
        .into_iter()
        .next();
    if lan.is_none() {
        eprintln!(
            "skipped: no interface address delivers this process its own datagrams (host firewall)"
        );
    }
    lan
}

/// Interface addresses only: this test process never contacts a public STUN server.
pub fn without_stun() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| std::env::set_var(ferryx_rd_net::direct_path::STUN_SERVERS_ENV, ""));
}

/// `all` minus `removed`.
pub fn without(all: Capabilities, removed: Capabilities) -> Capabilities {
    Capabilities::from_bits_retain(all.bits() & !removed.bits())
}

/// What differs between rigs.
pub struct Setup {
    /// Capabilities the host does not advertise, as a build without them.
    pub withheld_by_host: Capabilities,
    pub client_capabilities: Capabilities,
    pub frame_interval: Duration,
}

impl Default for Setup {
    fn default() -> Self {
        Self {
            withheld_by_host: Capabilities::empty(),
            client_capabilities: SessionConfig::implemented_capabilities(),
            frame_interval: Duration::from_secs(1) / 60,
        }
    }
}

/// The process's STUN server: a host media port registered in `hosts` maps to its translator's
/// outer address, every other socket to its own port on the LAN address.
pub struct Stun {
    hosts: Mutex<HashMap<u16, SocketAddr>>,
    pub asked: AtomicU64,
}

static STUN: OnceLock<Arc<Stun>> = OnceLock::new();

/// A binding response mapping the request to `mapped`.
fn binding_response(request: &[u8], mapped: SocketAddr) -> Vec<u8> {
    let SocketAddr::V4(mapped) = mapped else {
        unreachable!("IPv4 only")
    };
    let cookie = 0x2112_a442_u32;
    let mut response = vec![0x01, 0x01, 0, 12];
    response.extend_from_slice(&cookie.to_be_bytes());
    response.extend_from_slice(&request[8..20]);
    response.extend_from_slice(&[0x00, 0x20, 0, 8, 0, 1]);
    response.extend_from_slice(&(mapped.port() ^ (cookie >> 16) as u16).to_be_bytes());
    response.extend_from_slice(&(u32::from(*mapped.ip()) ^ cookie).to_be_bytes());
    response
}

/// Starts the STUN server on first use and makes both sides offer only what it reports.
pub fn stun(lan: Ipv4Addr) -> &'static Stun {
    STUN.get_or_init(|| {
        let server = UdpSocket::bind("127.0.0.1:0").unwrap();
        std::env::set_var(
            ferryx_rd_net::direct_path::STUN_SERVERS_ENV,
            server.local_addr().unwrap().to_string(),
        );
        std::env::set_var(ferryx_rd_net::direct_path::CANDIDATES_ENV, "reflexive");
        let stun = Arc::new(Stun {
            hosts: Mutex::default(),
            asked: AtomicU64::new(0),
        });
        let answering = Arc::clone(&stun);
        thread::spawn(move || {
            let mut buffer = [0_u8; 512];
            while let Ok((length, from)) = server.recv_from(&mut buffer) {
                if length < 20 {
                    continue;
                }
                answering.asked.fetch_add(1, Ordering::SeqCst);
                // The client's socket listens on every interface, so its own LAN address is a
                // faithful public one.
                let mapped = answering
                    .hosts
                    .lock()
                    .unwrap()
                    .get(&from.port())
                    .copied()
                    .unwrap_or_else(|| SocketAddr::new(lan.into(), from.port()));
                let _ = server.send_to(&binding_response(&buffer[..length], mapped), from);
            }
        });
        stun
    })
}

/// The direct path to a translated host: a settable one-way delay and a cut that drops
/// everything, counting the datagrams it carries each way.
#[derive(Default)]
pub struct Link {
    delay_ms: AtomicU64,
    cut: AtomicBool,
    from_client: AtomicU64,
    from_host: AtomicU64,
}

/// A datagram waiting out the link's delay.
struct Delayed {
    due: Instant,
    socket: Arc<UdpSocket>,
    to: SocketAddr,
    datagram: Vec<u8>,
}

/// Sends each datagram when it is due, in arrival order.
fn delay_line() -> mpsc::Sender<Delayed> {
    let (sender, queue) = mpsc::channel::<Delayed>();
    thread::spawn(move || {
        for next in queue {
            // The link delay under test.
            thread::sleep(next.due.saturating_duration_since(Instant::now()));
            let _ = next.socket.send_to(&next.datagram, next.to);
        }
    });
    sender
}

impl Link {
    pub fn set_one_way_delay(&self, delay: Duration) {
        self.delay_ms
            .store(delay.as_millis() as u64, Ordering::SeqCst);
    }

    pub fn cut(&self) {
        self.cut.store(true, Ordering::SeqCst);
    }

    pub fn client_datagrams(&self) -> u64 {
        self.from_client.load(Ordering::SeqCst)
    }

    pub fn host_datagrams(&self) -> u64 {
        self.from_host.load(Ordering::SeqCst)
    }

    fn carry(&self, line: &mpsc::Sender<Delayed>, counter: &AtomicU64, next: Delayed) {
        if self.cut.load(Ordering::SeqCst) {
            return;
        }
        counter.fetch_add(1, Ordering::SeqCst);
        let delay = Duration::from_millis(self.delay_ms.load(Ordering::SeqCst));
        let _ = line.send(Delayed {
            due: next.due + delay,
            ..next
        });
    }
}

/// The host's NAT: datagrams to `outer` from each outside peer reach the host from that peer's
/// own inside port, and the host's replies to that port leave from `outer`, both over `link`.
fn host_nat(lan: IpAddr, host: SocketAddr, link: Arc<Link>) -> SocketAddr {
    let outer = Arc::new(UdpSocket::bind((lan, 0)).unwrap());
    let public = outer.local_addr().unwrap();
    thread::spawn(move || {
        let to_host = delay_line();
        let mut inside: HashMap<SocketAddr, Arc<UdpSocket>> = HashMap::new();
        let mut buffer = [0_u8; 65536];
        while let Ok((length, peer)) = outer.recv_from(&mut buffer) {
            let socket = inside.entry(peer).or_insert_with(|| {
                let socket = Arc::new(UdpSocket::bind((lan, 0)).unwrap());
                let (reply, outer) = (Arc::clone(&socket), Arc::clone(&outer));
                let link = Arc::clone(&link);
                thread::spawn(move || {
                    let to_client = delay_line();
                    let mut buffer = [0_u8; 65536];
                    while let Ok((length, _)) = reply.recv_from(&mut buffer) {
                        let next = Delayed {
                            due: Instant::now(),
                            socket: Arc::clone(&outer),
                            to: peer,
                            datagram: buffer[..length].to_vec(),
                        };
                        link.carry(&to_client, &link.from_host, next);
                    }
                });
                socket
            });
            let next = Delayed {
                due: Instant::now(),
                socket: Arc::clone(socket),
                to: host,
                datagram: buffer[..length].to_vec(),
            };
            link.carry(&to_host, &link.from_client, next);
        }
    });
    public
}

/// A rig whose host is offered only at the public address of a translator in front of it, so
/// every direct datagram crosses `link`.
pub fn rig_behind_nat(lan: Ipv4Addr, link: &Arc<Link>) -> Rig {
    let stun = stun(lan);
    let lan = IpAddr::V4(lan);
    rig(Setup::default(), |host_port| {
        let public = host_nat(lan, SocketAddr::new(lan, host_port), Arc::clone(link));
        stun.hosts.lock().unwrap().insert(host_port, public);
    })
}

fn copy(mut from: TcpStream, mut to: TcpStream) {
    let mut buffer = [0_u8; 16 * 1024];
    loop {
        match from.read(&mut buffer) {
            Ok(0) | Err(_) => {
                let _ = to.shutdown(std::net::Shutdown::Both);
                return;
            }
            Ok(n) => {
                if to.write_all(&buffer[..n]).is_err() {
                    return;
                }
            }
        }
    }
}

/// Loopback TCP + UDP forwarder standing in for a tunnel; counts host-to-client datagrams.
pub struct Tunnel {
    pub tcp_port: u16,
    pub udp_port: u16,
    pub host_to_client: Arc<AtomicU64>,
}

pub fn tunnel(host_tcp: SocketAddr, host_udp: SocketAddr, stop: Arc<AtomicBool>) -> Tunnel {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let tcp_port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        for client in listener.incoming() {
            let Ok(client) = client else { return };
            let host = TcpStream::connect(host_tcp).unwrap();
            let (c2, h2) = (client.try_clone().unwrap(), host.try_clone().unwrap());
            thread::spawn(move || copy(client, host));
            thread::spawn(move || copy(h2, c2));
        }
    });
    let client_side = UdpSocket::bind("127.0.0.1:0").unwrap();
    let udp_port = client_side.local_addr().unwrap().port();
    let host_side = UdpSocket::bind("127.0.0.1:0").unwrap();
    host_side.connect(host_udp).unwrap();
    for socket in [&client_side, &host_side] {
        socket
            .set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
    }
    let client_addr = Arc::new(Mutex::new(None::<SocketAddr>));
    let host_to_client = Arc::new(AtomicU64::new(0));
    {
        let (client_side, host_side) = (
            client_side.try_clone().unwrap(),
            host_side.try_clone().unwrap(),
        );
        let (client_addr, stop) = (Arc::clone(&client_addr), Arc::clone(&stop));
        thread::spawn(move || {
            let mut buffer = [0_u8; 65536];
            while !stop.load(Ordering::SeqCst) {
                if let Ok((n, from)) = client_side.recv_from(&mut buffer) {
                    *client_addr.lock().unwrap() = Some(from);
                    let _ = host_side.send(&buffer[..n]);
                }
            }
        });
    }
    {
        let counter = Arc::clone(&host_to_client);
        thread::spawn(move || {
            let mut buffer = [0_u8; 65536];
            while !stop.load(Ordering::SeqCst) {
                if let Ok(n) = host_side.recv(&mut buffer) {
                    if let Some(client) = *client_addr.lock().unwrap() {
                        counter.fetch_add(1, Ordering::SeqCst);
                        let _ = client_side.send_to(&buffer[..n], client);
                    }
                }
            }
        });
    }
    Tunnel {
        tcp_port,
        udp_port,
        host_to_client,
    }
}

pub struct Rig {
    pub session: ClientSession,
    pub tunnel: Tunnel,
    /// The host's media port (its socket listens on every interface).
    pub host_udp_port: u16,
    host_tcp: SocketAddr,
    stop: Arc<AtomicBool>,
    control: SessionRuntime,
    host: Option<thread::JoinHandle<()>>,
    _dir: tempfile::TempDir,
}

/// Starts the host, the tunnel and a connected client; `before_connect` runs once the host's
/// media port is known and before the client connects.
pub fn rig(setup: Setup, before_connect: impl FnOnce(u16)) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let key = [7_u8; 32];
    let host_store = PairingStore::new(dir.path().join("host-pairings.json"));
    host_store
        .save(PairingRecord {
            id: "direct-path".into(),
            name: "direct path test".into(),
            key,
            added_at_unix_ms: 0,
        })
        .unwrap();
    let config = HostConfig {
        tcp_addr: "127.0.0.1:0".parse().unwrap(),
        // The media socket listens on every interface, as the embedded host's does.
        udp_addr: "0.0.0.0:0".parse().unwrap(),
        bootstrap_pin: None,
        pairing_window: BOUND,
        pairing_store: host_store,
        host_name: "synthetic".into(),
        display: DisplayInfo {
            desktop_x: 0,
            desktop_y: 0,
            logical_width: 16,
            logical_height: 16,
            pixel_width: 16,
            pixel_height: 16,
            scale_factor_milli: 1000,
        },
        frames_per_second: 60,
        bitrate: 1_500_000,
        capture_audio: false,
        consent_sender: None,
        output_name: None,
        allow_input: Arc::new(AtomicBool::new(true)),
        allow_clipboard: Arc::new(AtomicBool::new(false)),
        allow_microphone: Arc::new(AtomicBool::new(false)),
        max_udp_payload_bytes: DEFAULT_MAX_UDP_PAYLOAD_BYTES,
    };
    let (mut host, _observer) = HostServer::bind_synthetic_for_test(
        config,
        SyntheticHostSpec {
            keyframe_bytes: vec![0x42; 6000],
            codec: StreamCodecPreference::Hevc,
            audio_pcm_48khz_f32_le: Vec::new(),
            width: 16,
            height: 16,
            frame_interval: setup.frame_interval,
            refuses_input: false,
        },
    )
    .unwrap();
    host.withhold_capabilities_for_test(setup.withheld_by_host);
    let host_tcp = host.tcp_addr().unwrap();
    let host_udp_port = host.udp_addr().unwrap().port();
    let stop = Arc::new(AtomicBool::new(false));
    let host_thread = thread::spawn({
        let stop = Arc::clone(&stop);
        move || {
            let _ = host.serve_with_stop(stop);
        }
    });
    before_connect(host_udp_port);
    let tunnel = tunnel(
        host_tcp,
        SocketAddr::from(([127, 0, 0, 1], host_udp_port)),
        Arc::clone(&stop),
    );

    let mut config = SessionConfig::direct("127.0.0.1", "direct path test");
    config.tcp_port = tunnel.tcp_port;
    config.udp_port = tunnel.udp_port;
    config.pairing_store_path = Some(dir.path().join("client-pairings.json"));
    config.capabilities = setup.client_capabilities;
    let session = ClientSession::new(config).unwrap();
    session
        .connect_with_pairing(ferryx_rd_app::PairingRecord::new(
            "direct-path",
            "synthetic",
            key.to_vec(),
            0,
        ))
        .unwrap();
    // A client without `FEC_NACK` would otherwise block for seconds between silent datagrams.
    session
        .set_udp_read_timeout(Some(Duration::from_millis(4)))
        .unwrap();
    // The apps' control loop: a blocking read would hold the stream and delay every send to the
    // host's next message.
    let control = session.spawn_tcp_runtime().unwrap();
    Rig {
        session,
        tunnel,
        host_udp_port,
        host_tcp,
        stop,
        control,
        host: Some(host_thread),
        _dir: dir,
    }
}

impl Rig {
    /// Receives media until the path switched and stayed direct past the verification window;
    /// returns the datagrams received after the switch and the tunnel count once settled.
    pub fn stay_direct(&self) -> (u32, u64) {
        let deadline = Instant::now() + BOUND;
        let mut switched_at = None;
        let mut tunnel_at_settle = None;
        let mut direct_events = 0_u32;
        loop {
            assert!(
                Instant::now() < deadline,
                "no direct path within bound (switched: {switched_at:?}, events after: {direct_events})"
            );
            let _ = self.session.receive_udp_event();
            if switched_at.is_none() && self.session.direct_path_active() {
                switched_at = Some(Instant::now());
            }
            let Some(at) = switched_at else { continue };
            direct_events += 1;
            // Datagrams already inside the tunnel when the host switched may still drain.
            if tunnel_at_settle.is_none() && at.elapsed() > Duration::from_millis(500) {
                tunnel_at_settle = Some(self.tunnel.host_to_client.load(Ordering::SeqCst));
            }
            if at.elapsed() > VERIFY_WINDOW + Duration::from_millis(500) {
                break;
            }
        }
        assert!(
            self.session.direct_path_active(),
            "the verified direct path must stay"
        );
        let settled = tunnel_at_settle.unwrap();
        let after = self.tunnel.host_to_client.load(Ordering::SeqCst);
        assert!(
            after - settled <= 2,
            "media kept crossing the tunnel after the switch: {settled} -> {after}"
        );
        (direct_events, settled)
    }

    /// Receives media until `done` holds, at most `bound`.
    pub fn receive_until(&self, bound: Duration, what: &str, mut done: impl FnMut(&Self) -> bool) {
        let deadline = Instant::now() + bound;
        while !done(self) {
            assert!(Instant::now() < deadline, "no {what} within {bound:?}");
            let _ = self.session.receive_udp_event();
        }
    }

    /// Receives media for `window`, during which the path must stay `direct` (or stay off it).
    pub fn hold(&self, window: Duration, direct: bool) {
        let until = Instant::now() + window;
        while Instant::now() < until {
            let _ = self.session.receive_udp_event();
            assert_eq!(self.session.direct_path_active(), direct);
        }
    }

    /// Receives until a whole frame arrives after the tunnel carried new media.
    pub fn await_tunnel_frame(&self) {
        let before = self.tunnel.host_to_client.load(Ordering::SeqCst);
        let deadline = Instant::now() + BOUND;
        loop {
            assert!(Instant::now() < deadline, "no frame over the tunnel");
            let event = self.session.receive_udp_event();
            if matches!(event, Ok(SessionEvent::Frame(_)))
                && self.tunnel.host_to_client.load(Ordering::SeqCst) > before
            {
                return;
            }
        }
    }

    pub fn shutdown(mut self) {
        self.session.disconnect().unwrap();
        stop_server(&self.stop, self.host_tcp);
        self.control.stop().unwrap();
        let _ = self.host.take().unwrap().join();
        if let Some(stun) = STUN.get() {
            stun.hosts.lock().unwrap().remove(&self.host_udp_port);
        }
    }
}
