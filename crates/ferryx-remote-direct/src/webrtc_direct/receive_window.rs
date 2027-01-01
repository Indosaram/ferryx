//! The receive window str0m does not have.
//!
//! str0m hands every readable DataChannel message to its caller before it emits a single datagram,
//! so its own SCTP window never closes. Not polling it, or not reading UDP, is no substitute: that
//! also stops the ICE consent answers and the acknowledgements of what this side sent. Received
//! SCTP packets are readable where DTLS hands them to str0m, so the window sits there. While it is
//! closed, DATA chunks wait unacknowledged, which makes the peer's congestion control stop, and
//! every other chunk passes.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;

use str0m::crypto::dtls::{
    DtlsCert, DtlsImplError, DtlsInstance, DtlsOutput, DtlsProvider, DtlsVersion, ProtocolVersion,
};
use str0m::crypto::{CryptoError, CryptoProvider};
use str0m::{Rtc, RtcConfig};

/// Bytes of waiting packets: str0m advertises a 1 MiB window, the rest is packet headers. Beyond
/// it a packet is dropped like one the network lost, and the peer sends it again.
const HELD_MAX: usize = 1280 * 1024;
const SCTP_HEADER: usize = 12;
const SCTP_CHECKSUM: std::ops::Range<usize> = 8..12;
const CHUNK_HEADER: usize = 4;
const CHUNK_DATA: u8 = 0;

/// The driver's end of the window. Driver and str0m run on one task, so nothing here orders
/// memory between threads.
#[derive(Debug, Default)]
pub(super) struct ReceiveWindow {
    credit: AtomicUsize,
    holding: AtomicBool,
}

impl ReceiveWindow {
    /// Lets `credit` more bytes of DATA packets reach SCTP.
    pub(super) fn set_credit(&self, credit: usize) {
        self.credit.store(credit, Ordering::Relaxed);
    }

    /// Whether DATA is waiting for credit.
    pub(super) fn is_holding(&self) -> bool {
        self.holding.load(Ordering::Relaxed)
    }

    fn is_open(&self) -> bool {
        self.credit.load(Ordering::Relaxed) > 0
    }

    fn spend(&self, bytes: usize) {
        let credit = self.credit.load(Ordering::Relaxed);
        self.credit
            .store(credit.saturating_sub(bytes), Ordering::Relaxed);
    }
}

/// An `Rtc` whose received DATA the driver can hold back.
pub struct DirectRtc {
    rtc: Rtc,
    pub(super) window: Arc<ReceiveWindow>,
}

impl DirectRtc {
    /// Builds `config` on the rust-crypto provider with a receive window behind its DTLS.
    pub fn build(config: RtcConfig, start: Instant) -> Self {
        let window = Arc::<ReceiveWindow>::default();
        let provider = CryptoProvider {
            dtls_provider: &WindowedDtlsProvider,
            ..str0m::crypto::from_feature_flags()
        };
        NEXT_WINDOW.set(Some(Arc::clone(&window)));
        let rtc = config.set_crypto_provider(Arc::new(provider)).build(start);
        Self { rtc, window }
    }
}

impl Deref for DirectRtc {
    type Target = Rtc;

    fn deref(&self) -> &Rtc {
        &self.rtc
    }
}

impl DerefMut for DirectRtc {
    fn deref_mut(&mut self) -> &mut Rtc {
        &mut self.rtc
    }
}

thread_local! {
    /// The window of the `Rtc` this thread is building: str0m takes providers as statics and
    /// creates its one DTLS instance inside `build`.
    static NEXT_WINDOW: RefCell<Option<Arc<ReceiveWindow>>> = const { RefCell::new(None) };
}

#[derive(Debug)]
struct WindowedDtlsProvider;

impl DtlsProvider for WindowedDtlsProvider {
    fn generate_certificate(&self) -> Option<DtlsCert> {
        str0m::crypto::from_feature_flags()
            .dtls_provider
            .generate_certificate()
    }

    fn new_dtls(
        &self,
        cert: &DtlsCert,
        now: Instant,
        version: DtlsVersion,
        mtu: Option<usize>,
    ) -> Result<Box<dyn DtlsInstance>, CryptoError> {
        let window = NEXT_WINDOW
            .take()
            .ok_or_else(|| CryptoError::Other("no receive window for this peer".into()))?;
        let dtls = str0m::crypto::from_feature_flags()
            .dtls_provider
            .new_dtls(cert, now, version, mtu)?;
        Ok(Box::new(WindowedDtls {
            dtls,
            queue: PacketQueue::new(window),
        }))
    }
}

#[derive(Debug)]
struct WindowedDtls {
    dtls: Box<dyn DtlsInstance>,
    queue: PacketQueue,
}

impl DtlsInstance for WindowedDtls {
    fn poll_output<'a>(&mut self, buf: &'a mut [u8]) -> DtlsOutput<'a> {
        if let Some(packet) = self.queue.next_ready() {
            let out = &mut buf[..packet.len()];
            out.copy_from_slice(&packet);
            return DtlsOutput::ApplicationData(out);
        }
        match self.dtls.poll_output(buf) {
            // SCTP ignores an empty packet, and str0m polls on.
            DtlsOutput::ApplicationData(packet) if !self.queue.admit(packet) => {
                DtlsOutput::ApplicationData(&[])
            }
            output => output,
        }
    }

    fn set_active(&mut self, active: bool) {
        self.dtls.set_active(active);
    }

    fn handle_packet(&mut self, packet: &[u8]) -> Result<(), DtlsImplError> {
        self.dtls.handle_packet(packet)
    }

    fn handle_timeout(&mut self, now: Instant) -> Result<(), DtlsImplError> {
        self.dtls.handle_timeout(now)
    }

    fn send_application_data(&mut self, data: &[u8]) -> Result<usize, DtlsImplError> {
        self.dtls.send_application_data(data)
    }

    fn is_active(&self) -> bool {
        self.dtls.is_active()
    }

    fn protocol_version(&self) -> Option<ProtocolVersion> {
        self.dtls.protocol_version()
    }

    fn is_closing(&self) -> bool {
        self.dtls.is_closing()
    }

    fn is_closed(&self) -> bool {
        self.dtls.is_closed()
    }

    fn close(&mut self) -> Result<(), DtlsImplError> {
        self.dtls.close()
    }
}

/// Received SCTP packets on their way to str0m.
#[derive(Debug)]
struct PacketQueue {
    window: Arc<ReceiveWindow>,
    /// What travelled with held DATA and does not wait for it.
    control: Option<Vec<u8>>,
    held: VecDeque<Vec<u8>>,
    held_bytes: usize,
}

impl PacketQueue {
    fn new(window: Arc<ReceiveWindow>) -> Self {
        Self {
            window,
            control: None,
            held: VecDeque::new(),
            held_bytes: 0,
        }
    }

    /// The next packet str0m may have now.
    fn next_ready(&mut self) -> Option<Vec<u8>> {
        if let Some(control) = self.control.take() {
            return Some(control);
        }
        if !self.window.is_open() {
            return None;
        }
        let packet = self.held.pop_front()?;
        self.held_bytes -= packet.len();
        self.window
            .holding
            .store(!self.held.is_empty(), Ordering::Relaxed);
        self.window.spend(packet.len());
        Some(packet)
    }

    /// True if `packet` goes to str0m as it is; otherwise its DATA was taken into the queue.
    fn admit(&mut self, packet: &[u8]) -> bool {
        let Some(split) = split_data(packet) else {
            return true;
        };
        if self.held.is_empty() && self.window.is_open() {
            self.window.spend(packet.len());
            return true;
        }
        self.control = split.control;
        if self.held_bytes + split.data.len() <= HELD_MAX {
            self.held_bytes += split.data.len();
            self.held.push_back(split.data);
            self.window.holding.store(true, Ordering::Relaxed);
        }
        false
    }
}

struct SplitPacket {
    data: Vec<u8>,
    control: Option<Vec<u8>>,
}

/// Separates a packet's DATA chunks from its other chunks; `None` if it carries no DATA. A packet
/// with a malformed chunk counts as DATA as a whole, so it cannot get past a closed window.
fn split_data(packet: &[u8]) -> Option<SplitPacket> {
    let mut rest = packet.get(SCTP_HEADER..)?;
    let whole = || SplitPacket {
        data: packet.to_vec(),
        control: None,
    };
    let (mut data, mut control) = (Vec::new(), Vec::new());
    while !rest.is_empty() {
        if rest.len() < CHUNK_HEADER {
            return Some(whole());
        }
        let len = usize::from(u16::from_be_bytes([rest[2], rest[3]]));
        if !(CHUNK_HEADER..=rest.len()).contains(&len) {
            return Some(whole());
        }
        let (chunk, tail) = rest.split_at(len.next_multiple_of(4).min(rest.len()));
        if chunk[0] == CHUNK_DATA {
            data.push(chunk);
        } else {
            control.push(chunk);
        }
        rest = tail;
    }
    if data.is_empty() {
        return None;
    }
    if control.is_empty() {
        return Some(whole());
    }
    let header = &packet[..SCTP_HEADER];
    Some(SplitPacket {
        data: assemble(header, &data),
        control: Some(assemble(header, &control)),
    })
}

/// A packet of `chunks` under `header`, with its own checksum (RFC 9260 section 6.8).
fn assemble(header: &[u8], chunks: &[&[u8]]) -> Vec<u8> {
    let mut packet = header.to_vec();
    packet[SCTP_CHECKSUM].fill(0);
    packet.extend(chunks.iter().copied().flatten());
    let checksum = crc32c(&packet).to_le_bytes();
    packet[SCTP_CHECKSUM].copy_from_slice(&checksum);
    packet
}

fn crc32c(bytes: &[u8]) -> u32 {
    const REFLECTED_POLYNOMIAL: u32 = 0x82f6_3b78;
    !bytes.iter().fold(u32::MAX, |crc, byte| {
        (0..8).fold(crc ^ u32::from(*byte), |crc, _| {
            (crc >> 1) ^ (REFLECTED_POLYNOMIAL & (crc & 1).wrapping_neg())
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHUNK_SACK: u8 = 3;

    fn chunk(kind: u8, value: &[u8]) -> Vec<u8> {
        let len = (CHUNK_HEADER + value.len()) as u16;
        let mut chunk = vec![kind, 0];
        chunk.extend(len.to_be_bytes());
        chunk.extend(value);
        chunk.resize(chunk.len().next_multiple_of(4), 0);
        chunk
    }

    fn packet(chunks: &[&[u8]]) -> Vec<u8> {
        assemble(&[7; SCTP_HEADER], chunks)
    }

    fn queue(credit: usize) -> PacketQueue {
        let window = ReceiveWindow::default();
        window.set_credit(credit);
        PacketQueue::new(Arc::new(window))
    }

    #[test]
    fn checksum_is_crc32c() {
        assert_eq!(crc32c(b"123456789"), 0xe306_9283);
    }

    #[test]
    fn a_closed_window_holds_data_and_passes_acknowledgements() {
        let sack = chunk(CHUNK_SACK, &[1; 12]);
        let (first, second) = (chunk(CHUNK_DATA, &[2; 17]), chunk(CHUNK_DATA, &[3; 30]));
        let mut queue = queue(0);

        assert!(queue.admit(&packet(&[&sack])), "a bare SACK is not touched");
        assert!(!queue.admit(&packet(&[&sack, &first])));
        assert_eq!(queue.next_ready(), Some(packet(&[&sack])));
        assert_eq!(queue.next_ready(), None);
        assert!(queue.window.is_holding());

        // Later DATA waits behind held DATA even once there is credit again.
        queue.window.set_credit(1);
        assert!(!queue.admit(&packet(&[&second])));
        assert_eq!(queue.next_ready(), Some(packet(&[&first])));
        assert_eq!(queue.next_ready(), None, "the credit is spent");
        queue.window.set_credit(1);
        assert_eq!(queue.next_ready(), Some(packet(&[&second])));
        assert!(!queue.window.is_holding());
    }

    #[test]
    fn a_peer_that_ignores_the_closed_window_is_bounded() {
        let mut queue = queue(0);
        let packet = packet(&[&chunk(CHUNK_DATA, &[5; 1100])]);
        for _ in 0..2 * HELD_MAX / packet.len() {
            assert!(!queue.admit(&packet));
        }
        assert!(queue.held_bytes <= HELD_MAX);
        assert_eq!(queue.held.len(), HELD_MAX / packet.len());
    }

    #[test]
    fn malformed_chunks_do_not_pass_a_closed_window() {
        let mut queue = queue(0);
        for tail in [&[3, 0][..], &[3, 0, 0, 2], &[3, 0, 0, 9, 1]] {
            assert!(!queue.admit(&packet(&[tail])), "{tail:?}");
        }
        assert_eq!(queue.held.len(), 3);
    }
}
