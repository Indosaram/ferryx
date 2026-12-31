use super::receive_window::ReceiveWindow;
use super::*;
use std::net::Ipv4Addr;
use str0m::channel::ChannelData;
use str0m::RtcConfig;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const LIMIT: Duration = Duration::from_secs(120);
/// How long consent outlives the last check a peer read: str0m trusts a check it received for 15 s,
/// and [`ice_config`] gives up on its own checks after 2.5 s.
const CONSENT_TIMEOUT: Duration = Duration::from_millis(17_500);
/// What the host may hold for a session that reads nothing, before the peer is stopped.
const STREAM_QUEUE_BYTES: usize = INBOUND_QUEUE * DATA_CHANNEL_CHUNK;

fn ice_config() -> RtcConfig {
    let mut config = Rtc::builder();
    config.set_initial_stun_rto(Duration::from_millis(250));
    config.set_max_stun_rto(Duration::from_millis(500));
    config.set_max_stun_retransmits(5);
    config
}

struct Link {
    client: DataChannelByteStream,
    client_driver: JoinSet<()>,
    host: DataChannelByteStream,
    host_driver: JoinSet<()>,
}

async fn loopback_socket(rtc: &mut Rtc) -> IceSocket {
    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let local = socket.local_addr().unwrap();
    rtc.add_local_candidate(Candidate::host(local, "udp").unwrap());
    IceSocket {
        socket: Arc::new(socket),
        local,
    }
}

/// Completes the offer and answer for one DataChannel that `client` opens.
fn negotiate(client: &mut Rtc, host: &mut Rtc) {
    let mut changes = client.sdp_api();
    changes.add_channel("ferryx".into());
    let (offer, pending) = changes.apply().expect("an offer with a data channel");
    let answer = host.sdp_api().accept_offer(offer).expect("offer accepted");
    client
        .sdp_api()
        .accept_answer(pending, answer)
        .expect("answer accepted");
}

/// Two drivers joined by one DataChannel over real loopback UDP.
async fn link() -> Link {
    let mut client = DirectRtc::build(ice_config(), Instant::now());
    let mut host = DirectRtc::build(ice_config(), Instant::now());
    let client_socket = loopback_socket(&mut client).await;
    let host_socket = loopback_socket(&mut host).await;
    negotiate(&mut client, &mut host);

    let (mut client_driver, mut host_driver) = (JoinSet::new(), JoinSet::new());
    let client = start_driver(
        &mut client_driver,
        client,
        vec![client_socket],
        HashSet::new(),
    );
    let host = start_driver(&mut host_driver, host, vec![host_socket], HashSet::new());
    let (client, host) = tokio::time::timeout(LIMIT, async { tokio::join!(client, host) })
        .await
        .expect("the channel opens in time");
    Link {
        client: client.expect("client channel"),
        client_driver,
        host: host.expect("host channel"),
        host_driver,
    }
}

/// A plain str0m client the test steps itself, so it sees what the host acknowledged and chooses
/// how to close.
struct Peer {
    rtc: Rtc,
    ice: IceSocket,
    channel: Option<ChannelId>,
    unsent: VecDeque<Vec<u8>>,
    written: usize,
    /// The channel, the connection or its consent ended.
    ended: bool,
}

/// What a [`Peer`] leaves unacknowledged: little enough that no socket buffer drops any of it, so
/// everything acknowledged arrived in order.
const PEER_IN_FLIGHT: usize = 32 * 1024;

impl Peer {
    fn queue(&mut self, data: &[u8], message: usize) {
        self.unsent.extend(data.chunks(message).map(<[u8]>::to_vec));
    }

    fn unacknowledged(&mut self) -> usize {
        self.channel
            .and_then(|id| self.rtc.channel(id))
            .map_or(0, |mut channel| channel.buffered_amount())
    }

    /// Drives until the host's receive window has closed for good: the session reads nothing, so
    /// once this much was acknowledged the driver has no credit left to give, and DATA waits.
    async fn close_window(&mut self, window: &ReceiveWindow) {
        self.drive(|peer| {
            peer.acknowledged() >= STREAM_QUEUE_BYTES + INBOUND_HIGH_WATER && window.is_holding()
        })
        .await;
    }

    fn acknowledged(&mut self) -> usize {
        // The channel's own opening message counts as unacknowledged at first.
        self.written.saturating_sub(self.unacknowledged())
    }

    /// Runs the connection, sending what is queued, until `done`.
    async fn drive(&mut self, done: impl FnMut(&mut Self) -> bool) {
        tokio::time::timeout(LIMIT, self.run(done))
            .await
            .expect("the peer gets there in time");
    }

    async fn run(&mut self, mut done: impl FnMut(&mut Self) -> bool) {
        let mut datagram = [0; MAX_DATAGRAM];
        loop {
            let wake_at = self.poll().await;
            if self.write_queued() {
                continue;
            }
            if done(self) {
                return;
            }
            let wait = wake_at
                .saturating_duration_since(Instant::now())
                .min(MAX_TIMER_SLEEP);
            tokio::select! {
                received = self.ice.socket.recv_from(&mut datagram) => {
                    // Windows reports a closed peer's port here; the timer path goes on.
                    let Ok((len, source)) = received else { continue };
                    let contents = &datagram[..len];
                    if let Ok(receive) =
                        Receive::new(Protocol::Udp, source, self.ice.local, contents)
                    {
                        let input = Input::Receive(Instant::now(), receive);
                        self.rtc.handle_input(input).expect("input");
                    }
                }
                () = tokio::time::sleep(wait) => {
                    self.rtc.handle_input(Input::Timeout(Instant::now())).expect("timer");
                }
            }
        }
    }

    async fn poll(&mut self) -> Instant {
        loop {
            match self.rtc.poll_output().expect("output") {
                Output::Timeout(at) => return at,
                Output::Transmit(transmit) => {
                    // The host may be gone already.
                    let _ = self
                        .ice
                        .socket
                        .send_to(&transmit.contents, transmit.destination)
                        .await;
                }
                Output::Event(Event::ChannelOpen(id, _)) => self.channel = Some(id),
                Output::Event(
                    Event::ChannelClose(_)
                    | Event::Closed
                    | Event::IceConnectionStateChange(IceConnectionState::Disconnected),
                ) => self.ended = true,
                Output::Event(_) => {}
            }
        }
    }

    fn write_queued(&mut self) -> bool {
        let mut wrote = false;
        while self.unacknowledged() < PEER_IN_FLIGHT {
            let Some(mut channel) = self.channel.and_then(|id| self.rtc.channel(id)) else {
                break;
            };
            let Some(message) = self.unsent.pop_front() else {
                break;
            };
            assert!(channel.write(true, &message).expect("write"));
            self.written += message.len();
            wrote = true;
        }
        wrote
    }

    /// Closes the connection and sends out what that takes.
    async fn close(&mut self) {
        self.rtc.close().expect("close");
        self.drive(|peer| !peer.rtc.is_alive()).await;
    }
}

struct PeerLink {
    peer: Peer,
    window: Arc<ReceiveWindow>,
    host: DataChannelByteStream,
    host_driver: JoinSet<()>,
}

/// A [`Peer`] joined to a driver by one DataChannel over real loopback UDP.
async fn peer_link() -> PeerLink {
    let mut client = ice_config().build(Instant::now());
    let mut host = DirectRtc::build(ice_config(), Instant::now());
    let ice = loopback_socket(&mut client).await;
    let host_socket = loopback_socket(&mut host).await;
    negotiate(&mut client, &mut host);
    let mut peer = Peer {
        rtc: client,
        ice,
        channel: None,
        unsent: VecDeque::new(),
        written: 0,
        ended: false,
    };
    let window = Arc::clone(&host.window);
    let mut host_driver = JoinSet::new();
    let opened = start_driver(&mut host_driver, host, vec![host_socket], HashSet::new());
    peer.drive(|peer| peer.channel.is_some()).await;
    let host = opened.await.expect("host channel");
    PeerLink {
        peer,
        window,
        host,
        host_driver,
    }
}

/// The driver lets go of its sockets without waiting for the session.
async fn driver_ends(driver: &mut JoinSet<()>) {
    tokio::time::timeout(LIMIT, driver.join_next())
        .await
        .expect("the driver ends with its peer");
}

async fn read_to_end(host: &mut DataChannelByteStream) -> Vec<u8> {
    let mut received = Vec::new();
    tokio::time::timeout(LIMIT, host.read_to_end(&mut received))
        .await
        .expect("the stream ends")
        .expect("the stream is intact");
    received
}

/// Bytes whose value depends on their position, so loss, repetition and reordering all show.
fn pattern(len: usize) -> Vec<u8> {
    (0..len as u32)
        .map(|index| (index.wrapping_mul(2_654_435_761) >> 24) as u8)
        .collect()
}

/// Writes `data` in session-sized pieces, publishing how much the stream has taken.
async fn write_counted(
    stream: &mut (impl AsyncWrite + Unpin),
    data: &[u8],
    written: &watch::Sender<usize>,
) -> io::Result<()> {
    for piece in data.chunks(DATA_CHANNEL_CHUNK) {
        stream.write_all(piece).await?;
        written.send_modify(|written| *written += piece.len());
    }
    Ok(())
}

/// A session that reads nothing for longer than the consent timeout keeps its link, holds a
/// bounded number of bytes, and still gets every byte in order afterwards.
#[tokio::test]
async fn stalled_reader_keeps_the_link_and_every_byte() {
    const TOTAL: usize = 8 * 1024 * 1024;
    let PeerLink {
        mut peer,
        window,
        mut host,
        mut host_driver,
    } = peer_link().await;
    let data = pattern(TOTAL);
    peer.queue(&data, DATA_CHANNEL_CHUNK);
    peer.close_window(&window).await;

    // Consent expiry is the behavior under test, so this waits it out.
    let hold = CONSENT_TIMEOUT + Duration::from_secs(5);
    let lost = tokio::time::timeout(hold, async {
        tokio::select! {
            () = peer.run(|peer| peer.ended) => "peer",
            _ = host_driver.join_next() => "host",
        }
    })
    .await;
    assert!(
        lost.is_err(),
        "{lost:?} lost the link behind a stalled reader"
    );
    assert!(window.is_holding(), "the window stayed closed");
    let taken = peer.acknowledged();
    assert!(
        taken < TOTAL / 2,
        "the host stops the peer instead of holding everything: {taken}"
    );

    let mut received = vec![0; TOTAL];
    let (read, ()) = tokio::time::timeout(LIMIT, async {
        tokio::join!(
            host.read_exact(&mut received),
            peer.drive(|peer| peer.acknowledged() == TOTAL)
        )
    })
    .await
    .expect("the transfer resumes");
    read.expect("the stream is intact");
    assert!(received == data, "bytes arrived out of order or damaged");
}

/// The peer sends 10 MB without waiting for the echo, and the session starts late and reads in
/// small pieces. It must write before it can read again, so the acknowledgements for its echo have
/// to arrive while its own input is held back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn full_duplex_echo_survives_a_slow_reader() {
    const TOTAL: usize = 10 * 1024 * 1024;
    let Link {
        client,
        client_driver: _client_driver,
        mut host,
        host_driver: _host_driver,
    } = link().await;
    let data = Arc::new(pattern(TOTAL));
    let (written_tx, mut written) = watch::channel(0);
    let (mut client_read, mut client_write) = tokio::io::split(client);

    let echo = tokio::spawn(async move {
        written
            .wait_for(|written| *written > INBOUND_HIGH_WATER + STREAM_QUEUE_BYTES)
            .await
            .expect("the writer runs");
        let mut piece = [0; 4096];
        let mut echoed = 0;
        while echoed < TOTAL {
            let len = host.read(&mut piece).await?;
            if len == 0 {
                break;
            }
            host.write_all(&piece[..len]).await?;
            echoed += len;
            tokio::task::yield_now().await;
        }
        io::Result::Ok((echoed, host))
    });
    let sent = Arc::clone(&data);
    let writer = tokio::spawn(async move {
        write_counted(&mut client_write, &sent, &written_tx)
            .await
            .map(|()| client_write)
    });

    let mut received = Vec::with_capacity(TOTAL);
    let read = tokio::time::timeout(LIMIT, async {
        let mut piece = vec![0; 64 * 1024];
        while received.len() < TOTAL {
            match client_read.read(&mut piece).await {
                Ok(0) | Err(_) => break,
                Ok(len) => received.extend_from_slice(&piece[..len]),
            }
        }
    })
    .await;
    assert!(
        read.is_ok() && received.len() == TOTAL,
        "the echo stopped after {} of {TOTAL} bytes (timed out: {})",
        received.len(),
        read.is_err()
    );
    assert!(received == *data, "bytes came back out of order or damaged");
    writer.await.unwrap().expect("every write succeeded");
    assert_eq!(echo.await.unwrap().expect("echo").0, TOTAL);
}

/// Bytes the peer was told have arrived reach the session even when the peer closes before the
/// session reads them.
#[tokio::test]
async fn acknowledged_bytes_survive_the_peers_close() {
    const TOTAL: usize = STREAM_QUEUE_BYTES + INBOUND_HIGH_WATER / 2;
    let PeerLink {
        mut peer,
        mut host,
        mut host_driver,
        ..
    } = peer_link().await;
    let data = pattern(TOTAL);
    peer.queue(&data, DATA_CHANNEL_CHUNK);
    peer.drive(|peer| peer.acknowledged() == TOTAL).await;
    peer.close().await;
    driver_ends(&mut host_driver).await;

    let received = read_to_end(&mut host).await;
    assert!(received == data, "received {} of {TOTAL}", received.len());
}

/// A link whose peer sent `data`, saw it acknowledged and closed, before the session read any.
async fn closed_link(data: &[u8]) -> (DataChannelByteStream, JoinSet<()>) {
    let PeerLink {
        mut peer,
        host,
        mut host_driver,
        ..
    } = peer_link().await;
    peer.queue(data, DATA_CHANNEL_CHUNK);
    peer.drive(|peer| peer.acknowledged() == data.len()).await;
    peer.close().await;
    driver_ends(&mut host_driver).await;
    (host, host_driver)
}

/// Everything left is in memory by now, so these two run on tokio's paused clock.
#[tokio::test]
async fn a_session_that_never_reads_is_dropped_after_the_peers_close() {
    let (host, mut host_driver) = closed_link(&pattern(STREAM_QUEUE_BYTES * 2)).await;
    tokio::time::pause();
    let closed_at = tokio::time::Instant::now();
    let session = std::future::pending::<()>();
    let served = serve_while_reading(&mut host_driver, &host.reads, session);
    let served = tokio::time::timeout(CLOSED_READ_BUDGET * 2, served).await;
    assert_eq!(served, Ok(None));
    assert_eq!(closed_at.elapsed().as_secs(), CLOSED_READ_BUDGET.as_secs());
}

#[tokio::test]
async fn a_slow_session_reads_everything_after_the_peers_close() {
    let data = pattern(STREAM_QUEUE_BYTES * 2);
    let (mut host, mut host_driver) = closed_link(&data).await;
    tokio::time::pause();
    let closed_at = tokio::time::Instant::now();
    let reads = Arc::clone(&host.reads);
    // Smaller than a message: reading part of one is progress too.
    let mut piece = [0; DATA_CHANNEL_CHUNK / 4];
    let session = async {
        let mut received = Vec::new();
        loop {
            tokio::time::sleep(CLOSED_READ_BUDGET * 3 / 4).await;
            match host.read(&mut piece).await.expect("the stream is intact") {
                0 => return received,
                len => received.extend_from_slice(&piece[..len]),
            }
        }
    };
    let received = serve_while_reading(&mut host_driver, &reads, session).await;
    assert!(received.expect("reading keeps the session") == data);
    assert!(closed_at.elapsed() > CLOSED_READ_BUDGET * 10);
}

/// A peer that closes its connection while DATA waits in the receive window loses only what was
/// never acknowledged: the session gets an unbroken start of the stream, then its end.
#[tokio::test]
async fn closing_behind_a_closed_window_keeps_acknowledged_bytes() {
    let PeerLink {
        mut peer,
        window,
        mut host,
        host_driver: _host_driver,
    } = peer_link().await;
    let data = pattern(4 * 1024 * 1024);
    peer.queue(&data, DATA_CHANNEL_CHUNK);
    peer.close_window(&window).await;
    let (acknowledged, written) = (peer.acknowledged(), peer.written);
    assert!(acknowledged < written, "DATA is waiting unacknowledged");
    peer.close().await;

    let received = read_to_end(&mut host).await;
    assert!(
        (acknowledged..=written).contains(&received.len()),
        "received {}, acknowledged {acknowledged}, sent {written}",
        received.len()
    );
    assert!(received == data[..received.len()], "a gap in the stream");
}

/// Closing only the DataChannel waits for its DATA (RFC 8831 section 6.7), so the bytes behind the
/// closed window arrive too.
#[tokio::test]
async fn closing_the_channel_behind_a_closed_window_delivers_everything() {
    let PeerLink {
        mut peer,
        window,
        mut host,
        host_driver: _host_driver,
    } = peer_link().await;
    let data = pattern(4 * 1024 * 1024);
    peer.queue(&data, DATA_CHANNEL_CHUNK);
    peer.close_window(&window).await;
    let written = peer.written;
    let channel = peer.channel.take().expect("open");
    peer.rtc.direct_api().close_data_channel(channel);

    let received = tokio::select! {
        received = read_to_end(&mut host) => received,
        () = peer.run(|_| false) => unreachable!("runs until the stream ends"),
    };
    assert!(
        received == data[..written],
        "received {} of {written}",
        received.len()
    );
}

/// A flood of one-byte messages closes the window by what holding them costs, long before their
/// bytes would, and none is lost.
#[tokio::test]
async fn tiny_messages_close_the_window() {
    const MESSAGES: usize = 40_000;
    let PeerLink {
        mut peer,
        window,
        mut host,
        host_driver: _host_driver,
    } = peer_link().await;
    let data = pattern(MESSAGES);
    peer.queue(&data, 1);
    let held = INBOUND_QUEUE + INBOUND_HIGH_WATER / (1 + MESSAGE_OVERHEAD);
    peer.drive(|peer| peer.acknowledged() > held && window.is_holding())
        .await;

    let mut received = vec![0; MESSAGES];
    let (read, ()) = tokio::join!(
        host.read_exact(&mut received),
        peer.drive(|peer| peer.acknowledged() == MESSAGES)
    );
    read.expect("the stream is intact");
    assert!(received == data, "bytes arrived out of order or damaged");
}

/// Empty messages carry nothing for a byte stream, so none is queued for the session. str0m
/// cannot send one as browsers do, so the driver gets the events directly.
#[test]
fn empty_messages_are_not_held() {
    let mut rtc = DirectRtc::build(ice_config(), Instant::now());
    let id = rtc.sdp_api().add_channel("ferryx".into());
    let (opened, _stream) = oneshot::channel();
    let mut driver = Driver::new(rtc, Vec::new(), opened);
    let (inbound_tx, _inbound) = mpsc::channel(1);
    driver.channel = Some(id);
    driver.inbound_tx = Some(inbound_tx);
    for data in [&b""[..], b"one", b"", b""] {
        driver.on_event(Event::ChannelData(ChannelData {
            id,
            binary: true,
            data: data.to_vec(),
        }));
    }
    assert_eq!(driver.pending_in, ["one"]);
    assert_eq!(driver.pending_in_cost, held_cost(&driver.pending_in[0]));
}
