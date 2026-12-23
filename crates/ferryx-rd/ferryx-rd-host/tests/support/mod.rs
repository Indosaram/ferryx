//! A synthetic host on every interface, a loopback tunnel to it standing in for an SSH
//! `rd-bridge` or a relay pump, and a real client session connected through that tunnel.
#![allow(dead_code)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use ferryx_rd_app::{ClientSession, SessionConfig};
use ferryx_rd_host::session::{
    stop_server, DisplayInfo, HostConfig, HostServer, PairingRecord, PairingStore,
    SyntheticHostSpec, DEFAULT_MAX_UDP_PAYLOAD_BYTES,
};
use ferryx_rd_proto::StreamCodecPreference;

pub const BOUND: Duration = Duration::from_secs(20);
/// The client's verification window (`VERIFY_WINDOW`).
pub const VERIFY_WINDOW: Duration = Duration::from_secs(2);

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
    control: Option<thread::JoinHandle<()>>,
    host: Option<thread::JoinHandle<()>>,
    _dir: tempfile::TempDir,
}

/// Starts the host, the tunnel and a connected client; `before_connect` runs once the host's
/// media port is known and before the client connects.
pub fn rig(before_connect: impl FnOnce(u16)) -> Rig {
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
    let (host, _observer) = HostServer::bind_synthetic_for_test(
        config,
        SyntheticHostSpec {
            keyframe_bytes: vec![0x42; 6000],
            codec: StreamCodecPreference::Hevc,
            audio_pcm_48khz_f32_le: Vec::new(),
            width: 16,
            height: 16,
            frame_interval: Duration::from_secs(1) / 60,
            refuses_input: false,
        },
    )
    .unwrap();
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
    let session = ClientSession::new(config).unwrap();
    session
        .connect_with_pairing(ferryx_rd_app::PairingRecord::new(
            "direct-path",
            "synthetic",
            key.to_vec(),
            0,
        ))
        .unwrap();
    let control = thread::spawn({
        let session = session.clone();
        move || while session.receive_tcp_event().is_ok() {}
    });
    Rig {
        session,
        tunnel,
        host_udp_port,
        host_tcp,
        stop,
        control: Some(control),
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

    pub fn shutdown(mut self) {
        self.session.disconnect().unwrap();
        stop_server(&self.stop, self.host_tcp);
        let _ = self.control.take().unwrap().join();
        let _ = self.host.take().unwrap().join();
    }
}
