//! Host side of the microphone uplink: every guest's `MicFrame`s are decoded,
//! mixed and written to the one virtual microphone this host has.
//!
//! Session threads only queue frames ([`MicGuest::push`]); decoding happens on
//! the hub's 10 ms pacing thread, which pulls one frame from each active
//! guest's [`VoiceDecoder`], sums them, soft-clips the sum and writes it to the
//! [`VirtualMicSink`]. The pacing thread and the sink exist only while at least
//! one guest is active, so a host nobody talks to runs nothing.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ferryx_rd_proto::{MicFrame, MicSinkState, MicStats, MicStatus};
use ferryx_rd_voice::{FrameKind, VoiceDecoder, VoiceStats};
use tracing::warn;

use crate::virtual_mic::{VirtualMicSink, MIC_BLOCK_SAMPLES};

/// Most `MicFrame`s one guest may have accepted in any one-second window;
/// the rest are dropped before they reach a decoder. A well-behaved viewer
/// sends at most 100.
pub const MAX_FRAMES_PER_SECOND: usize = 150;
const TICK: Duration = Duration::from_millis(10);
/// A pacer this far behind its schedule skips ahead instead of bursting.
const MAX_LAG: Duration = Duration::from_millis(50);
/// Frames queued per guest between its session thread and the pacer (320 ms).
const INBOX_FRAMES: usize = 32;
/// How often a sink that is not `Ready` is recreated while guests are active.
const REOPEN_INTERVAL: Duration = Duration::from_secs(2);
/// Below this level the mix passes unchanged; above it the soft clip bends it
/// toward, and never reaches, full scale.
const SOFT_CLIP_KNEE: f32 = 0.8;
const SINK_STATE_UNKNOWN: u8 = u8::MAX;
/// How long a reader waits for the probe before it keeps the last known state, because
/// coreaudiod can hang. Shorter than the worker control client's timeout.
const PROBE_LIMIT: Duration = Duration::from_secs(1);

/// Creates the virtual microphone; called on the pacing thread.
pub type SinkFactory = Arc<dyn Fn() -> Box<dyn VirtualMicSink> + Send + Sync>;
/// Reports what [`SinkFactory`] would produce, without creating a device.
pub type SinkProbe = Arc<dyn Fn() -> MicSinkState + Send + Sync>;
/// Reads the installed driver's contract version; it can hang like [`SinkProbe`].
pub type DriverVersionProbe = Arc<dyn Fn() -> Option<u32> + Send + Sync>;
/// Called whenever [`MicMixerHub::generation`] moves. It runs on whichever
/// thread made the change, possibly under the hub's lock, so it must only hand
/// the news on (send to a channel) and never call back into the hub.
pub type ChangeListener = Box<dyn Fn() + Send + Sync>;

/// Mixes every active guest into the host's virtual microphone. One per
/// `HostServer`; each session holds a [`MicGuest`] from [`MicMixerHub::join`].
pub struct MicMixerHub {
    shared: Arc<Shared>,
}

struct Shared {
    open_sink: SinkFactory,
    probe: SinkProbe,
    driver_probe: DriverVersionProbe,
    /// What `driver_probe` last answered.
    driver_version: Mutex<Option<u32>>,
    /// Origin of every `arrival_us` handed to the decoders.
    epoch: Instant,
    /// Bumped whenever the parts of `MicStatus` all sessions share change.
    generation: AtomicU64,
    listener: OnceLock<ChangeListener>,
    sink_state: AtomicU8,
    /// When the probe thread that is out started. At most one is, so a hung probe costs one.
    probing: Mutex<Option<Instant>>,
    probe_done: Condvar,
    active: AtomicUsize,
    control: Mutex<Control>,
    /// Wakes the pacer early when a guest stops.
    wake: Condvar,
}

#[derive(Default)]
struct Control {
    next_slot: u64,
    slots: Vec<Arc<Slot>>,
    /// The current (or last) pacing thread; a new one joins it before it
    /// opens the sink, so two sinks never exist at once.
    pacer: Option<JoinHandle<()>>,
    running: bool,
}

struct Slot {
    id: u64,
    /// The guest's device name, shown to the host owner while it talks.
    label: String,
    active: AtomicBool,
    inbox: Mutex<VecDeque<Arrival>>,
    playout: Mutex<Option<Playout>>,
}

struct Arrival {
    frame: MicFrame,
    arrival_us: u64,
}

/// The decoder state behind the last frame the pacer wrote to the sink.
#[derive(Debug, Clone, Copy)]
pub struct Playout {
    pub stats: VoiceStats,
    /// When host programs get that frame: written to the sink, plus what the
    /// sink already had queued ahead of it.
    pub played_at: Instant,
}

/// What [`MicGuest::push`] did with a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MicPush {
    Accepted,
    /// The guest is not granted or has not enabled its microphone.
    Inactive,
    /// Over [`MAX_FRAMES_PER_SECOND`].
    RateLimited,
}

impl Playout {
    /// `MicStats` with `host_playout_us` on the clock that answers the
    /// session's `ClockPong`s, which counts from `clock_origin`.
    pub fn mic_stats(&self, clock_origin: Instant) -> MicStats {
        MicStats {
            last_frame_seq: self.stats.last_frame_seq,
            last_capture_us: self.stats.last_capture_us,
            host_playout_us: self
                .played_at
                .checked_duration_since(clock_origin)
                .unwrap_or_default()
                .as_micros() as u64,
            loss_permille: self.stats.loss_permille.min(MicStats::MAX_LOSS_PERMILLE),
            fec_frames: self.stats.fec_frames,
            plc_frames: self.stats.plc_frames,
            buffered_ms: self.stats.buffered_ms,
        }
    }
}

impl MicMixerHub {
    pub fn new(open_sink: SinkFactory, probe: SinkProbe) -> Self {
        Self::with_driver_probe(open_sink, probe, Arc::new(|| None))
    }

    /// [`Self::new`] for a virtual microphone that is a driver with a version.
    pub fn with_driver_probe(
        open_sink: SinkFactory,
        probe: SinkProbe,
        driver_probe: DriverVersionProbe,
    ) -> Self {
        Self {
            shared: Arc::new(Shared {
                open_sink,
                probe,
                driver_probe,
                driver_version: Mutex::new(None),
                epoch: Instant::now(),
                generation: AtomicU64::new(0),
                listener: OnceLock::new(),
                sink_state: AtomicU8::new(SINK_STATE_UNKNOWN),
                probing: Mutex::new(None),
                probe_done: Condvar::new(),
                active: AtomicUsize::new(0),
                control: Mutex::default(),
                wake: Condvar::new(),
            }),
        }
    }

    /// The hub for this machine's own virtual microphone.
    pub fn system() -> Self {
        Self::with_driver_probe(
            Arc::new(crate::virtual_mic::open_virtual_mic),
            Arc::new(crate::virtual_mic::probe_virtual_mic),
            Arc::new(crate::virtual_mic::installed_driver_version),
        )
    }

    /// A slot for one session's guest, named `label` (its device name);
    /// inactive until [`MicGuest::set_active`].
    pub fn join(&self, label: impl Into<String>) -> MicGuest {
        let mut control = self.shared.lock();
        let slot = Arc::new(Slot {
            id: control.next_slot,
            label: label.into(),
            active: AtomicBool::new(false),
            inbox: Mutex::new(VecDeque::with_capacity(INBOX_FRAMES)),
            playout: Mutex::new(None),
        });
        control.next_slot += 1;
        control.slots.push(Arc::clone(&slot));
        MicGuest {
            shared: Arc::clone(&self.shared),
            slot,
            rate: RateWindow::default(),
        }
    }

    /// Changes whenever [`Self::status`] may report something new to every
    /// session: a guest started or stopped, or the sink changed state.
    pub fn generation(&self) -> u64 {
        self.shared.generation.load(Ordering::Acquire)
    }

    /// Guests whose frames currently reach the virtual microphone.
    pub fn active_guests(&self) -> usize {
        self.shared.active.load(Ordering::Acquire)
    }

    /// Device names of the active guests, in the order they joined.
    pub fn active_guest_names(&self) -> Vec<String> {
        self.shared
            .lock()
            .slots
            .iter()
            .filter(|slot| slot.active.load(Ordering::Acquire))
            .map(|slot| slot.label.clone())
            .collect()
    }

    /// Installs the one [`ChangeListener`]; a later call is ignored and
    /// returns false.
    pub fn set_change_listener(&self, listener: ChangeListener) -> bool {
        self.shared.listener.set(listener).is_ok()
    }

    /// The live sink's state while guests are active, else what opening it
    /// would give (probed once, then kept until [`Self::refresh_sink_state`]).
    pub fn sink_state(&self) -> MicSinkState {
        let known = self.shared.sink_state.load(Ordering::Acquire);
        if let Ok(state) = MicSinkState::try_from(known) {
            return state;
        }
        self.shared.probe_sink();
        // No answer in time reads as failed until the probe answers, which signals a change.
        match self.shared.sink_state.compare_exchange(
            SINK_STATE_UNKNOWN,
            MicSinkState::Failed as u8,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => MicSinkState::Failed,
            Err(current) => MicSinkState::try_from(current).unwrap_or(MicSinkState::Failed),
        }
    }

    /// Probes again, because the virtual microphone may have been installed or
    /// removed since. A running sink reports its own state instead, so only
    /// the driver version is read again. Blocks for [`PROBE_LIMIT`] at most,
    /// so call it off the async runtime.
    pub fn refresh_sink_state(&self) {
        self.shared.probe_sink();
    }

    /// The installed driver's contract version as of the last probe. Never
    /// waits for the audio service.
    pub fn driver_version(&self) -> Option<u32> {
        *self
            .shared
            .driver_version
            .lock()
            .expect("mic driver version poisoned")
    }

    /// [`Self::refresh_sink_state`] for a caller that must not wait, such as a
    /// session starting: a changed answer reaches every session through
    /// [`Self::generation`].
    pub fn start_sink_refresh(&self) {
        if !self.shared.lock().running {
            drop(self.shared.start_probe());
        }
    }

    /// Whether [`Self::status`] answers without waiting. False only while the
    /// first probe is out and within [`PROBE_LIMIT`].
    pub fn status_ready(&self) -> bool {
        self.shared.sink_state.load(Ordering::Acquire) != SINK_STATE_UNKNOWN
            || !self
                .shared
                .probing
                .lock()
                .expect("mic probe poisoned")
                .is_some_and(|started| started.elapsed() < PROBE_LIMIT)
    }

    /// `MicStatus` for a guest; `granted` is that guest's own grant.
    pub fn status(&self, granted: bool) -> MicStatus {
        MicStatus {
            granted,
            sink: self.sink_state(),
            active_guests: self.active_guests().min(usize::from(u8::MAX)) as u8,
        }
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Control> {
        self.control.lock().expect("mic hub poisoned")
    }

    fn arrival_us(&self, arrival: Instant) -> u64 {
        arrival
            .checked_duration_since(self.epoch)
            .unwrap_or_default()
            .as_micros() as u64
    }

    /// Starts the probe on a thread of its own unless one is already out. No
    /// hub lock is held while it runs.
    fn start_probe(self: &Arc<Self>) -> MutexGuard<'_, Option<Instant>> {
        let mut probing = self.probing.lock().expect("mic probe poisoned");
        if probing.is_none() {
            let shared = Arc::clone(self);
            match thread::Builder::new()
                .name("ferryx-mic-probe".into())
                .spawn(move || shared.run_probe())
            {
                Ok(_) => *probing = Some(Instant::now()),
                Err(error) => warn!(%error, "microphone probe thread failed to start"),
            }
        }
        probing
    }

    /// Waits for the probe until it is [`PROBE_LIMIT`] old.
    fn probe_sink(self: &Arc<Self>) {
        let probing = self.start_probe();
        let Some(started) = *probing else {
            return;
        };
        let left = PROBE_LIMIT.saturating_sub(started.elapsed());
        drop(
            self.probe_done
                .wait_timeout_while(probing, left, |probing| probing.is_some())
                .expect("mic probe poisoned"),
        );
    }

    fn run_probe(&self) {
        let known = self.sink_state.load(Ordering::Acquire) != SINK_STATE_UNKNOWN;
        if !(known && self.lock().running) {
            let probed = (self.probe)();
            let control = self.lock();
            // The first answer is no change: whoever asked reads it now. After that a
            // running pacer knows better than the probe.
            let first = self.sink_state.compare_exchange(
                SINK_STATE_UNKNOWN,
                probed as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
            if first.is_err() && !control.running {
                self.publish_sink_state(probed);
            }
        }
        let version = (self.driver_probe)();
        *self
            .driver_version
            .lock()
            .expect("mic driver version poisoned") = version;
        *self.probing.lock().expect("mic probe poisoned") = None;
        self.probe_done.notify_all();
    }

    fn publish_sink_state(&self, state: MicSinkState) {
        if self.sink_state.swap(state as u8, Ordering::AcqRel) != state as u8 {
            self.changed();
        }
    }

    fn changed(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        if let Some(listener) = self.listener.get() {
            listener();
        }
    }

    fn set_slot_active(self: &Arc<Self>, slot: &Slot, active: bool) {
        let mut control = self.lock();
        if slot.active.swap(active, Ordering::AcqRel) == active {
            return;
        }
        if active {
            self.active.fetch_add(1, Ordering::AcqRel);
            if !control.running {
                control.running = true;
                let previous = control.pacer.take();
                let shared = Arc::clone(self);
                match thread::Builder::new()
                    .name("ferryx-mic-mixer".into())
                    .spawn(move || run_pacer(shared, previous))
                {
                    Ok(handle) => control.pacer = Some(handle),
                    Err(error) => {
                        warn!(%error, "microphone mixer thread failed to start");
                        control.running = false;
                        self.publish_sink_state(MicSinkState::Failed);
                    }
                }
            }
        } else {
            self.active.fetch_sub(1, Ordering::AcqRel);
            slot.inbox.lock().expect("mic inbox poisoned").clear();
            *slot.playout.lock().expect("mic playout poisoned") = None;
            self.wake.notify_all();
        }
        self.changed();
    }
}

/// One session's place in the mix. Dropping it removes the guest.
pub struct MicGuest {
    shared: Arc<Shared>,
    slot: Arc<Slot>,
    rate: RateWindow,
}

impl MicGuest {
    /// Active means granted by the host and enabled by the viewer; only an
    /// active guest's frames are queued, and the sink lives while any is.
    pub fn set_active(&mut self, active: bool) {
        if self.slot.active.load(Ordering::Acquire) != active {
            self.shared.set_slot_active(&self.slot, active);
        }
    }

    pub fn is_active(&self) -> bool {
        self.slot.active.load(Ordering::Acquire)
    }

    /// Queues one received frame for the pacer. Never decodes and never
    /// blocks on the pacer beyond a queue push.
    pub fn push(&mut self, frame: MicFrame, arrival: Instant) -> MicPush {
        if !self.is_active() {
            return MicPush::Inactive;
        }
        let arrival_us = self.shared.arrival_us(arrival);
        if !self.rate.admit(arrival_us) {
            return MicPush::RateLimited;
        }
        let mut inbox = self.slot.inbox.lock().expect("mic inbox poisoned");
        if inbox.len() == INBOX_FRAMES {
            // A stalled pacer must not grow memory; the jitter buffer would
            // drop the oldest audio anyway.
            inbox.pop_front();
        }
        inbox.push_back(Arrival { frame, arrival_us });
        MicPush::Accepted
    }

    /// The last frame this guest had played, for `MicStats`.
    pub fn playout(&self) -> Option<Playout> {
        *self.slot.playout.lock().expect("mic playout poisoned")
    }
}

impl Drop for MicGuest {
    fn drop(&mut self) {
        self.set_active(false);
        self.shared
            .lock()
            .slots
            .retain(|slot| !Arc::ptr_eq(slot, &self.slot));
    }
}

/// Admits at most [`MAX_FRAMES_PER_SECOND`] frames in any one-second window.
struct RateWindow {
    /// Arrival times of the last admitted frames, oldest at `next` once full.
    admitted: [u64; MAX_FRAMES_PER_SECOND],
    next: usize,
    filled: usize,
}

impl Default for RateWindow {
    fn default() -> Self {
        Self {
            admitted: [0; MAX_FRAMES_PER_SECOND],
            next: 0,
            filled: 0,
        }
    }
}

impl RateWindow {
    fn admit(&mut self, now_us: u64) -> bool {
        if self.filled == MAX_FRAMES_PER_SECOND
            && now_us.saturating_sub(self.admitted[self.next]) < 1_000_000
        {
            return false;
        }
        self.admitted[self.next] = now_us;
        self.next = (self.next + 1) % MAX_FRAMES_PER_SECOND;
        self.filled = (self.filled + 1).min(MAX_FRAMES_PER_SECOND);
        true
    }
}

/// Bends a summed sample into (-1, 1): unchanged up to the knee, `tanh` above.
fn soft_clip(sample: f32) -> f32 {
    let magnitude = sample.abs();
    if magnitude <= SOFT_CLIP_KNEE {
        return sample;
    }
    let headroom = 1.0 - SOFT_CLIP_KNEE;
    sample.signum() * (SOFT_CLIP_KNEE + headroom * ((magnitude - SOFT_CLIP_KNEE) / headroom).tanh())
}

fn run_pacer(shared: Arc<Shared>, previous: Option<JoinHandle<()>>) {
    if let Some(previous) = previous {
        if previous.join().is_err() {
            warn!("previous microphone mixer thread panicked");
        }
    }
    let mut sink = (shared.open_sink)();
    let mut reopen_at = Instant::now() + REOPEN_INTERVAL;
    shared.publish_sink_state(sink.state());
    let mut decoders: HashMap<u64, VoiceDecoder> = HashMap::new();
    let mut slots: Vec<Arc<Slot>> = Vec::new();
    let mut active_ids: HashSet<u64> = HashSet::new();
    let mut played: Vec<(usize, VoiceStats)> = Vec::new();
    let mut next = Instant::now();
    loop {
        slots.clear();
        active_ids.clear();
        {
            let mut control = shared.lock();
            if shared.active.load(Ordering::Acquire) == 0 {
                control.running = false;
                break;
            }
            for slot in &control.slots {
                if slot.active.load(Ordering::Acquire) {
                    active_ids.insert(slot.id);
                    slots.push(Arc::clone(slot));
                }
            }
        }
        decoders.retain(|id, _| active_ids.contains(id));
        let now = Instant::now();
        let state = sink.state();
        shared.publish_sink_state(state);
        if state == MicSinkState::Ready {
            let mut mix = [0.0f32; MIC_BLOCK_SAMPLES];
            played.clear();
            for (slot_index, slot) in slots.iter().enumerate() {
                let decoder = match decoders.entry(slot.id) {
                    std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::hash_map::Entry::Vacant(entry) => match VoiceDecoder::new() {
                        Ok(decoder) => entry.insert(decoder),
                        Err(error) => {
                            warn!(%error, "microphone decoder unavailable");
                            continue;
                        }
                    },
                };
                for arrival in drain(slot) {
                    let frame = arrival.frame;
                    decoder.push(
                        frame.frame_seq,
                        frame.flags,
                        frame.capture_us,
                        frame.opus,
                        arrival.arrival_us,
                    );
                }
                for (out, sample) in mix.iter_mut().zip(decoder.pull_10ms()) {
                    *out += sample;
                }
                played.push((slot_index, decoder.stats()));
            }
            for sample in &mut mix {
                *sample = soft_clip(*sample);
            }
            let queued = sink.queued();
            sink.write_10ms(&mix);
            let played_at = Instant::now() + queued;
            for &(slot_index, stats) in &played {
                let mut playout = slots[slot_index]
                    .playout
                    .lock()
                    .expect("mic playout poisoned");
                // `stats` names the last frame decoded from its own packet.
                // While concealing or silent that frame is an old one, so its
                // playout time stays the one it was really played at.
                let at = if stats.last_pull == FrameKind::Decoded {
                    Some(played_at)
                } else {
                    playout.map(|last| last.played_at)
                };
                *playout = at.map(|played_at| Playout { stats, played_at });
            }
        } else {
            // Nothing can hear it: discard, and restart every timeline once
            // the sink is back.
            for slot in &slots {
                drain(slot);
            }
            decoders.clear();
            if now >= reopen_at {
                drop(sink);
                sink = (shared.open_sink)();
                reopen_at = Instant::now() + REOPEN_INTERVAL;
                shared.publish_sink_state(sink.state());
            }
        }
        // Release cloned `Arc<Slot>` handles before sleeping while keeping capacity warm.
        slots.clear();
        next += TICK;
        let now = Instant::now();
        if now > next + MAX_LAG {
            next = now;
        }
        let mut control = shared.lock();
        while shared.active.load(Ordering::Acquire) > 0 {
            let Some(remaining) = next.checked_duration_since(Instant::now()) else {
                break;
            };
            control = shared
                .wake
                .wait_timeout(control, remaining)
                .expect("mic hub poisoned")
                .0;
        }
    }
    drop(sink);
    // Report what the next guest would get; a sink that failed must not leave
    // viewers believing the microphone is broken for good.
    let probed = (shared.probe)();
    let control = shared.lock();
    if !control.running {
        shared.publish_sink_state(probed);
    }
}

fn drain(slot: &Slot) -> VecDeque<Arrival> {
    std::mem::take(&mut *slot.inbox.lock().expect("mic inbox poisoned"))
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use ferryx_rd_voice::VoiceEncoder;
    use std::f32::consts::TAU;

    pub(crate) const BOUND: Duration = Duration::from_secs(10);

    #[derive(Default)]
    pub(crate) struct Recorded {
        pub(crate) blocks: Vec<[f32; MIC_BLOCK_SAMPLES]>,
        pub(crate) block_times: Vec<Instant>,
        pub(crate) opened: usize,
        pub(crate) closed: usize,
    }

    #[derive(Clone)]
    pub(crate) struct Log(Arc<(Mutex<Recorded>, Condvar)>);

    impl Log {
        pub(crate) fn new() -> Self {
            Self(Arc::default())
        }

        pub(crate) fn update(&self, change: impl FnOnce(&mut Recorded)) {
            change(&mut self.0 .0.lock().unwrap());
            self.0 .1.notify_all();
        }

        pub(crate) fn wait(&self, what: &str, ready: impl Fn(&Recorded) -> bool) {
            let guard = self.0 .0.lock().unwrap();
            let (guard, timeout) = self
                .0
                 .1
                .wait_timeout_while(guard, BOUND, |recorded| !ready(recorded))
                .unwrap();
            assert!(!timeout.timed_out(), "timed out waiting for {what}");
            drop(guard);
        }

        pub(crate) fn read<T>(&self, read: impl FnOnce(&Recorded) -> T) -> T {
            read(&self.0 .0.lock().unwrap())
        }
    }

    pub(crate) struct FakeSink {
        pub(crate) log: Log,
        pub(crate) state: MicSinkState,
        /// Audio the sink claims to hold ahead of the next block.
        pub(crate) queued: Duration,
    }

    impl VirtualMicSink for FakeSink {
        fn write_10ms(&mut self, pcm: &[f32; MIC_BLOCK_SAMPLES]) {
            let pcm = *pcm;
            self.log.update(|recorded| {
                recorded.blocks.push(pcm);
                recorded.block_times.push(Instant::now());
            });
        }

        fn state(&self) -> MicSinkState {
            self.state
        }

        fn queued(&self) -> Duration {
            self.queued
        }
    }

    impl Drop for FakeSink {
        fn drop(&mut self) {
            self.log.update(|recorded| recorded.closed += 1);
        }
    }

    /// A hub whose sink records every block into `log`.
    pub(crate) fn recording_hub(log: &Log, state: MicSinkState) -> MicMixerHub {
        let factory_log = log.clone();
        MicMixerHub::new(
            Arc::new(move || {
                factory_log.update(|recorded| recorded.opened += 1);
                Box::new(FakeSink {
                    log: factory_log.clone(),
                    state,
                    queued: Duration::ZERO,
                })
            }),
            Arc::new(move || state),
        )
    }

    /// Opus frames of a 1 kHz tone at `amplitude`, in send order.
    pub(crate) fn tone_frames(count: usize, amplitude: f32) -> Vec<MicFrame> {
        let mut encoder = VoiceEncoder::new().unwrap();
        let mut frames = Vec::new();
        let mut phase = 0usize;
        while frames.len() < count {
            let mut pcm = [0.0f32; MIC_BLOCK_SAMPLES];
            for sample in &mut pcm {
                *sample = amplitude * (TAU * 1_000.0 * phase as f32 / 48_000.0).sin();
                phase += 1;
            }
            let tick = encoder.encode_10ms(&pcm).unwrap();
            if let Some(opus) = tick.opus {
                frames.push(MicFrame {
                    frame_seq: tick.frame_seq,
                    flags: tick.flags,
                    capture_us: u64::from(tick.frame_seq) * 10_000,
                    opus,
                });
            }
        }
        frames
    }

    pub(crate) fn rms(blocks: &[[f32; MIC_BLOCK_SAMPLES]]) -> f32 {
        let samples = blocks.iter().flatten();
        let count = blocks.len() * MIC_BLOCK_SAMPLES;
        (samples.map(|s| s * s).sum::<f32>() / count as f32).sqrt()
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;

    /// Feeds one frame per guest each time the pacer writes a block, so the
    /// guests send at exactly the playout rate without any timer in the test.
    fn feed_in_step(log: &Log, guests: &mut [(&mut MicGuest, Vec<MicFrame>)], ticks: usize) {
        for tick in 0..ticks {
            for (guest, frames) in guests.iter_mut() {
                assert_eq!(
                    guest.push(frames[tick].clone(), Instant::now()),
                    MicPush::Accepted
                );
            }
            log.wait("the next mixed block", |recorded| {
                recorded.blocks.len() > tick
            });
        }
    }

    #[test]
    fn mic_hub_drops_frames_from_an_inactive_guest_and_opens_nothing() {
        let log = Log::new();
        let hub = recording_hub(&log, MicSinkState::Ready);
        let mut guest = hub.join("guest-1");
        for frame in tone_frames(10, 0.25) {
            assert_eq!(guest.push(frame, Instant::now()), MicPush::Inactive);
        }
        assert_eq!(hub.active_guests(), 0);
        assert!(!hub.shared.lock().running);
        assert_eq!(log.read(|recorded| recorded.opened), 0);
    }

    #[test]
    fn mic_hub_active_guest_reaches_the_sink_at_100_frames_per_second() {
        let log = Log::new();
        let hub = recording_hub(&log, MicSinkState::Ready);
        let mut guest = hub.join("guest-2");
        guest.set_active(true);
        let frames = tone_frames(150, 0.25);
        feed_in_step(&log, &mut [(&mut guest, frames)], 150);
        let (blocks, times) = log.read(|recorded| {
            (
                recorded.blocks[..150].to_vec(),
                recorded.block_times[..150].to_vec(),
            )
        });
        // A late tick is made up by at most MAX_LAG, so 100 tick intervals
        // never take less than 1 s minus that; a loaded host may stretch them.
        let span = times[100] - times[0];
        assert!(span >= TICK * 100 - MAX_LAG, "100 ticks took {span:?}");
        assert!(span <= Duration::from_secs(3), "100 ticks took {span:?}");
        // After the jitter buffer's prefetch the tone (RMS 0.177) comes through.
        let level = rms(&blocks[50..]);
        assert!(level > 0.12 && level < 0.25, "decoded tone RMS {level}");
        let playout = guest.playout().expect("played frames are reported");
        assert!(playout.stats.last_frame_seq >= 100);
    }

    #[test]
    fn mic_hub_playout_time_includes_what_the_sink_has_queued() {
        const QUEUED: Duration = Duration::from_secs(5);
        let log = Log::new();
        let factory_log = log.clone();
        let hub = MicMixerHub::new(
            Arc::new(move || {
                Box::new(FakeSink {
                    log: factory_log.clone(),
                    state: MicSinkState::Ready,
                    queued: QUEUED,
                })
            }),
            Arc::new(|| MicSinkState::Ready),
        );
        let mut guest = hub.join("guest-queued");
        guest.set_active(true);
        let start = Instant::now();
        feed_in_step(&log, &mut [(&mut guest, tone_frames(20, 0.25))], 20);
        let playout = guest.playout().expect("a decoded frame was played");
        assert!(
            playout.played_at >= start + QUEUED,
            "playout time ignores the sink's queue"
        );
    }

    #[test]
    fn mic_hub_mixes_two_loud_guests_without_reaching_full_scale() {
        let log = Log::new();
        let hub = recording_hub(&log, MicSinkState::Ready);
        let mut first = hub.join("guest-3");
        let mut second = hub.join("guest-4");
        first.set_active(true);
        second.set_active(true);
        assert_eq!(hub.active_guests(), 2);
        let frames = tone_frames(120, 0.9);
        feed_in_step(
            &log,
            &mut [(&mut first, frames.clone()), (&mut second, frames)],
            120,
        );
        let blocks = log.read(|recorded| recorded.blocks[60..120].to_vec());
        let peak = blocks
            .iter()
            .flatten()
            .fold(0.0f32, |peak, sample| peak.max(sample.abs()));
        assert!(peak < 1.0, "mix peaked at {peak}");
        // Both guests are in the mix: louder than one 0.9 tone alone.
        assert!(peak > 0.9, "mix peaked at only {peak}");
    }

    #[test]
    fn mic_soft_clip_is_transparent_below_the_knee_and_bounded_above() {
        for sample in [0.0, 0.25, -0.5, SOFT_CLIP_KNEE] {
            assert_eq!(soft_clip(sample), sample);
        }
        // Two full-scale guests sum to 2.0: still strictly inside full scale.
        let mut previous = soft_clip(SOFT_CLIP_KNEE);
        for step in 1..=120 {
            let out = soft_clip(SOFT_CLIP_KNEE + step as f32 * 0.01);
            assert!(
                out > previous && out < 1.0,
                "soft clip at step {step}: {out}"
            );
            assert_eq!(soft_clip(-(SOFT_CLIP_KNEE + step as f32 * 0.01)), -out);
            previous = out;
        }
        for huge in [8.0, 1.0e6, f32::MAX] {
            assert!(soft_clip(huge) <= 1.0 && soft_clip(-huge) >= -1.0);
        }
    }

    #[test]
    fn mic_hub_flood_admits_at_most_150_frames_per_second() {
        let log = Log::new();
        let hub = recording_hub(&log, MicSinkState::Ready);
        let mut guest = hub.join("guest-5");
        guest.set_active(true);
        let frame = tone_frames(1, 0.25).remove(0);
        let start = Instant::now();
        let admitted_in = |guest: &mut MicGuest, from_ms: u64| {
            (0..1000)
                .filter(|ms| {
                    let arrival = start + Duration::from_millis(from_ms + ms);
                    guest.push(frame.clone(), arrival) == MicPush::Accepted
                })
                .count()
        };
        // 1000 frames/s for two seconds: 150 in each second, none beyond.
        assert_eq!(admitted_in(&mut guest, 0), MAX_FRAMES_PER_SECOND);
        assert_eq!(admitted_in(&mut guest, 1000), MAX_FRAMES_PER_SECOND);
        assert!(guest.slot.inbox.lock().unwrap().len() <= INBOX_FRAMES);
    }

    #[test]
    fn mic_hub_opens_the_sink_only_while_a_guest_is_active() {
        let log = Log::new();
        let hub = recording_hub(&log, MicSinkState::Ready);
        let mut guest = hub.join("guest-6");
        guest.set_active(true);
        log.wait("the sink to open", |recorded| recorded.opened == 1);
        guest.set_active(false);
        log.wait("the sink to close", |recorded| recorded.closed == 1);
        guest.set_active(true);
        log.wait("the sink to reopen", |recorded| recorded.opened == 2);
        drop(guest);
        log.wait("the sink to close again", |recorded| recorded.closed == 2);
        let pacer = hub.shared.lock().pacer.take().expect("a pacer ran");
        pacer.join().unwrap();
        assert!(!hub.shared.lock().running);
        assert_eq!(hub.active_guests(), 0);
        assert!(hub.shared.lock().slots.is_empty());
    }

    #[test]
    fn mic_hub_status_follows_grant_activity_and_sink_state() {
        let log = Log::new();
        let hub = recording_hub(&log, MicSinkState::Ready);
        let mut guest = hub.join("guest-7");
        let idle = hub.generation();
        assert_eq!(
            hub.status(false),
            MicStatus {
                granted: false,
                sink: MicSinkState::Ready,
                active_guests: 0,
            }
        );
        guest.set_active(true);
        assert_ne!(hub.generation(), idle, "a start must reach every session");
        assert_eq!(hub.status(true).active_guests, 1);
        let active = hub.generation();
        guest.set_active(false);
        assert_ne!(hub.generation(), active, "a stop must reach every session");
        assert_eq!(hub.status(true).active_guests, 0);
    }

    #[test]
    fn mic_hub_discards_frames_while_the_sink_is_not_installed() {
        let log = Log::new();
        let hub = recording_hub(&log, MicSinkState::NotInstalled);
        assert_eq!(hub.status(true).sink, MicSinkState::NotInstalled);
        let mut guest = hub.join("guest-8");
        guest.set_active(true);
        for frame in tone_frames(20, 0.25) {
            assert_eq!(guest.push(frame, Instant::now()), MicPush::Accepted);
        }
        // The pacer retries the sink while guests wait; the retry proves it
        // ticked past the queued frames.
        log.wait("a sink retry", |recorded| recorded.opened == 2);
        assert_eq!(log.read(|recorded| recorded.blocks.len()), 0);
        assert!(guest.playout().is_none());
        assert_eq!(hub.status(true).sink, MicSinkState::NotInstalled);
    }

    #[test]
    fn mic_hub_reports_a_live_sink_failure_and_recovers_the_probe_after() {
        let log = Log::new();
        let factory_log = log.clone();
        let hub = MicMixerHub::new(
            Arc::new(move || {
                factory_log.update(|recorded| recorded.opened += 1);
                Box::new(FakeSink {
                    log: factory_log.clone(),
                    state: MicSinkState::Failed,
                    queued: Duration::ZERO,
                })
            }),
            Arc::new(|| MicSinkState::Ready),
        );
        assert_eq!(hub.sink_state(), MicSinkState::Ready);
        let before = hub.generation();
        let mut guest = hub.join("guest-9");
        guest.set_active(true);
        // The pacer publishes the opened sink's state before it ever retries it.
        log.wait("a sink retry", |recorded| recorded.opened == 2);
        assert_eq!(hub.sink_state(), MicSinkState::Failed);
        assert!(hub.generation() > before + 1);
        guest.set_active(false);
        let pacer = hub.shared.lock().pacer.take().expect("a pacer ran");
        pacer.join().unwrap();
        assert_eq!(hub.sink_state(), MicSinkState::Ready);
    }

    #[test]
    fn mic_hub_names_active_guests_and_signals_every_change() {
        let log = Log::new();
        let hub = recording_hub(&log, MicSinkState::Ready);
        let (changes, changed) = std::sync::mpsc::channel();
        assert!(hub.set_change_listener(Box::new(move || {
            let _ = changes.send(());
        })));
        assert!(!hub.set_change_listener(Box::new(|| {})));
        let mut laptop = hub.join("Laptop");
        let mut phone = hub.join("Phone");
        assert!(hub.active_guest_names().is_empty());
        phone.set_active(true);
        changed.recv_timeout(BOUND).expect("a start is signalled");
        laptop.set_active(true);
        assert_eq!(hub.active_guest_names(), ["Laptop", "Phone"]);
        phone.set_active(false);
        assert_eq!(hub.active_guest_names(), ["Laptop"]);
        drop(laptop);
        assert!(hub.active_guest_names().is_empty());
        // Every start and stop above reached the listener.
        assert!(changed.try_iter().count() >= 3);
    }

    #[test]
    fn mic_hub_refresh_sink_state_picks_up_an_install() {
        let installed = Arc::new(AtomicU8::new(MicSinkState::NotInstalled as u8));
        let probe_state = Arc::clone(&installed);
        let hub = MicMixerHub::new(
            Arc::new(|| -> Box<dyn VirtualMicSink> { unreachable!("no guest is active") }),
            Arc::new(move || MicSinkState::try_from(probe_state.load(Ordering::SeqCst)).unwrap()),
        );
        assert_eq!(hub.sink_state(), MicSinkState::NotInstalled);
        installed.store(MicSinkState::Ready as u8, Ordering::SeqCst);
        // The probe result is kept until somebody asks again.
        assert_eq!(hub.sink_state(), MicSinkState::NotInstalled);
        let before = hub.generation();
        hub.refresh_sink_state();
        assert_eq!(hub.sink_state(), MicSinkState::Ready);
        assert_eq!(hub.status(true).sink, MicSinkState::Ready);
        assert!(hub.generation() > before, "sessions resend MicStatus");
    }

    #[test]
    fn mic_hub_answers_with_the_last_driver_version_while_reading_it_hangs() {
        let hung = Arc::new(AtomicBool::new(false));
        let driver_hung = Arc::clone(&hung);
        let (release, released) = std::sync::mpsc::channel::<()>();
        let released = Mutex::new(released);
        let hub = MicMixerHub::with_driver_probe(
            Arc::new(|| -> Box<dyn VirtualMicSink> { unreachable!("no guest is active") }),
            Arc::new(|| MicSinkState::Ready),
            Arc::new(move || {
                if driver_hung.load(Ordering::SeqCst) {
                    // Answers only once the test is over.
                    let _ = released.lock().expect("one probe at a time").recv();
                }
                Some(1)
            }),
        );
        assert_eq!(hub.sink_state(), MicSinkState::Ready);
        hub.refresh_sink_state();
        assert_eq!(hub.driver_version(), Some(1));
        hung.store(true, Ordering::SeqCst);

        hub.refresh_sink_state();
        assert_eq!(hub.driver_version(), Some(1));
        assert_eq!(hub.sink_state(), MicSinkState::Ready);
        drop(release);
    }

    #[test]
    fn mic_hub_has_no_status_to_give_until_the_first_probe_answers() {
        let (release, released) = std::sync::mpsc::channel::<()>();
        let released = Mutex::new(released);
        let hub = MicMixerHub::new(
            Arc::new(|| -> Box<dyn VirtualMicSink> { unreachable!("no guest is active") }),
            Arc::new(move || {
                let released = released.lock().expect("one probe at a time");
                released.recv().expect("the test releases the probe");
                MicSinkState::Ready
            }),
        );
        hub.start_sink_refresh();
        assert!(!hub.status_ready());
        release.send(()).expect("the probe waits");
        assert_eq!(hub.sink_state(), MicSinkState::Ready);
        assert!(hub.status_ready());
    }

    #[test]
    fn mic_hub_keeps_the_last_state_while_the_probe_hangs() {
        let hung = Arc::new(AtomicBool::new(false));
        let asked = Arc::new(AtomicUsize::new(0));
        let (release, released) = std::sync::mpsc::channel::<()>();
        let released = Mutex::new(released);
        let (probe_hung, probe_asked) = (Arc::clone(&hung), Arc::clone(&asked));
        let hub = MicMixerHub::new(
            Arc::new(|| -> Box<dyn VirtualMicSink> { unreachable!("no guest is active") }),
            Arc::new(move || {
                probe_asked.fetch_add(1, Ordering::SeqCst);
                if !probe_hung.load(Ordering::SeqCst) {
                    return MicSinkState::Ready;
                }
                let released = released.lock().expect("one probe at a time");
                released.recv().expect("the test releases the probe");
                MicSinkState::NotInstalled
            }),
        );
        assert_eq!(hub.sink_state(), MicSinkState::Ready);
        let (changes, changed) = std::sync::mpsc::channel();
        assert!(hub.set_change_listener(Box::new(move || {
            let _ = changes.send(());
        })));
        hung.store(true, Ordering::SeqCst);

        // Neither read gets an answer, and the second starts no second probe.
        hub.refresh_sink_state();
        hub.refresh_sink_state();
        assert_eq!(hub.sink_state(), MicSinkState::Ready);
        assert_eq!(asked.load(Ordering::SeqCst), 2);

        release.send(()).expect("the probe still waits");
        changed
            .recv_timeout(BOUND)
            .expect("the late answer is signalled");
        assert_eq!(hub.sink_state(), MicSinkState::NotInstalled);
    }

    #[test]
    fn mic_hub_churning_many_guests_mixes_and_cleans_up_cleanly() {
        let log = Log::new();
        let hub = recording_hub(&log, MicSinkState::Ready);
        let frames = tone_frames(20, 0.15);
        let mut guests: Vec<MicGuest> = (0..16).map(|i| hub.join(format!("guest-{i}"))).collect();
        for guest in &mut guests {
            guest.set_active(true);
        }
        // Push frames for all 16 active guests, then deactivate half mid-stream.
        for tick in 0..8 {
            if tick == 4 {
                for guest in guests.iter_mut().skip(8) {
                    guest.set_active(false);
                }
            }
            let active_slice = if tick < 4 {
                &mut guests[..]
            } else {
                &mut guests[..8]
            };
            for guest in active_slice {
                assert_eq!(
                    guest.push(frames[tick].clone(), Instant::now()),
                    MicPush::Accepted
                );
            }
            log.wait("churning mix block", |recorded| {
                recorded.blocks.len() > tick
            });
        }
        assert_eq!(hub.active_guests(), 8);
        for guest in guests.iter().skip(8) {
            assert!(guest.playout().is_none());
        }
        drop(guests);
        log.wait("sink closes once all guests drop", |recorded| {
            recorded.closed == 1
        });
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_mic_hub_pacer_active_set_retain() {
        const TICKS: usize = 10_000;
        const GUESTS: usize = 64;
        let all_slots: Vec<Arc<Slot>> = (0..GUESTS as u64)
            .map(|id| {
                Arc::new(Slot {
                    id,
                    label: format!("guest-{id}"),
                    active: AtomicBool::new(true),
                    inbox: Mutex::new(VecDeque::new()),
                    playout: Mutex::new(None),
                })
            })
            .collect();
        let mut decoders: HashMap<u64, u64> = (0..GUESTS as u64).map(|id| (id, id)).collect();
        let mut slots: Vec<Arc<Slot>> = Vec::with_capacity(GUESTS);
        let mut active_ids: HashSet<u64> = HashSet::with_capacity(GUESTS);
        let mut played: Vec<(usize, u64)> = Vec::with_capacity(GUESTS);
        let initial_caps = (slots.capacity(), active_ids.capacity(), played.capacity());
        let start = Instant::now();
        for _ in 0..TICKS {
            slots.clear();
            active_ids.clear();
            played.clear();
            for slot in &all_slots {
                if slot.active.load(Ordering::Acquire) {
                    active_ids.insert(slot.id);
                    slots.push(Arc::clone(slot));
                }
            }
            decoders.retain(|id, _| active_ids.contains(id));
            for (idx, slot) in slots.iter().enumerate() {
                played.push((idx, slot.id));
            }
            slots.clear();
        }
        let elapsed = start.elapsed();
        assert_eq!(
            (slots.capacity(), active_ids.capacity(), played.capacity()),
            initial_caps
        );
        println!(
            "10WH_BENCH mic_hub_pacer_active_set_retain ticks={} guests={} elapsed_ms={:.3}",
            TICKS,
            GUESTS,
            elapsed.as_secs_f64() * 1000.0
        );
    }
}
