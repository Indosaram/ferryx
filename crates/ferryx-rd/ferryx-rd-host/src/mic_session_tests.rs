//! Session-level microphone uplink contract: grant enforcement, `MicStatus`
//! updates, the UDP and TCP `MicFrame` lanes, and peers without `MIC_UPLINK`.

use super::*;
use crate::mic_hub::test_support::{recording_hub, rms, tone_frames, Log};
use ferryx_rd_net::{PskIdentity, TlsPskClient};
use ferryx_rd_proto::{MicFrame, MicSinkState, MicState, MicStats, MicStatus, RttProbe};

const KEY: [u8; 32] = [0x5A; 32];
const SALT: [u8; 16] = [0x33; 16];
const PAIRING_ID: &str = "mic-guest";
const READ_TIMEOUT: Duration = Duration::from_secs(5);
/// Ticks a fed guest gets to make its tone audible at the sink.
const MAX_FEED_TICKS: usize = 300;

/// Media that never produces a frame. The handle keeps the event channel
/// open: a closed one reads as the media pipeline stopping.
struct IdleMedia;
struct IdleHandle(Option<SyncSender<MediaEvent>>);

impl MediaHandle for IdleHandle {
    fn force_key_frame(&self) -> Result<(), SessionError> {
        Ok(())
    }
    fn update_bitrate(&self, _bitrate: u32) -> Result<(), SessionError> {
        Ok(())
    }
    fn stop(&mut self) {
        self.0 = None;
    }
}

impl MediaSource for IdleMedia {
    fn start_with_capabilities(
        &self,
        sender: SyncSender<MediaEvent>,
        _peer: Capabilities,
    ) -> Result<Box<dyn MediaHandle>, SessionError> {
        Ok(Box::new(IdleHandle(Some(sender))))
    }
}

struct MicRig {
    tcp: ferryx_rd_net::TlsPskStream<TcpStream>,
    udp: UdpSocket,
    host_udp: SocketAddr,
    seal: DatagramCipher,
    udp_sequence: u32,
    allow_microphone: Arc<AtomicBool>,
    log: Log,
    server: Option<thread::JoinHandle<Result<(), SessionError>>>,
    _dir: tempfile::TempDir,
}

impl MicRig {
    fn start(peer_caps: Capabilities, granted: bool) -> Self {
        let log = Log::new();
        let hub = Arc::new(recording_hub(&log, MicSinkState::Ready));
        Self::start_with_hub(peer_caps, granted, log, hub)
    }

    fn start_with_hub(
        peer_caps: Capabilities,
        granted: bool,
        log: Log,
        hub: Arc<MicMixerHub>,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = PairingStore::new(dir.path().join("pairing.json"));
        store
            .save(PairingRecord {
                id: PAIRING_ID.into(),
                name: "mic guest".into(),
                key: KEY,
                added_at_unix_ms: 0,
            })
            .unwrap();
        let allow_microphone = Arc::new(AtomicBool::new(granted));
        let config = HostConfig {
            tcp_addr: "127.0.0.1:0".parse().unwrap(),
            udp_addr: "127.0.0.1:0".parse().unwrap(),
            bootstrap_pin: None,
            pairing_window: Duration::from_secs(5),
            pairing_store: store,
            host_name: "mic-host".into(),
            display: DisplayInfo {
                desktop_x: 0,
                desktop_y: 0,
                logical_width: 64,
                logical_height: 64,
                pixel_width: 64,
                pixel_height: 64,
                scale_factor_milli: 1_000,
            },
            frames_per_second: 60,
            bitrate: 1_000_000,
            capture_audio: false,
            output_name: None,
            consent_sender: None,
            allow_input: Arc::new(AtomicBool::new(true)),
            allow_clipboard: Arc::new(AtomicBool::new(false)),
            allow_microphone: Arc::clone(&allow_microphone),
            max_udp_payload_bytes: DEFAULT_MAX_UDP_PAYLOAD_BYTES,
        };
        let mut server = HostServer::bind_with_media(config, Arc::new(IdleMedia)).unwrap();
        server.set_mic_hub(hub);
        let tcp_addr = server.tcp_addr().unwrap();
        let host_udp = server.udp_addr().unwrap();
        let server = thread::spawn(move || server.serve_n(1));

        let mut tcp = TlsPskClient::new(PskIdentity::pairing(PAIRING_ID, &KEY).unwrap())
            .unwrap()
            .connect(tcp_addr)
            .unwrap();
        tcp.ssl_stream()
            .get_ref()
            .set_read_timeout(Some(READ_TIMEOUT))
            .unwrap();
        let handshake = Handshake {
            name: "mic viewer".into(),
            width: 0,
            height: 0,
            scale: 1.0,
            version: PROTOCOL_VERSION,
            capabilities: peer_caps | Capabilities::AUTHENTICATED_UDP_REGISTRATION,
            pairing_id: PAIRING_ID.into(),
            session_salt: SALT,
        };
        send_tcp_packet(
            &mut tcp,
            PacketType::Handshake,
            &handshake.encode().unwrap(),
        )
        .unwrap();
        let ack = tcp.read_frame().unwrap();
        assert_eq!(
            split_packet(&ack).unwrap().0.packet_type,
            PacketType::HandshakeAck
        );
        Self {
            tcp,
            udp: UdpSocket::bind("127.0.0.1:0").unwrap(),
            host_udp,
            seal: DatagramCipher::derive(&KEY, &SALT, Direction::ClientToHost).unwrap(),
            udp_sequence: 0,
            allow_microphone,
            log,
            server: Some(server),
            _dir: dir,
        }
    }

    /// The next control message, skipping every other packet.
    fn next_control(&mut self) -> ControlMessage {
        loop {
            let packet = match self.tcp.read_frame() {
                Ok(packet) => packet,
                Err(error) => self.host_ended(&format!("the control read failed: {error}")),
            };
            let (header, payload) = split_packet(&packet).unwrap();
            if header.packet_type == PacketType::Control {
                return ControlMessage::decode(payload).unwrap();
            }
        }
    }

    fn next_mic_status(&mut self) -> MicStatus {
        loop {
            if let ControlMessage::MicStatus(status) = self.next_control() {
                return status;
            }
        }
    }

    fn next_mic_stats(&mut self) -> MicStats {
        loop {
            if let ControlMessage::MicStats(stats) = self.next_control() {
                return stats;
            }
        }
    }

    /// Round-trips an `RttPing`: every packet sent before it has been handled.
    /// Returns the control messages that arrived meanwhile.
    fn barrier(&mut self, token: u64) -> Vec<ControlMessage> {
        send_tcp_control(
            &mut self.tcp,
            ControlMessage::RttPing(RttProbe {
                timestamp_us: token,
            }),
        )
        .unwrap();
        let mut seen = Vec::new();
        loop {
            match self.next_control() {
                ControlMessage::RttPong(probe) if probe.timestamp_us == token => return seen,
                other => seen.push(other),
            }
        }
    }

    fn set_mic(&mut self, enabled: bool) {
        send_tcp_control(
            &mut self.tcp,
            ControlMessage::MicState(MicState { enabled }),
        )
        .unwrap();
    }

    fn send_tcp_frame(&mut self, frame: &MicFrame) {
        send_tcp_packet(
            &mut self.tcp,
            PacketType::MicFrame,
            &frame.encode().unwrap(),
        )
        .unwrap();
    }

    fn send_udp(&mut self, packet_type: PacketType, payload: &[u8]) {
        self.udp_sequence += 1;
        let datagram = self
            .seal
            .seal_datagram(
                &PacketHeader::new(packet_type, self.udp_sequence, 0, 0),
                payload,
            )
            .unwrap();
        self.udp.send_to(&datagram, self.host_udp).unwrap();
    }

    /// Sends one frame per mixed block until the tone is audible at the sink.
    fn feed_until_audible(&mut self, frames: &[MicFrame], send: impl Fn(&mut Self, &MicFrame)) {
        for (tick, frame) in frames.iter().enumerate().take(MAX_FEED_TICKS) {
            if self
                .server
                .as_ref()
                .is_some_and(|server| server.is_finished())
            {
                self.host_ended("the session ended while feeding");
            }
            send(self, frame);
            self.log.wait("the next mixed block", |recorded| {
                recorded.blocks.len() > tick
            });
            let level = self.log.read(|recorded| {
                let end = recorded.blocks.len();
                (end >= 20).then(|| rms(&recorded.blocks[end - 20..]))
            });
            if level.is_some_and(|level| level > 0.12) {
                return;
            }
        }
        panic!("the guest's tone never reached the virtual microphone");
    }

    /// Fails the test with the host's own account of why the session ended.
    fn host_ended(&mut self, what: &str) -> ! {
        let outcome = self.server.take().map(|server| server.join());
        panic!("{what}; host session returned {outcome:?}");
    }

    fn finish(mut self) {
        send_tcp_control(&mut self.tcp, ControlMessage::Disconnect).unwrap();
        let server = self.server.take().unwrap();
        server.join().unwrap().unwrap();
    }
}

#[test]
fn mic_session_grant_gates_frames_and_status_follows_every_toggle() {
    let mut rig = MicRig::start(Capabilities::MIC_UPLINK | Capabilities::RTT_PROBE, false);
    assert_eq!(
        rig.next_mic_status(),
        MicStatus {
            granted: false,
            sink: MicSinkState::Ready,
            active_guests: 0,
        }
    );

    // Enabled but not granted: every frame is dropped and nothing is opened.
    rig.set_mic(true);
    for frame in tone_frames(20, 0.25) {
        rig.send_tcp_frame(&frame);
    }
    rig.barrier(1);
    assert_eq!(rig.log.read(|recorded| recorded.opened), 0);

    // The host grants: the guest is told and its frames reach the sink.
    rig.allow_microphone.store(true, Ordering::SeqCst);
    let status = rig.next_mic_status();
    assert!(status.granted);
    assert_eq!(status.active_guests, 1);
    let frames = tone_frames(MAX_FEED_TICKS, 0.25);
    rig.feed_until_audible(&frames, |rig, frame| rig.send_tcp_frame(frame));
    // Stats are periodic, so one queued before the later frames were played can come first.
    let stats = std::iter::repeat_with(|| rig.next_mic_stats())
        .take(20)
        .find(|stats| stats.last_frame_seq > 0)
        .expect("stats for a played frame");
    assert!(stats.buffered_ms <= 120);
    assert!(stats.host_playout_us > 0);

    // The viewer turns its mic off: status follows and the sink closes.
    rig.set_mic(false);
    let status = rig.next_mic_status();
    assert!(status.granted);
    assert_eq!(status.active_guests, 0);
    rig.log
        .wait("the sink to close", |recorded| recorded.closed == 1);

    // Revoking the grant is reported too.
    rig.allow_microphone.store(false, Ordering::SeqCst);
    assert!(!rig.next_mic_status().granted);
    rig.finish();
}

#[test]
fn mic_session_start_probes_again_without_waiting_for_the_answer() {
    let (release, released) = std::sync::mpsc::channel::<()>();
    let released = std::sync::Mutex::new(released);
    let asked = AtomicBool::new(false);
    let hub = Arc::new(MicMixerHub::new(
        Arc::new(|| -> Box<dyn crate::virtual_mic::VirtualMicSink> {
            unreachable!("no guest talks")
        }),
        Arc::new(move || {
            if !asked.swap(true, Ordering::SeqCst) {
                return MicSinkState::NotInstalled;
            }
            let released = released.lock().expect("one probe at a time");
            released.recv().expect("the test releases the probe");
            MicSinkState::Ready
        }),
    ));
    // The host's last probe predates the install.
    assert_eq!(hub.sink_state(), MicSinkState::NotInstalled);
    let mut rig = MicRig::start_with_hub(Capabilities::MIC_UPLINK, true, Log::new(), hub);
    // The session does not wait for its probe: the last known state goes out first.
    assert_eq!(rig.next_mic_status().sink, MicSinkState::NotInstalled);
    release.send(()).expect("the session started a probe");
    assert_eq!(rig.next_mic_status().sink, MicSinkState::Ready);
    rig.finish();
}

#[test]
fn mic_session_mic_only_peer_is_drained_over_udp() {
    // No FEC_NACK or UDP_INPUT: the microphone alone must open the UDP lane.
    let mut rig = MicRig::start(Capabilities::MIC_UPLINK, true);
    assert!(rig.next_mic_status().granted);
    rig.set_mic(true);
    let status = rig.next_mic_status();
    assert_eq!(status.active_guests, 1);
    let frames = tone_frames(MAX_FEED_TICKS, 0.25);
    rig.feed_until_audible(&frames, |rig, frame| {
        // Registration may still be pending; extra pings are ignored once it is not.
        rig.send_udp(PacketType::Ping, &[]);
        rig.send_udp(PacketType::MicFrame, &frame.encode().unwrap());
    });
    rig.finish();
}

#[test]
fn mic_session_frames_from_a_peer_without_mic_uplink_are_dropped() {
    let mut rig = MicRig::start(
        Capabilities::RTT_PROBE | Capabilities::UDP_INPUT | Capabilities::FEC_NACK,
        true,
    );
    for frame in tone_frames(20, 0.25) {
        rig.send_udp(PacketType::Ping, &[]);
        rig.send_udp(PacketType::MicFrame, &frame.encode().unwrap());
        rig.send_tcp_frame(&frame);
    }
    // The session survives, never mentions the microphone and opens nothing.
    let seen = rig.barrier(2);
    assert!(
        !seen
            .iter()
            .any(|message| matches!(message, ControlMessage::MicStatus(_))),
        "a peer without MIC_UPLINK got {seen:?}"
    );
    assert_eq!(rig.log.read(|recorded| recorded.opened), 0);
    rig.finish();
}
