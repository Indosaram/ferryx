//! Microphone uplink on the client session: `MicFrame`s out on the datagram
//! lane, the host's `MicStatus`/`MicStats` in as session events.

use super::*;

impl ClientSession {
    /// True while the session is ready and both sides negotiated `MIC_UPLINK`.
    pub fn supports_mic_uplink(&self) -> bool {
        self.mic_lane.load(Ordering::Acquire)
    }

    /// Sends one microphone frame. The datagram lane is used whenever the
    /// session has one, and the send takes neither the state lock nor the
    /// control stream, so a capture thread never waits on the receive loop.
    /// Only a session without a datagram lane falls back to the control stream.
    ///
    /// `Unsupported` when the current session did not negotiate `MIC_UPLINK`
    /// (an older host, or no ready session at all): nothing is sent.
    pub fn send_mic_frame(&self, frame: &ferryx_rd_proto::MicFrame) -> Result<(), SessionError> {
        if !self.supports_mic_uplink() {
            return Err(SessionError::Unsupported);
        }
        let payload = frame.encode()?;
        let udp = self
            .udp
            .lock()
            .map_err(|_| SessionError::Poisoned)?
            .as_ref()
            .cloned();
        match udp {
            Some(udp) => self.send_datagram(&udp, PacketType::MicFrame, &payload),
            None => self.send_ready_packet(PacketType::MicFrame, &payload),
        }
    }

    /// The instant `MicFrame::capture_us` and `ClockPing::client_send_us` count
    /// from. It is fixed for the life of the session.
    pub fn clock_epoch(&self) -> Result<std::time::Instant, SessionError> {
        Ok(self
            .state
            .lock()
            .map_err(|_| SessionError::Poisoned)?
            .parity
            .epoch)
    }

    /// Capture-to-host-playout latency of the frame `stats` describes: the
    /// host's playout time mapped onto the client clock, minus the frame's
    /// capture time. `None` until a clock probe has been answered.
    pub(super) fn mic_latency_us(
        &self,
        stats: &ferryx_rd_proto::MicStats,
    ) -> Result<Option<u64>, SessionError> {
        let playout = self
            .clock
            .lock()
            .map_err(|_| SessionError::Poisoned)?
            .client_time(stats.host_playout_us);
        Ok(playout.and_then(|playout| playout.checked_sub(stats.last_capture_us)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferryx_rd_net::TlsPskServer;
    use ferryx_rd_proto::{MicFrame, MicSinkState, MicStats, MicStatus};

    const KEY: [u8; 32] = [0x3c; 32];

    /// A ready session against a scripted host: the host acknowledges the
    /// handshake with `host_caps`, then writes every frame sent on `control`.
    struct Fixture {
        session: ClientSession,
        udp: UdpSocket,
        c2h: DatagramCipher,
        control: Option<mpsc::Sender<Vec<u8>>>,
        worker: Option<thread::JoinHandle<()>>,
        _dir: tempfile::TempDir,
    }

    impl Fixture {
        fn connect(host_caps: Capabilities) -> Self {
            let listener = TlsPskServer::new([PskIdentity::pairing("mic", &KEY).unwrap()])
                .unwrap()
                .bind("127.0.0.1:0")
                .unwrap();
            let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
            udp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let dir = tempfile::tempdir().unwrap();
            let mut config = SessionConfig::direct("127.0.0.1", "mic");
            config.tcp_port = listener.local_addr().unwrap().port();
            config.udp_port = udp.local_addr().unwrap().port();
            config.connect_timeout = Duration::from_secs(5);
            config.handshake_ack_timeout = Duration::from_secs(5);
            config.pairing_store_path = Some(dir.path().join("pairings.json"));

            let (salt_tx, salt_rx) = mpsc::channel();
            let (control_tx, control_rx) = mpsc::channel::<Vec<u8>>();
            let worker = thread::spawn(move || {
                let mut stream = listener.accept().unwrap();
                let frame = stream.read_frame().unwrap();
                let mut handshake = Handshake::decode(&frame[PacketHeader::SIZE..]).unwrap();
                handshake.capabilities = host_caps;
                let mut ack = PacketHeader::new(PacketType::HandshakeAck, 0, 0, 0)
                    .encode()
                    .unwrap();
                ack.extend_from_slice(&handshake.encode().unwrap());
                stream.write_frame(&ack).unwrap();
                salt_tx.send(handshake.session_salt).unwrap();
                for frame in control_rx {
                    stream.write_frame(&frame).unwrap();
                }
            });

            let session = ClientSession::new(config).unwrap();
            session
                .connect_with_pairing(PairingRecord {
                    id: "mic".into(),
                    name: "mic_fixture".into(),
                    key: KEY.to_vec(),
                    added_at_unix_ms: 0,
                    last_endpoint: None,
                    endpoint_aliases: Vec::new(),
                    relay_url: None,
                    relay_host_id: None,
                    trust: ferryx_rd_proto::PairingTrust::Owner,
                })
                .unwrap();
            let salt = salt_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let mut fixture = Self {
                session,
                udp,
                c2h: DatagramCipher::derive(&KEY, &salt, Direction::ClientToHost).unwrap(),
                control: Some(control_tx),
                worker: Some(worker),
                _dir: dir,
            };
            let (header, _) = fixture.recv();
            assert_eq!(header.packet_type, PacketType::Ping, "registration first");
            fixture
        }

        fn recv(&mut self) -> (PacketHeader, Vec<u8>) {
            let mut buffer = [0u8; 2048];
            let (len, _) = self.udp.recv_from(&mut buffer).unwrap();
            self.c2h.open_datagram(&buffer[..len]).unwrap()
        }

        fn host_says(&self, message: ControlMessage) {
            let mut frame = PacketHeader::new(PacketType::Control, 1, 0, 0)
                .encode()
                .unwrap();
            frame.extend_from_slice(&message.encode().unwrap());
            self.control.as_ref().unwrap().send(frame).unwrap();
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = self.session.disconnect();
            self.control.take();
            if let Some(worker) = self.worker.take() {
                worker.join().unwrap();
            }
        }
    }

    fn frame(frame_seq: u32) -> MicFrame {
        MicFrame {
            frame_seq,
            flags: u8::from(frame_seq == 0),
            capture_us: 1_000 + u64::from(frame_seq) * 10_000,
            opus: vec![0xf8, frame_seq as u8, 0x01],
        }
    }

    #[test]
    fn mic_frames_ride_the_datagram_lane_in_order() {
        let mut fixture = Fixture::connect(
            Capabilities::AUTHENTICATED_UDP_REGISTRATION | Capabilities::MIC_UPLINK,
        );
        assert!(fixture.session.supports_mic_uplink());
        for seq in 0..3 {
            fixture.session.send_mic_frame(&frame(seq)).unwrap();
        }
        let mut last_sequence = None;
        for seq in 0..3 {
            let (header, payload) = fixture.recv();
            assert_eq!(header.packet_type, PacketType::MicFrame);
            assert_eq!(MicFrame::decode(&payload).unwrap(), frame(seq));
            assert!(last_sequence.is_none_or(|last| header.sequence > last));
            last_sequence = Some(header.sequence);
        }
    }

    #[test]
    fn mic_frames_never_reach_a_host_without_mic_uplink() {
        let mut fixture = Fixture::connect(Capabilities::AUTHENTICATED_UDP_REGISTRATION);
        assert!(!fixture.session.supports_mic_uplink());
        assert!(matches!(
            fixture.session.send_mic_frame(&frame(0)),
            Err(SessionError::Unsupported)
        ));
        // The next datagram on the wire is this ping, so the refused frame never left.
        fixture.session.send_udp_registration().unwrap();
        assert_eq!(fixture.recv().0.packet_type, PacketType::Ping);
    }

    #[test]
    fn input_unavailable_does_not_survive_a_reconnect() {
        let mut fixture = Fixture::connect(
            Capabilities::AUTHENTICATED_UDP_REGISTRATION | Capabilities::INPUT_STATUS,
        );
        fixture.host_says(ControlMessage::InputUnavailable);
        fixture.session.receive_tcp_event().unwrap();
        assert!(fixture.session.session_info().unwrap().input_unavailable);
        // The scripted host is gone, so the dial fails; the per-connection reset has
        // happened by then, as it has before a reconnect that succeeds.
        fixture.control.take();
        fixture.worker.take().unwrap().join().unwrap();
        fixture
            .session
            .connect_with_pairing(PairingRecord {
                id: "mic".into(),
                name: "mic_fixture".into(),
                key: KEY.to_vec(),
                added_at_unix_ms: 0,
                last_endpoint: None,
                endpoint_aliases: Vec::new(),
                relay_url: None,
                relay_host_id: None,
                trust: ferryx_rd_proto::PairingTrust::Owner,
            })
            .unwrap_err();
        assert!(!fixture.session.session_info().unwrap().input_unavailable);
    }

    #[test]
    fn mic_lane_closes_with_the_session() {
        let fixture = Fixture::connect(
            Capabilities::AUTHENTICATED_UDP_REGISTRATION | Capabilities::MIC_UPLINK,
        );
        fixture.session.disconnect().unwrap();
        assert!(!fixture.session.supports_mic_uplink());
        assert!(matches!(
            fixture.session.send_mic_frame(&frame(0)),
            Err(SessionError::Unsupported)
        ));
    }

    #[test]
    fn mic_status_and_stats_arrive_as_session_events_with_latency() {
        let fixture = Fixture::connect(
            Capabilities::AUTHENTICATED_UDP_REGISTRATION | Capabilities::MIC_UPLINK,
        );
        let status = MicStatus {
            granted: true,
            sink: MicSinkState::Ready,
            active_guests: 1,
        };
        fixture.host_says(ControlMessage::MicStatus(status));
        assert_eq!(
            fixture.session.receive_tcp_event().unwrap(),
            SessionEvent::MicStatus(status)
        );

        let stats = MicStats {
            last_frame_seq: 42,
            last_capture_us: 50_000,
            host_playout_us: 1_085_000,
            loss_permille: 0,
            fec_frames: 0,
            plc_frames: 0,
            buffered_ms: 20,
        };
        // Before any clock probe the latency is unknown.
        fixture.host_says(ControlMessage::MicStats(stats));
        assert_eq!(
            fixture.session.receive_tcp_event().unwrap(),
            SessionEvent::MicStats {
                stats,
                latency_us: None
            }
        );
        // Host clock runs 1 s ahead: playout at host 1_085_000 is client 85_000.
        fixture.session.clock.lock().unwrap().observe(
            ferryx_rd_proto::ClockProbe {
                client_send_us: 10_000,
                host_receive_us: 1_011_000,
                host_send_us: 1_011_000,
            },
            12_000,
        );
        fixture.host_says(ControlMessage::MicStats(stats));
        assert_eq!(
            fixture.session.receive_tcp_event().unwrap(),
            SessionEvent::MicStats {
                stats,
                latency_us: Some(35_000)
            }
        );
    }
}
