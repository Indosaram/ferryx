//! The host's virtual microphone: the input device ("Ferryx Microphone") that
//! host programs record from while a guest talks.
//!
//! The host mixer writes one 10 ms block of 48 kHz mono `f32` at a time. Each
//! OS has its own sink; any other target gets [`UnsupportedSink`], so callers
//! never need a `cfg` of their own.

#[cfg(any(target_os = "linux", target_os = "macos", test))]
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};
use std::time::Duration;

use ferryx_rd_proto::MicSinkState;

/// Samples in one 10 ms block at 48 kHz mono.
pub const MIC_BLOCK_SAMPLES: usize = 480;
/// Sample rate of every virtual microphone.
pub const MIC_SAMPLE_RATE: u32 = 48_000;

/// A live virtual microphone. Dropping it removes the device.
pub trait VirtualMicSink: Send {
    /// Queues one 10 ms block. Never blocks: a block that does not fit in the
    /// sink's buffer is dropped, so latency stays bounded.
    fn write_10ms(&mut self, pcm: &[f32; MIC_BLOCK_SAMPLES]);
    /// Current state; anything but `Ready` means host programs hear nothing.
    fn state(&self) -> MicSinkState;
    /// Audio written but not yet handed to host programs: how long the next
    /// block waits in the sink. Zero for a sink that cannot tell (the Windows
    /// driver does not report its ring).
    fn queued(&self) -> Duration {
        Duration::ZERO
    }
}

/// How long `samples` of a virtual microphone last.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
pub(crate) fn samples_duration(samples: usize) -> Duration {
    Duration::from_micros(samples as u64 * 1_000_000 / u64::from(MIC_SAMPLE_RATE))
}

/// Called by a sink's device callback before it takes `requested` samples:
/// keeps the backlog it leaves behind bounded. The mixer and the device run at
/// the same rate, so whatever queued up while nothing was recording would
/// otherwise delay every later block for as long as the sink lives.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
pub(crate) fn discard_backlog(consumer: &mut rtrb::Consumer<f32>, requested: usize) {
    let queued = consumer.slots();
    // Two blocks of slack absorb the phase between the mixer's tick and the
    // device's cycle; past that the oldest audio goes, down to one block.
    if queued <= requested + 2 * MIC_BLOCK_SAMPLES {
        return;
    }
    if let Ok(stale) = consumer.read_chunk(queued - requested - MIC_BLOCK_SAMPLES) {
        stale.commit_all();
    }
}

/// Audio a sink holds back, once, when it starts or restarts after an
/// underrun: how late the mixer's 10 ms tick may be without running the ring
/// short.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
const JITTER_MARGIN_SAMPLES: usize = 48;
/// Fade into and out of a gap: 1 ms, so a gap never starts or ends with a step.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
const FADE_SAMPLES: usize = 48;

/// How long the ring must have held more than it needs before the surplus is
/// shed: 2 s.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
const SURPLUS_WINDOW_SAMPLES: usize = 2 * MIC_SAMPLE_RATE as usize;
/// Audio below this level (about -50 dBFS) is silence: dropping it cuts nothing
/// that can be heard.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
const SILENT_LEVEL: f32 = 0.003_16;

/// Hands a sink's ring to its device callback. The mixer's tick and the
/// device's cycle have no fixed phase and the ring keeps nothing spare, so a
/// late tick can leave a cycle short. A cycle the device skipped leaves the
/// opposite: audio that would stay queued, and delay everything after it, for
/// as long as both sides keep pace. It is shed in silence.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
#[derive(Default)]
pub(crate) struct SinkFeed {
    primed: bool,
    margin: usize,
    faded_in: usize,
    last: f32,
    /// Silent samples since `last`, saturating at the end of the fade.
    faded_out: usize,
    underruns: Arc<AtomicU64>,
    /// Least audio any cycle of the current window left queued.
    floor: Option<usize>,
    /// Samples handed out in the current window.
    window: usize,
    /// Queued audio the last window showed to be unneeded, not yet dropped.
    surplus: usize,
}

#[cfg(any(target_os = "linux", target_os = "macos", test))]
impl SinkFeed {
    /// Cycles that found too little audio while the sink was playing.
    pub(crate) fn underruns(&self) -> Arc<AtomicU64> {
        self.underruns.clone()
    }

    /// Puts exactly `frames` samples for one device cycle. Allocates nothing
    /// and takes no lock.
    pub(crate) fn fill(
        &mut self,
        consumer: &mut rtrb::Consumer<f32>,
        frames: usize,
        mut put: impl FnMut(f32),
    ) {
        discard_backlog(consumer, frames);
        self.shed_surplus(consumer, frames);
        let queued = consumer.slots();
        if !self.primed && queued >= frames {
            self.primed = true;
            self.margin = JITTER_MARGIN_SAMPLES;
            self.faded_in = 0;
        }
        let mut written = 0;
        if self.primed {
            let silent = self.margin.min(frames);
            self.margin -= silent;
            written = silent;
            for _ in 0..silent {
                put(self.silence());
            }
            if queued < frames - silent {
                self.underruns.fetch_add(1, Ordering::Relaxed);
                self.primed = false;
                (self.floor, self.window, self.surplus) = (None, 0, 0);
            }
            while written < frames {
                let Ok(sample) = consumer.pop() else { break };
                let gain = self.faded_in as f32 / FADE_SAMPLES as f32;
                self.faded_in = (self.faded_in + 1).min(FADE_SAMPLES);
                self.last = sample * gain;
                self.faded_out = 0;
                put(self.last);
                written += 1;
            }
        }
        for _ in written..frames {
            put(self.silence());
        }
        if self.primed {
            self.measure_surplus(consumer.slots(), frames);
        }
    }

    /// Audio every cycle of a whole window left behind, beyond the margin, was
    /// never needed to cover a late tick.
    fn measure_surplus(&mut self, left: usize, frames: usize) {
        let floor = self.floor.map_or(left, |floor| floor.min(left));
        self.floor = Some(floor);
        self.window += frames;
        if self.window >= SURPLUS_WINDOW_SAMPLES {
            self.surplus = floor.saturating_sub(JITTER_MARGIN_SAMPLES);
            (self.floor, self.window) = (None, 0);
        }
    }

    /// Drops as much of the surplus as is silent and not needed by this cycle.
    fn shed_surplus(&mut self, consumer: &mut rtrb::Consumer<f32>, frames: usize) {
        let spare = self.surplus.min(consumer.slots().saturating_sub(frames));
        if spare == 0 {
            return;
        }
        let Ok(chunk) = consumer.read_chunk(spare) else {
            return;
        };
        let (first, second) = chunk.as_slices();
        let silent = first
            .iter()
            .chain(second)
            .take_while(|sample| sample.abs() < SILENT_LEVEL)
            .count();
        chunk.commit(silent);
        self.surplus -= silent;
        // What is dropped must not count against the window being measured.
        self.floor = self.floor.map(|floor| floor.saturating_sub(silent));
    }

    /// The next sample of a gap: the last one played, decaying to silence over
    /// [`FADE_SAMPLES`] even when the gap begins at the end of a cycle.
    fn silence(&mut self) -> f32 {
        self.faded_out = (self.faded_out + 1).min(FADE_SAMPLES);
        self.last * (1.0 - self.faded_out as f32 / FADE_SAMPLES as f32)
    }
}

/// Logs a sink's underrun count when it has grown, at most once a second.
/// Driven from the writer's side: the device callback must not log.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
#[derive(Default)]
pub(crate) struct UnderrunLog {
    count: Arc<AtomicU64>,
    reported: u64,
    blocks: u32,
}

#[cfg(any(target_os = "linux", target_os = "macos", test))]
impl UnderrunLog {
    pub(crate) fn new(count: Arc<AtomicU64>) -> Self {
        Self {
            count,
            ..Self::default()
        }
    }

    /// Called once per 10 ms block written.
    pub(crate) fn tick(&mut self) {
        self.blocks += 1;
        if self.blocks >= 100 {
            self.report();
        }
    }

    pub(crate) fn report(&mut self) {
        self.blocks = 0;
        let total = self.count.load(Ordering::Relaxed);
        if total > self.reported {
            tracing::info!(total, "virtual microphone underruns");
            self.reported = total;
        }
    }
}

/// The sink for a target that has no virtual microphone (yet).
pub struct UnsupportedSink;

impl VirtualMicSink for UnsupportedSink {
    fn write_10ms(&mut self, _pcm: &[f32; MIC_BLOCK_SAMPLES]) {}

    fn state(&self) -> MicSinkState {
        MicSinkState::Unsupported
    }
}

/// Creates this host's virtual microphone. A sink that could not be created
/// reports why through [`VirtualMicSink::state`].
pub fn open_virtual_mic() -> Box<dyn VirtualMicSink> {
    if probe_virtual_mic() == MicSinkState::Unsupported {
        return Box::new(UnsupportedSink);
    }
    #[cfg(target_os = "linux")]
    {
        Box::new(crate::virtual_mic_linux::PipeWireMicSink::open())
    }
    #[cfg(target_os = "macos")]
    {
        Box::new(crate::virtual_mic_macos::HalMicSink::open())
    }
    #[cfg(target_os = "windows")]
    {
        crate::virtual_mic_windows::open_sink()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        Box::new(UnsupportedSink)
    }
}

/// Whether [`open_virtual_mic`] can succeed here, without creating a device.
pub fn probe_virtual_mic() -> MicSinkState {
    reported_sink_state(probe_os_sink(), cfg!(ferryx_mic_driver_packaged))
}

/// A missing driver that this build cannot install reads as unsupported, so
/// guests and settings are not told to install something that does not exist.
/// A driver installed some other way (the standalone installer) still counts.
fn reported_sink_state(probed: MicSinkState, packaged: bool) -> MicSinkState {
    match probed {
        MicSinkState::NotInstalled if !packaged => MicSinkState::Unsupported,
        state => state,
    }
}

fn probe_os_sink() -> MicSinkState {
    #[cfg(target_os = "linux")]
    {
        crate::virtual_mic_linux::probe()
    }
    #[cfg(target_os = "macos")]
    {
        crate::virtual_mic_macos::probe()
    }
    #[cfg(target_os = "windows")]
    {
        crate::virtual_mic_windows::probe_sink_state()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        MicSinkState::Unsupported
    }
}

/// The driver contract version this host needs, on hosts whose virtual
/// microphone is a driver the owner installs (macOS, Windows).
pub fn required_driver_version() -> Option<u32> {
    #[cfg(target_os = "macos")]
    {
        Some(crate::virtual_mic_macos::DRIVER_VERSION)
    }
    #[cfg(target_os = "windows")]
    {
        Some(crate::virtual_mic_windows::contract::DRIVER_VERSION)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        None
    }
}

/// The installed driver's contract version, if a driver is loaded. Creates
/// nothing.
pub fn installed_driver_version() -> Option<u32> {
    #[cfg(target_os = "macos")]
    {
        crate::virtual_mic_macos::installed_version()
    }
    #[cfg(target_os = "windows")]
    {
        match crate::virtual_mic_windows::probe() {
            crate::virtual_mic_windows::MicDriverProbe::Installed { version } => Some(version),
            _ => None,
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        None
    }
}

/// Why installing, updating or removing the virtual microphone failed. Each
/// kind gets its own message in host settings, and crosses the elevation
/// boundary as the elevated helper's exit status ([`Self::exit_code`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MicInstallError {
    /// The owner dismissed the administrator prompt.
    Cancelled,
    /// The step ran without the administrator rights it needs.
    NeedsAdministrator,
    /// The OS refused the driver's signature.
    SignatureRejected(String),
    /// This build carries no virtual microphone package.
    PackageMissing(String),
    /// This host cannot install a virtual microphone from here.
    Unsupported(String),
    /// The driver changed, but the audio service has not picked it up.
    RestartRequired,
    /// Anything else, with what the OS said.
    Failed(String),
}

impl MicInstallError {
    /// The typed error code the GUI matches on.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Cancelled => "MIC_INSTALL_CANCELLED",
            Self::NeedsAdministrator => "MIC_INSTALL_NEEDS_ADMIN",
            Self::SignatureRejected(_) => "MIC_INSTALL_SIGNATURE_REJECTED",
            Self::PackageMissing(_) => "MIC_INSTALL_PACKAGE_MISSING",
            Self::Unsupported(_) => "MIC_INSTALL_UNSUPPORTED",
            Self::Failed(_) => "MIC_INSTALL_FAILED",
            Self::RestartRequired => "MIC_INSTALL_RESTART_REQUIRED",
        }
    }

    /// Exit status of a `--install-mic-driver` / `--uninstall-mic-driver` run
    /// that failed this way. 1 stays the generic failure; 2 is clap's usage
    /// error, so the typed kinds start above it.
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Failed(_) => 1,
            Self::NeedsAdministrator => 20,
            Self::SignatureRejected(_) => 21,
            Self::PackageMissing(_) => 22,
            Self::Unsupported(_) => 23,
            Self::Cancelled => 24,
            Self::RestartRequired => 25,
        }
    }

    /// The kind an elevated helper reported through its exit status.
    pub fn from_exit_code(code: i32, detail: impl Into<String>) -> Self {
        let detail = detail.into();
        match code {
            20 => Self::NeedsAdministrator,
            21 => Self::SignatureRejected(detail),
            22 => Self::PackageMissing(detail),
            23 => Self::Unsupported(detail),
            24 => Self::Cancelled,
            25 => Self::RestartRequired,
            _ => Self::Failed(detail),
        }
    }

    /// Classifies a Windows failure: a Win32 code, an `HRESULT`, or a raw
    /// SetupAPI code (`0xE0000xxx`) from SetupAPI, newdev or `ShellExecuteEx`.
    pub fn from_windows_code(code: i32, detail: impl Into<String>) -> Self {
        const FACILITY_WIN32: u32 = 0x8007_0000;
        const FACILITY_SETUPAPI: u32 = 0x800F_0000;
        let detail = detail.into();
        let raw = code as u32;
        // SetupAPI reports `0xE0000xxx`; `HRESULT_FROM_SETUPAPI` is `0x800F0xxx`.
        let hresult = if raw & 0xFFFF_F000 == 0xE000_0000 {
            FACILITY_SETUPAPI | (raw & 0xFFF)
        } else {
            raw
        };
        let win32 = if hresult & 0xFFFF_0000 == FACILITY_WIN32 {
            Some(hresult & 0xFFFF)
        } else if hresult <= 0xFFFF {
            Some(hresult)
        } else {
            None
        };
        match win32 {
            // ERROR_ACCESS_DENIED, ERROR_ELEVATION_REQUIRED
            Some(5 | 740) => return Self::NeedsAdministrator,
            // ERROR_CANCELLED
            Some(1223) => return Self::Cancelled,
            // ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND
            Some(2 | 3) => return Self::PackageMissing(detail),
            // ERROR_INVALID_IMAGE_HASH
            Some(577) => return Self::SignatureRejected(detail),
            _ => {}
        }
        match hresult {
            // TRUST_E_* and CERT_E_*: WinVerifyTrust refused the catalog.
            0x800B_0000..=0x800B_01FF
            // SPAPI_E_NO_AUTHENTICODE_CATALOG ..= SPAPI_E_ONLY_VALIDATE_VIA_AUTHENTICODE
            | 0x800F_0223..=0x800F_0229
            // SPAPI_E_NO_CATALOG_FOR_OEM_INF, SPAPI_E_FILE_HASH_NOT_IN_CATALOG
            | 0x800F_022F
            | 0x800F_024B => Self::SignatureRejected(detail),
            _ => Self::Failed(detail),
        }
    }
}

impl std::fmt::Display for MicInstallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => write!(
                f,
                "The administrator prompt was dismissed, so the virtual microphone was not changed."
            ),
            Self::NeedsAdministrator => write!(
                f,
                "Changing the virtual microphone needs administrator rights."
            ),
            Self::SignatureRejected(detail) => write!(
                f,
                "The system refused the virtual microphone driver's signature: {detail}"
            ),
            Self::PackageMissing(detail) => write!(
                f,
                "This Ferryx build does not include the virtual microphone driver ({detail})."
            ),
            Self::Unsupported(detail) => write!(f, "{detail}"),
            Self::RestartRequired => write!(
                f,
                "The virtual microphone was changed. Restart this computer to finish."
            ),
            Self::Failed(detail) => write!(f, "Changing the virtual microphone failed: {detail}"),
        }
    }
}

impl std::error::Error for MicInstallError {}

#[cfg(test)]
mod tests {
    use super::{
        discard_backlog, reported_sink_state, samples_duration, MicInstallError, MicSinkState,
        SinkFeed, MIC_BLOCK_SAMPLES,
    };
    use std::sync::atomic::Ordering;

    /// Runs a sink against a mixer writing a constant level every 10 ms, each
    /// block `late(n)` samples after its tick, and a device taking `cycle`
    /// samples every `cycle` samples. Returns what the device got and the
    /// underruns counted after each cycle.
    fn play(cycle: usize, cycles: usize, late: impl Fn(usize) -> usize) -> (Vec<f32>, Vec<u64>) {
        let (mut producer, mut consumer) = rtrb::RingBuffer::new(8192 + 2 * MIC_BLOCK_SAMPLES);
        let mut feed = SinkFeed::default();
        let underruns = feed.underruns();
        let (mut out, mut counts, mut block) = (Vec::new(), Vec::new(), 0);
        for index in 0..cycles {
            while block * MIC_BLOCK_SAMPLES + late(block) <= index * cycle {
                for _ in 0..MIC_BLOCK_SAMPLES {
                    let _ = producer.push(0.5);
                }
                block += 1;
            }
            feed.fill(&mut consumer, cycle, |sample| out.push(sample));
            counts.push(underruns.load(Ordering::Relaxed));
        }
        (out, counts)
    }

    fn largest_step(samples: &[f32]) -> f32 {
        samples
            .windows(2)
            .map(|pair| (pair[1] - pair[0]).abs())
            .fold(0.0, f32::max)
    }

    #[test]
    fn mic_sink_rides_out_late_ticks_after_one_underrun() {
        // One tick 15 ms late, then every third tick 1 ms late for a second,
        // against the 256-sample PipeWire cycle.
        let (out, counts) = play(256, 625, |block| match block {
            100 => 720,
            200..300 if block % 3 == 0 => 48,
            _ => 0,
        });
        // The cycle of the 190th block: the stall is over, the small lateness
        // has not begun.
        let recovered = 190 * MIC_BLOCK_SAMPLES / 256;
        assert!(out[recovered * 256..].iter().all(|&sample| sample == 0.5));
        assert_eq!(counts[recovered], counts[counts.len() - 1]);
    }

    #[test]
    fn mic_sink_counts_an_underrun_and_does_not_click() {
        for cycle in [256, 480, 1_024] {
            // The mixer stalls for 60 ms once, at its hundredth block.
            let stall = |block| if block == 100 { 2_880 } else { 0 };
            let (out, counts) = play(cycle, 96_000 / cycle, stall);
            let before_stall = counts[90 * MIC_BLOCK_SAMPLES / cycle];
            assert!(counts[counts.len() - 1] > before_stall, "cycle {cycle}");
            let step = largest_step(&out);
            assert!(step <= 0.5 / 48.0 + 1e-6, "cycle {cycle}: step {step}");
            assert_eq!(out[out.len() - 1], 0.5, "cycle {cycle}");
        }
    }

    /// The mixer and a 480-sample device in step, starting `surplus` samples
    /// deeper than needed, as after a cycle the graph skipped.
    fn run_in_step(surplus: usize, level: f32, seconds: usize) -> (usize, u64, Vec<f32>) {
        let (mut producer, mut consumer) = rtrb::RingBuffer::new(MIC_BLOCK_SAMPLES * 10);
        let mut feed = SinkFeed::default();
        let mut out = Vec::new();
        for block in 0..seconds * 100 {
            for _ in 0..MIC_BLOCK_SAMPLES {
                producer.push(level).unwrap();
            }
            feed.fill(&mut consumer, MIC_BLOCK_SAMPLES, |sample| out.push(sample));
            if block == 0 {
                for _ in 0..surplus {
                    producer.push(level).unwrap();
                }
            }
        }
        (
            consumer.slots(),
            feed.underruns().load(Ordering::Relaxed),
            out,
        )
    }

    #[test]
    fn mic_sink_sheds_a_standing_surplus_in_silence() {
        let (left, underruns, _) = run_in_step(2 * MIC_BLOCK_SAMPLES - 48, 0.0, 5);
        // Only the start-up margin of 1 ms stays, and nothing ran short.
        assert_eq!((left, underruns), (48, 0));
    }

    #[test]
    fn mic_sink_never_cuts_sound_to_shed_a_surplus() {
        let (left, _, out) = run_in_step(2 * MIC_BLOCK_SAMPLES - 48, 0.5, 5);
        assert_eq!(left, 2 * MIC_BLOCK_SAMPLES);
        // Past the margin and the fade in, the sound plays unbroken.
        assert!(out[96..].iter().all(|&sample| sample == 0.5));
    }

    #[test]
    fn mic_sink_keeps_up_with_cycles_longer_than_a_block() {
        for cycle in [480, 1_024, 2_048] {
            let (out, counts) = play(cycle, 300, |_| 0);
            assert_eq!(counts[counts.len() - 1], counts[20], "cycle {cycle}");
            assert!(out[20 * cycle..].iter().all(|&sample| sample == 0.5));
        }
    }

    #[test]
    fn mic_sink_backlog_is_bounded_and_keeps_the_newest_audio() {
        let (mut producer, mut consumer) = rtrb::RingBuffer::new(MIC_BLOCK_SAMPLES * 5);
        for sample in 0..MIC_BLOCK_SAMPLES * 5 {
            producer.push(sample as f32).unwrap();
        }
        discard_backlog(&mut consumer, MIC_BLOCK_SAMPLES);
        // What this cycle takes plus one block stays; the rest was 30 ms stale.
        assert_eq!(consumer.slots(), MIC_BLOCK_SAMPLES * 2);
        assert_eq!(consumer.pop(), Ok((MIC_BLOCK_SAMPLES * 3) as f32));
        assert_eq!(samples_duration(MIC_BLOCK_SAMPLES).as_millis(), 10);
    }

    #[test]
    fn mic_sink_backlog_within_the_slack_is_left_alone() {
        let (mut producer, mut consumer) = rtrb::RingBuffer::new(MIC_BLOCK_SAMPLES * 5);
        for _ in 0..MIC_BLOCK_SAMPLES * 3 {
            producer.push(0.0).unwrap();
        }
        discard_backlog(&mut consumer, MIC_BLOCK_SAMPLES);
        assert_eq!(consumer.slots(), MIC_BLOCK_SAMPLES * 3);
    }

    #[test]
    fn mic_without_a_bundled_driver_is_unsupported_until_one_is_installed() {
        assert_eq!(
            reported_sink_state(MicSinkState::NotInstalled, false),
            MicSinkState::Unsupported
        );
        assert_eq!(
            reported_sink_state(MicSinkState::NotInstalled, true),
            MicSinkState::NotInstalled
        );
        for installed in [
            MicSinkState::Ready,
            MicSinkState::NeedsUpdate,
            MicSinkState::Failed,
        ] {
            assert_eq!(reported_sink_state(installed, false), installed);
        }
    }

    #[test]
    fn mic_install_errors_survive_the_exit_status_round_trip() {
        for error in [
            MicInstallError::Cancelled,
            MicInstallError::NeedsAdministrator,
            MicInstallError::SignatureRejected("d".into()),
            MicInstallError::PackageMissing("d".into()),
            MicInstallError::Unsupported("d".into()),
            MicInstallError::Failed("d".into()),
            MicInstallError::RestartRequired,
        ] {
            assert_eq!(
                MicInstallError::from_exit_code(error.exit_code(), "d"),
                error,
                "{}",
                error.code()
            );
        }
        assert_eq!(
            MicInstallError::from_exit_code(2, "usage"),
            MicInstallError::Failed("usage".into())
        );
    }

    #[test]
    fn mic_install_errors_classify_windows_codes() {
        let kind = |code: u32| MicInstallError::from_windows_code(code as i32, "x").code();
        assert_eq!(kind(5), "MIC_INSTALL_NEEDS_ADMIN");
        assert_eq!(kind(0x8007_0005), "MIC_INSTALL_NEEDS_ADMIN");
        assert_eq!(kind(740), "MIC_INSTALL_NEEDS_ADMIN");
        assert_eq!(kind(1223), "MIC_INSTALL_CANCELLED");
        assert_eq!(kind(0x8007_04C7), "MIC_INSTALL_CANCELLED");
        assert_eq!(kind(2), "MIC_INSTALL_PACKAGE_MISSING");
        assert_eq!(kind(0x8007_0241), "MIC_INSTALL_SIGNATURE_REJECTED");
        // TRUST_E_NOSIGNATURE, CERT_E_UNTRUSTEDROOT
        assert_eq!(kind(0x800B_0100), "MIC_INSTALL_SIGNATURE_REJECTED");
        assert_eq!(kind(0x800B_0109), "MIC_INSTALL_SIGNATURE_REJECTED");
        // SPAPI_E_NO_AUTHENTICODE_CATALOG, raw and as an HRESULT
        assert_eq!(kind(0xE000_0223), "MIC_INSTALL_SIGNATURE_REJECTED");
        assert_eq!(kind(0x800F_0223), "MIC_INSTALL_SIGNATURE_REJECTED");
        assert_eq!(kind(0x800F_024B), "MIC_INSTALL_SIGNATURE_REJECTED");
        // SPAPI_E_NO_SUCH_DEVINST is not a signature problem.
        assert_eq!(kind(0xE000_020B), "MIC_INSTALL_FAILED");
        assert_eq!(kind(0x8000_4005), "MIC_INSTALL_FAILED");
    }
}
